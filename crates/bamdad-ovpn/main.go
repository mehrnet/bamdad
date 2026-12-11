// Bamdad desktop OpenVPN sidecar.
//
// SPDX-License-Identifier: GPL-3.0-only
//
// Supervises bamdad-ovpn-core (the official OpenVPN 3 Core Library), provides
// the userspace gVisor netstack that receives decrypted IP packets over a
// loopback UDP packet bridge, and exposes SOCKS5 + traffic counters to the
// Rust controller.

package main

import (
	"bufio"
	"context"
	"encoding/binary"
	"encoding/json"
	"flag"
	"fmt"
	"io"
	"log"
	"net"
	"net/http"
	"net/netip"
	"os"
	"os/exec"
	"os/signal"
	"path/filepath"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"syscall"
	"time"

	"github.com/amnezia-vpn/amneziawg-go/tun/netstack"
)

const (
	defaultMTU   = 1500
	socksTimeout = 12 * time.Second
)

type tunAddress struct {
	Addr    string `json:"addr"`
	Prefix  int    `json:"prefix"`
	Gateway string `json:"gateway"`
	IPv6    bool   `json:"ipv6"`
	Net30   bool   `json:"net30"`
}

type tunSettings struct {
	Session  string       `json:"session"`
	MTU      int          `json:"mtu"`
	Addresses []tunAddress `json:"addresses"`
	Routes   []json.RawMessage `json:"routes"`
	Exclude  []json.RawMessage `json:"exclude_routes"`
	DNS      []string     `json:"dns"`
}

type coreEvent struct {
	Name  string `json:"name"`
	Info  string `json:"info"`
	Error bool   `json:"error"`
	Fatal bool   `json:"fatal"`
}

type byteCounters struct {
	up   atomic.Uint64
	down atomic.Uint64
	mu   sync.Mutex
	lastUp   uint64
	lastDown uint64
}

// sample returns the bytes since the previous call. The controller polls
// /traffic once per second and treats the response as a per-interval delta;
// returning the cumulative counters here made the totals grow quadratically.
func (c *byteCounters) sample() (uint64, uint64) {
	up := c.up.Load()
	down := c.down.Load()
	c.mu.Lock()
	defer c.mu.Unlock()
	if up < c.lastUp {
		c.lastUp = 0
	}
	if down < c.lastDown {
		c.lastDown = 0
	}
	deltaUp := up - c.lastUp
	deltaDown := down - c.lastDown
	c.lastUp = up
	c.lastDown = down
	return deltaUp, deltaDown
}

type packetDevice interface {
	Read(bufs [][]byte, sizes []int, offset int) (int, error)
	Write(bufs [][]byte, offset int) (int, error)
}

