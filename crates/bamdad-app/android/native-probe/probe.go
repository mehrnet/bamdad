// SPDX-License-Identifier: MIT
//
// Userspace WireGuard/AmneziaWG probe backend.
//
// The Android VpnService slot is single-owner, so a stored native profile
// cannot be exercised by taking the slot: that would drop the live connection.
// Instead this file runs the same .conf in a userspace gVisor netstack and
// exposes it as a local SOCKS5 listener. The Rust probe then measures HTTP
// TTFB through that listener with the exact same strict best-of-three code
// used for Xray/sing-box profiles.

package main

import (
	"context"
	"encoding/binary"
	"io"
	"net"
	"net/netip"
	"strconv"
	"strings"
	"sync"
	"time"

	"github.com/amnezia-vpn/amneziawg-go/conn"
	"github.com/amnezia-vpn/amneziawg-go/device"
	"github.com/amnezia-vpn/amneziawg-go/tun/netstack"
)

const probeDialTimeout = 12 * time.Second

type probeTunnel struct {
	device   *device.Device
	listener net.Listener
	cancel   context.CancelFunc
	mu       sync.Mutex
	clients  map[net.Conn]struct{}
}

var (
	probeMu    sync.Mutex
	probePorts = make(map[int32]*probeTunnel)
)

// Clear a fixed ListenPort so two concurrent probes with the same config do
// not fight over the same UDP port. The source port does not affect whether
// the tunnel can carry traffic.
func probeSettings(settings string) string {
	lines := strings.Split(settings, "\n")
	kept := lines[:0]
	for _, line := range lines {
		if strings.HasPrefix(line, "listen_port=") {
			continue
		}
		kept = append(kept, line)
	}
	return strings.Join(kept, "\n")
}

func probeAddrs(csv string) []netip.Addr {
	var out []netip.Addr
	for _, item := range strings.Split(csv, ",") {
		item = strings.TrimSpace(item)
		if item == "" {
			continue
		}
		if prefix, err := netip.ParsePrefix(item); err == nil {
			out = append(out, prefix.Addr())
			continue
		}
		if addr, err := netip.ParseAddr(item); err == nil {
			out = append(out, addr)
		}
	}
	return out
}

func probeStart(settings string, addresses string, dns string, mtu int32) int32 {
	local := probeAddrs(addresses)
	if len(local) == 0 {
		return -1
	}
	resolvers := probeAddrs(dns)
	if len(resolvers) == 0 {
		// A config without DNS still gets a usable resolver; the query itself
		// travels through the probe tunnel, so a broken tunnel still fails.
		resolvers = []netip.Addr{netip.MustParseAddr("1.1.1.1")}
	}
	if mtu <= 0 {
		mtu = 1280
	}

	tun, tnet, err := netstack.CreateNetTUN(local, resolvers, int(mtu))
	if err != nil {
		return -1
	}
	logger := device.NewLogger(device.LogLevelError, "BamdadProbe")
	dev := device.NewDevice(tun, conn.NewStdNetBind(), logger)
	if err := dev.IpcSet(probeSettings(settings)); err != nil {
		dev.Close()
		return -1
	}
	if err := dev.Up(); err != nil {
		dev.Close()
		return -1
	}

	listener, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		dev.Close()
		return -1
	}
	port := int32(listener.Addr().(*net.TCPAddr).Port)
	ctx, cancel := context.WithCancel(context.Background())
	handle := &probeTunnel{
		device:   dev,
		listener: listener,
		cancel:   cancel,
		clients:  make(map[net.Conn]struct{}),
	}

	probeMu.Lock()
	probePorts[port] = handle
	probeMu.Unlock()

	go probeAccept(ctx, handle, tnet)
	return port
}

func probeStop(port int32) {
	probeMu.Lock()
	handle := probePorts[port]
	delete(probePorts, port)
	probeMu.Unlock()
	if handle == nil {
		return
	}
	handle.cancel()
	_ = handle.listener.Close()
	handle.mu.Lock()
	for client := range handle.clients {
		_ = client.Close()
	}
	handle.clients = nil
	handle.mu.Unlock()
	handle.device.Close()
}

func probeAccept(ctx context.Context, handle *probeTunnel, tnet *netstack.Net) {
	for {
		client, err := handle.listener.Accept()
		if err != nil {
			return
		}
		handle.mu.Lock()
		if handle.clients == nil {
			handle.mu.Unlock()
			_ = client.Close()
			return
		}
		handle.clients[client] = struct{}{}
		handle.mu.Unlock()
		go func() {
			probeSocks(ctx, tnet, client)
			handle.mu.Lock()
			if handle.clients != nil {
				delete(handle.clients, client)
			}
			handle.mu.Unlock()
			_ = client.Close()
		}()
	}
}

func probeSocks(ctx context.Context, tnet *netstack.Net, client net.Conn) {
	_ = client.SetDeadline(time.Now().Add(probeDialTimeout))
	var greeting [2]byte
	if _, err := io.ReadFull(client, greeting[:]); err != nil || greeting[0] != 5 {
		return
	}
	methods := make([]byte, int(greeting[1]))
	if _, err := io.ReadFull(client, methods); err != nil {
		return
	}
	if _, err := client.Write([]byte{5, 0}); err != nil {
		return
	}

	var head [4]byte
	if _, err := io.ReadFull(client, head[:]); err != nil || head[0] != 5 || head[1] != 1 {
		return
	}
	host, ok := probeSocksHost(client, head[3])
	if !ok {
		return
	}
	var portBytes [2]byte
	if _, err := io.ReadFull(client, portBytes[:]); err != nil {
		return
	}
	port := binary.BigEndian.Uint16(portBytes[:])

	_ = client.SetDeadline(time.Time{})
	dialCtx, cancel := context.WithTimeout(ctx, probeDialTimeout)
	defer cancel()
	remote, err := tnet.DialContext(dialCtx, "tcp", net.JoinHostPort(host, strconv.Itoa(int(port))))
	if err != nil {
		_, _ = client.Write([]byte{5, 5, 0, 1, 0, 0, 0, 0, 0, 0})
		return
	}
	defer remote.Close()
	if _, err := client.Write([]byte{5, 0, 0, 1, 0, 0, 0, 0, 0, 0}); err != nil {
		return
	}

	done := make(chan struct{}, 2)
	go func() {
		_, _ = io.Copy(remote, client)
		done <- struct{}{}
	}()
	go func() {
		_, _ = io.Copy(client, remote)
		done <- struct{}{}
	}()
	<-done
}

func probeSocksHost(client net.Conn, atyp byte) (string, bool) {
	switch atyp {
	case 1:
		var addr [4]byte
		if _, err := io.ReadFull(client, addr[:]); err != nil {
			return "", false
		}
		return net.IP(addr[:]).String(), true
	case 3:
		var length [1]byte
		if _, err := io.ReadFull(client, length[:]); err != nil {
			return "", false
		}
		name := make([]byte, int(length[0]))
		if _, err := io.ReadFull(client, name); err != nil {
			return "", false
		}
		return string(name), true
	case 4:
		var addr [16]byte
		if _, err := io.ReadFull(client, addr[:]); err != nil {
			return "", false
		}
		return net.IP(addr[:]).String(), true
	default:
		return "", false
	}
}
