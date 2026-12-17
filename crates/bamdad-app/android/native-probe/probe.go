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
	"os"
	"strconv"
	"strings"
	"sync"
	"syscall"
	"time"

	"github.com/amnezia-vpn/amneziawg-go/conn"
	"github.com/amnezia-vpn/amneziawg-go/device"
	"github.com/amnezia-vpn/amneziawg-go/tun"
	"github.com/amnezia-vpn/amneziawg-go/tun/netstack"
)

const probeDialTimeout = 12 * time.Second

type probeTunnel struct {
	listener net.Listener
	cancel   context.CancelFunc
	closeFn  func()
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

func probeLog(format string, args ...any) {
	AndroidLogger{level: 6, tag: cstring("BamdadNativeProbe")}.Printf(format, args...)
}

func probeNetstack(addresses string, dns string, mtu int32) (tun.Device, *netstack.Net, bool) {
	local := probeAddrs(addresses)
	if len(local) == 0 {
		probeLog("probe config has no usable address")
		return nil, nil, false
	}
	resolvers := probeAddrs(dns)
	if len(resolvers) == 0 {
		// A config without DNS still gets usable resolvers; the query itself
		// travels through the probe tunnel, so a broken tunnel still fails.
		resolvers = []netip.Addr{
			netip.MustParseAddr("1.1.1.1"),
			netip.MustParseAddr("8.8.8.8"),
		}
	}
	if mtu <= 0 {
		mtu = 1280
	}
	dev, tnet, err := netstack.CreateNetTUN(local, resolvers, int(mtu))
	if err != nil {
		probeLog("netstack create failed: %v", err)
		return nil, nil, false
	}
	return dev, tnet, true
}

// probeDialNetwork prefers IPv4 whenever the config has an IPv4 tunnel
// address. The gVisor netstack returns AAAA targets before A targets when an
// IPv6 address is configured; on a dual-stack profile whose server only
// carries IPv4, trying several IPv6 addresses first can burn the whole probe
// timeout even though normal Android dialing falls back immediately.
func probeDialNetwork(addresses string) string {
	hasV4, hasV6 := false, false
	for _, addr := range probeAddrs(addresses) {
		if addr.Is4() {
			hasV4 = true
		} else if addr.Is6() {
			hasV6 = true
		}
	}
	if hasV4 {
		return "tcp4"
	}
	if hasV6 {
		return "tcp6"
	}
	return "tcp"
}

func probeServe(tnet *netstack.Net, closeFn func(), dialNetwork string) int32 {
	listener, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		probeLog("SOCKS listener failed: %v", err)
		if closeFn != nil {
			closeFn()
		}
		return -1
	}
	port := int32(listener.Addr().(*net.TCPAddr).Port)
	ctx, cancel := context.WithCancel(context.Background())
	handle := &probeTunnel{
		listener: listener,
		cancel:   cancel,
		closeFn:  closeFn,
		clients:  make(map[net.Conn]struct{}),
	}

	probeMu.Lock()
	probePorts[port] = handle
	probeMu.Unlock()

	go probeAccept(ctx, handle, tnet, dialNetwork)
	return port
}

type probeBind struct {
	conn.Bind
	peek conn.PeekLookAtSocketFd
}

func newProbeBind() conn.Bind {
	inner := conn.NewStdNetBind()
	peek, ok := inner.(conn.PeekLookAtSocketFd)
	if !ok {
		return inner
	}
	return &probeBind{Bind: inner, peek: peek}
}

// Open binds the probe's UDP sockets to the physical network before the
// handshake can be sent. Endpoint bypass routes help, but a live VPN from
// another backend must not capture the probe anymore than the live sockets.
func (b *probeBind) Open(port uint16) ([]conn.ReceiveFunc, uint16, error) {
	fns, actual, err := b.Bind.Open(port)
	if err != nil {
		return fns, actual, err
	}
	for _, readFd := range []func() (int, error){
		b.peek.PeekLookAtSocketFd4,
		b.peek.PeekLookAtSocketFd6,
	} {
		protectProbeSocket(readFd)
	}
	return fns, actual, nil
}

func protectProbeSocket(readFd func() (int, error)) {
	defer func() {
		// A bind that failed one address family leaves that socket nil.
		_ = recover()
	}()
	fd, err := readFd()
	if err == nil && fd >= 0 && !probeProtectFD(fd) {
		probeLog("could not bind probe UDP socket %d to the physical network", fd)
	}
}

func probeStart(settings string, addresses string, dns string, mtu int32) int32 {
	tunDev, tnet, ok := probeNetstack(addresses, dns, mtu)
	if !ok {
		return -1
	}
	logger := device.NewLogger(device.LogLevelError, "BamdadProbe")
	dev := device.NewDevice(tunDev, newProbeBind(), logger)
	if err := dev.IpcSet(probeSettings(settings)); err != nil {
		probeLog("WireGuard IpcSet failed: %v", err)
		dev.Close()
		return -1
	}
	if err := dev.Up(); err != nil {
		probeLog("WireGuard Up failed: %v", err)
		dev.Close()
		return -1
	}
	return probeServe(tnet, func() { dev.Close() }, probeDialNetwork(addresses))
}

// probeStartPacket runs a tunnel whose IP packets arrive on an existing file
// descriptor instead of a WireGuard device. OpenVPN 3's tun builder receives
// the peer end of a SOCK_SEQPACKET socketpair; this side feeds those packets
// to gVisor and exposes the resulting TCP connections as SOCKS5.
func probeStartPacket(fd int32, addresses string, dns string, mtu int32) int32 {
	tunDev, tnet, ok := probeNetstack(addresses, dns, mtu)
	if !ok {
		_ = syscall.Close(int(fd))
		return -1
	}
	file := os.NewFile(uintptr(fd), "bamdad-openvpn-tun")
	if file == nil {
		probeLog("OpenVPN tun fd is invalid")
		tunDev.Close()
		_ = syscall.Close(int(fd))
		return -1
	}

	go func() {
		bufs := make([][]byte, 1)
		sizes := make([]int, 1)
		for {
			bufs[0] = make([]byte, 65536)
			n, err := tunDev.Read(bufs, sizes, 0)
			if err != nil {
				return
			}
			for i := 0; i < n; i++ {
				if _, err := file.Write(bufs[i][:sizes[i]]); err != nil {
					return
				}
			}
		}
	}()
	go func() {
		buf := make([]byte, 65536)
		for {
			n, err := file.Read(buf)
			if err != nil {
				return
			}
			packet := make([]byte, n)
			copy(packet, buf[:n])
			if _, err := tunDev.Write([][]byte{packet}, 0); err != nil {
				return
			}
		}
	}()

	return probeServe(tnet, func() {
		_ = file.Close()
		tunDev.Close()
	}, probeDialNetwork(addresses))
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
	if handle.closeFn != nil {
		handle.closeFn()
	}
}

func probeAccept(ctx context.Context, handle *probeTunnel, tnet *netstack.Net, dialNetwork string) {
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
			probeSocks(ctx, tnet, client, dialNetwork)
			handle.mu.Lock()
			if handle.clients != nil {
				delete(handle.clients, client)
			}
			handle.mu.Unlock()
			_ = client.Close()
		}()
	}
}

func probeSocks(ctx context.Context, tnet *netstack.Net, client net.Conn, dialNetwork string) {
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
	remote, err := tnet.DialContext(dialCtx, dialNetwork, net.JoinHostPort(host, strconv.Itoa(int(port))))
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