func main() {
	configPath := flag.String("config", "", "OpenVPN .ovpn profile")
	authUser := flag.String("auth-user", "", "OpenVPN username")
	authPass := flag.String("auth-pass", "", "OpenVPN password")
	keyPass := flag.String("key-pass", "", "private key password")
	socksPort := flag.Int("socks-port", 0, "loopback SOCKS5 port")
	statsPort := flag.Int("stats-port", 0, "loopback stats HTTP port")
	dnsOverride := flag.String("dns", "", "comma-separated DNS override")
	corePath := flag.String("core", "", "bamdad-ovpn-core binary")
	flag.Parse()

	if *configPath == "" {
		log.Fatal("--config is required")
	}
	if *corePath == "" {
		executable, err := os.Executable()
		if err != nil {
			log.Fatalf("executable: %v", err)
		}
		name := "bamdad-ovpn-core"
		if filepath.Ext(executable) == ".exe" {
			name += ".exe"
		}
		*corePath = filepath.Join(filepath.Dir(executable), name)
	}

	// The core writes raw IP packets to this socket. The netstack owns the
	// other end after the TUN handshake.
	packet, err := net.ListenUDP("udp4", &net.UDPAddr{IP: net.IPv4(127, 0, 0, 1)})
	if err != nil {
		log.Fatalf("packet bridge: %v", err)
	}
	defer packet.Close()
	packetPort := packet.LocalAddr().(*net.UDPAddr).Port

	statsListener, err := net.Listen("tcp", fmt.Sprintf("127.0.0.1:%d", *statsPort))
	if err != nil {
		log.Fatalf("stats listener: %v", err)
	}
	statsPortValue := statsListener.Addr().(*net.TCPAddr).Port
	fmt.Printf("STATS %d\n", statsPortValue)
	_ = os.Stdout.Sync()

	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	counters := &byteCounters{}
	go serveStats(ctx, statsListener, counters)

	args := []string{
		"--config", *configPath,
		"--packet-port", strconv.Itoa(packetPort),
	}
	if *authUser != "" || *authPass != "" {
		args = append(args, "--auth-user", *authUser, "--auth-pass", *authPass)
	}
	if *keyPass != "" {
		args = append(args, "--key-pass", *keyPass)
	}
	core := exec.Command(*corePath, args...)
	core.Stderr = os.Stderr
	stdin, err := core.StdinPipe()
	if err != nil {
		log.Fatalf("core stdin: %v", err)
	}
	stdout, err := core.StdoutPipe()
	if err != nil {
		log.Fatalf("core stdout: %v", err)
	}
	if err := core.Start(); err != nil {
		log.Fatalf("start core: %v", err)
	}

	var tnet *netstack.Net
	var socksListener net.Listener
	connected := false

	go func() {
		signals := make(chan os.Signal, 1)
		signal.Notify(signals, syscall.SIGINT, syscall.SIGTERM)
		<-signals
		cancel()
		_ = core.Process.Kill()
	}()

	scanner := bufio.NewScanner(stdout)
	scanner.Buffer(make([]byte, 64*1024), 4*1024*1024)
	for scanner.Scan() {
		line := scanner.Text()
		switch {
		case strings.HasPrefix(line, "TUN "):
			var settings tunSettings
			if err := json.Unmarshal([]byte(strings.TrimPrefix(line, "TUN ")), &settings); err != nil {
				log.Printf("invalid TUN settings: %v", err)
				_ = core.Process.Kill()
				break
			}
			addresses := make([]netip.Addr, 0, len(settings.Addresses))
			for _, address := range settings.Addresses {
				parsed, err := netip.ParseAddr(address.Addr)
				if err != nil {
					log.Printf("invalid tunnel address %q: %v", address.Addr, err)
					continue
				}
				addresses = append(addresses, parsed)
			}
			if len(addresses) == 0 {
				log.Printf("OpenVPN did not provide a tunnel address")
				_ = core.Process.Kill()
				break
			}
			dnsValues := settings.DNS
			if strings.TrimSpace(*dnsOverride) != "" {
				dnsValues = strings.Split(*dnsOverride, ",")
			}
			dns := make([]netip.Addr, 0, len(dnsValues))
			for _, value := range dnsValues {
				if parsed, err := netip.ParseAddr(strings.TrimSpace(value)); err == nil {
					dns = append(dns, parsed)
				}
			}
			mtu := settings.MTU
			if mtu <= 0 {
				mtu = defaultMTU
			}
			if tnet == nil {
				log.Printf("tun settings: addresses=%v dns=%v mtu=%d", addresses, dns, mtu)
				device, network, err := netstack.CreateNetTUN(addresses, dns, mtu)
				if err != nil {
					log.Printf("netstack: %v", err)
					_ = core.Process.Kill()
					break
				}
				tnet = network
				startPacketPump(packet, device, counters)
			}
			_, _ = fmt.Fprintln(stdin, "TUN_OK")
		case strings.HasPrefix(line, "EVENT "):
			var event coreEvent
			if err := json.Unmarshal([]byte(strings.TrimPrefix(line, "EVENT ")), &event); err != nil {
				continue
			}
			if event.Name == "CONNECTED" && !connected {
				if tnet == nil {
					log.Printf("OpenVPN connected before the netstack was ready")
					_ = core.Process.Kill()
					break
				}
				listener, err := net.Listen("tcp", fmt.Sprintf("127.0.0.1:%d", *socksPort))
				if err != nil {
					log.Printf("SOCKS listener: %v", err)
					_ = core.Process.Kill()
					break
				}
				socksListener = listener
				connected = true
				port := listener.Addr().(*net.TCPAddr).Port
				fmt.Printf("READY %d\n", port)
				_ = os.Stdout.Sync()
				go serveSocks(ctx, listener, tnet)
			}
			if event.Fatal {
				log.Printf("OpenVPN %s: %s", event.Name, event.Info)
			}
		case strings.HasPrefix(line, "LOG "):
			log.Print(strings.TrimPrefix(line, "LOG "))
		}
	}
	_ = core.Wait()
	if socksListener != nil {
		_ = socksListener.Close()
	}
	if !connected {
		log.Print("OpenVPN did not connect")
		os.Exit(1)
	}
}

func startPacketPump(packet *net.UDPConn, device packetDevice, counters *byteCounters) {
	var peerMu sync.Mutex
	var peer *net.UDPAddr

	buffers := [][]byte{make([]byte, 65535)}
	go func() {
		for {
			n, address, err := packet.ReadFromUDP(buffers[0])
			if err != nil {
				return
			}
			peerMu.Lock()
			peer = address
			peerMu.Unlock()
			if n < 1 {
				continue
			}
			version := buffers[0][0] >> 4
			if version != 4 && version != 6 {
				// The core sends a small hello datagram first so the
				// netstack learns its ephemeral UDP port.
				continue
			}
			// OpenVPN -> netstack is the download direction.
			counters.down.Add(uint64(n))
			if counters.down.Load() == uint64(n) {
				log.Printf("first OpenVPN packet: %d bytes (version %d)", n, version)
			}
			if _, err := device.Write([][]byte{buffers[0][:n]}, 0); err != nil {
				log.Printf("netstack write: %v", err)
			}
		}
	}()

	readBuffers := [][]byte{make([]byte, 65535)}
	readSizes := make([]int, 1)
	go func() {
		for {
			if _, err := device.Read(readBuffers, readSizes, 0); err != nil {
				return
			}
			n := readSizes[0]
			// Netstack -> OpenVPN is the upload direction.
			counters.up.Add(uint64(n))
			if n > 0 && counters.up.Load() == uint64(n) {
				log.Printf("first netstack packet: %d bytes (version %d)", n, readBuffers[0][0]>>4)
			}
			peerMu.Lock()
			target := peer
			peerMu.Unlock()
			if target != nil {
				_, _ = packet.WriteToUDP(readBuffers[0][:n], target)
			}
		}
	}()
}

func serveStats(ctx context.Context, listener net.Listener, counters *byteCounters) {
	server := &http.Server{
		Handler: http.HandlerFunc(func(writer http.ResponseWriter, request *http.Request) {
			if request.URL.Path != "/traffic" {
				http.NotFound(writer, request)
				return
			}
			up, down := counters.sample()
			writer.Header().Set("Content-Type", "application/json")
			_ = json.NewEncoder(writer).Encode(map[string]uint64{"up": up, "down": down})
		}),
	}
	go func() {
		<-ctx.Done()
		_ = server.Close()
	}()
	_ = server.Serve(listener)
}

func serveSocks(ctx context.Context, listener net.Listener, tnet *netstack.Net) {
	go func() {
		<-ctx.Done()
		_ = listener.Close()
	}()
	for {
		client, err := listener.Accept()
		if err != nil {
			return
		}
		go handleSocks(ctx, tnet, client)
	}
}

func handleSocks(ctx context.Context, tnet *netstack.Net, client net.Conn) {
	defer client.Close()
	_ = client.SetDeadline(time.Now().Add(socksTimeout))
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
	if _, err := io.ReadFull(client, head[:]); err != nil || head[0] != 5 {
		return
	}
	host, ok := readSocksHost(client, head[3])
	if !ok {
		return
	}
	var portBytes [2]byte
	if _, err := io.ReadFull(client, portBytes[:]); err != nil {
		return
	}
	port := binary.BigEndian.Uint16(portBytes[:])
	_ = client.SetDeadline(time.Time{})
	switch head[1] {
	case 1:
		dialCtx, cancel := context.WithTimeout(ctx, socksTimeout)
		defer cancel()
		remote, err := tnet.DialContext(dialCtx, "tcp", net.JoinHostPort(host, strconv.Itoa(int(port))))
		if err != nil {
			log.Printf("SOCKS dial %s:%d: %v", host, port, err)
			writeSocksReply(client, 5, nil)
			return
		}
		defer remote.Close()
		writeSocksReply(client, 0, nil)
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
	case 3:
		serveSocksUDP(ctx, tnet, client)
	default:
		writeSocksReply(client, 7, nil)
	}
}

func writeSocksReply(client net.Conn, rep byte, bound *net.UDPAddr) {
	host := net.IPv4zero
	port := uint16(0)
	if bound != nil {
		host = bound.IP
		port = uint16(bound.Port)
	}
	reply := []byte{5, rep, 0}
	if ip4 := host.To4(); ip4 != nil {
		reply = append(reply, 1)
		reply = append(reply, ip4...)
	} else {
		reply = append(reply, 4)
		reply = append(reply, host.To16()...)
	}
	var encoded [2]byte
	binary.BigEndian.PutUint16(encoded[:], port)
	reply = append(reply, encoded[:]...)
	_, _ = client.Write(reply)
}

type udpFlow struct {
	conn       net.Conn
	clientAddr *net.UDPAddr
	sourceHost string
	sourcePort uint16
}

type udpAssociation struct {
	listener *net.UDPConn
	flows    map[string]*udpFlow
	mu       sync.Mutex
}

func serveSocksUDP(ctx context.Context, tnet *netstack.Net, client net.Conn) {
	listener, err := net.ListenUDP("udp", &net.UDPAddr{IP: net.IPv4(127, 0, 0, 1)})
	if err != nil {
		writeSocksReply(client, 1, nil)
		return
	}
	bound, _ := listener.LocalAddr().(*net.UDPAddr)
	writeSocksReply(client, 0, bound)
	assoc := &udpAssociation{listener: listener, flows: map[string]*udpFlow{}}
	defer func() {
		_ = listener.Close()
		assoc.closeFlows()
	}()
	go func() {
		var scratch [1]byte
		_, _ = client.Read(scratch[:])
		_ = listener.Close()
	}()
	go func() {
		<-ctx.Done()
		_ = listener.Close()
	}()

	buffer := make([]byte, 65535)
	for {
		n, from, err := listener.ReadFromUDP(buffer)
		if err != nil {
			return
		}
		assoc.handleDatagram(ctx, tnet, buffer[:n], from)
	}
}

func (a *udpAssociation) handleDatagram(ctx context.Context, tnet *netstack.Net, packet []byte, clientAddr *net.UDPAddr) {
	if len(packet) < 4 || packet[0] != 0 || packet[1] != 0 || packet[2] != 0 {
		return
	}
	host, port, headerLength, ok := parseSocksUDPAddress(packet[3:])
	if !ok {
		return
	}
	payload := packet[3+headerLength:]
	if len(payload) == 0 {
		return
	}
	key := net.JoinHostPort(host, strconv.Itoa(int(port)))
	a.mu.Lock()
	flow := a.flows[key]
	if flow == nil {
		dialCtx, cancel := context.WithTimeout(ctx, socksTimeout)
		remote, err := tnet.DialContext(dialCtx, "udp", key)
		cancel()
		if err != nil {
			a.mu.Unlock()
			return
		}
		sourceHost := host
		sourcePort := port
		if address, ok := remote.RemoteAddr().(*net.UDPAddr); ok {
			sourceHost = address.IP.String()
			sourcePort = uint16(address.Port)
		}
		flow = &udpFlow{conn: remote, sourceHost: sourceHost, sourcePort: sourcePort}
		a.flows[key] = flow
		go a.readFlow(flow)
	}
	flow.clientAddr = clientAddr
	a.mu.Unlock()
	_, _ = flow.conn.Write(payload)
}

func (a *udpAssociation) readFlow(flow *udpFlow) {
	buffer := make([]byte, 65535)
	for {
		n, err := flow.conn.Read(buffer)
		if err != nil {
			a.mu.Lock()
			for key, candidate := range a.flows {
				if candidate == flow {
					delete(a.flows, key)
					break
				}
			}
			a.mu.Unlock()
			_ = flow.conn.Close()
			return
		}
		a.mu.Lock()
		clientAddr := flow.clientAddr
		a.mu.Unlock()
		if clientAddr == nil {
			continue
		}
		response := encodeSocksUDP(flow.sourceHost, flow.sourcePort, buffer[:n])
		if response != nil {
			_, _ = a.listener.WriteToUDP(response, clientAddr)
		}
	}
}

func (a *udpAssociation) closeFlows() {
	a.mu.Lock()
	flows := make([]*udpFlow, 0, len(a.flows))
	for _, flow := range a.flows {
		flows = append(flows, flow)
	}
	a.flows = map[string]*udpFlow{}
	a.mu.Unlock()
	for _, flow := range flows {
		_ = flow.conn.Close()
	}
}

func parseSocksUDPAddress(data []byte) (string, uint16, int, bool) {
	if len(data) < 1 {
		return "", 0, 0, false
	}
	switch data[0] {
	case 1:
		if len(data) < 7 {
			return "", 0, 0, false
		}
		return net.IP(data[1:5]).String(), binary.BigEndian.Uint16(data[5:7]), 7, true
	case 3:
		if len(data) < 2 {
			return "", 0, 0, false
		}
		length := int(data[1])
		if len(data) < 2+length+2 {
			return "", 0, 0, false
		}
		return string(data[2 : 2+length]),
			binary.BigEndian.Uint16(data[2+length : 2+length+2]),
			2 + length + 2,
			true
	case 4:
		if len(data) < 19 {
			return "", 0, 0, false
		}
		return net.IP(data[1:17]).String(), binary.BigEndian.Uint16(data[17:19]), 19, true
	default:
		return "", 0, 0, false
	}
}

func encodeSocksUDP(host string, port uint16, payload []byte) []byte {
	ip := net.ParseIP(host)
	if ip == nil {
		return nil
	}
	packet := []byte{0, 0, 0}
	if ip4 := ip.To4(); ip4 != nil {
		packet = append(packet, 1)
		packet = append(packet, ip4...)
	} else {
		packet = append(packet, 4)
		packet = append(packet, ip.To16()...)
	}
	var encoded [2]byte
	binary.BigEndian.PutUint16(encoded[:], port)
	packet = append(packet, encoded[:]...)
	return append(packet, payload...)
}

func readSocksHost(client net.Conn, atyp byte) (string, bool) {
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
