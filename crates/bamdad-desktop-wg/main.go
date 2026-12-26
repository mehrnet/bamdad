// SPDX-License-Identifier: MIT
//
// Bamdad desktop WireGuard/AmneziaWG sidecar.
//
// Runs a .conf in userspace (amneziawg-go + gVisor netstack), exposes a local
// SOCKS5 listener, and reports byte counters over a tiny loopback HTTP API.
// The desktop TUN helper routes system traffic into the SOCKS listener, so no
// kernel WireGuard and no platform VPN API are needed.

package main

import (
	"context"
	"encoding/base64"
	"encoding/binary"
	"encoding/hex"
	"encoding/json"
	"flag"
	"fmt"
	"io"
	"log"
	"net"
	"net/http"
	"net/netip"
	"os"
	"os/signal"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"syscall"
	"time"

	"github.com/amnezia-vpn/amneziawg-go/conn"
	"github.com/amnezia-vpn/amneziawg-go/device"
	"github.com/amnezia-vpn/amneziawg-go/tun"
	"github.com/amnezia-vpn/amneziawg-go/tun/netstack"
)

const (
	defaultMTU     = 1420
	defaultDNS     = "1.1.1.1"
	socksTimeout   = 12 * time.Second
	configMaxBytes = 1 << 20
)

type dialNetworkPrefs struct {
	tcp string
	udp string
}

var activeDialPrefs atomic.Pointer[dialNetworkPrefs]

// setDialAddresses picks the transport family the gVisor netstack should try
// first. gVisor orders AAAA before A whenever an IPv6 address is configured,
// even when the tunnel/server only has IPv4 egress; a handful of unreachable
// AAAA attempts can then outlast the caller's whole timeout.
func setDialAddresses(addresses []netip.Addr) {
	hasV4, hasV6 := false, false
	for _, address := range addresses {
		if address.Is4() {
			hasV4 = true
		} else if address.Is6() {
			hasV6 = true
		}
	}
	prefs := &dialNetworkPrefs{tcp: "tcp", udp: "udp"}
	if hasV4 && !hasV6 {
		prefs.tcp, prefs.udp = "tcp4", "udp4"
	} else if hasV6 && !hasV4 {
		prefs.tcp, prefs.udp = "tcp6", "udp6"
	}
	// A dual-stack tunnel must accept both families; forcing tcp4/udp4 would
	// make every IPv6-only destination unreachable while IPv4 probes stayed green.
	activeDialPrefs.Store(prefs)
}

func preferredNetwork(base string) string {
	prefs := activeDialPrefs.Load()
	if prefs == nil {
		return base
	}
	if strings.HasPrefix(base, "udp") {
		return prefs.udp
	}
	return prefs.tcp
}

type peerConfig struct {
	publicKey  string
	preshared  string
	endpoint   string
	allowedIPs []string
	keepalive  int
}

type tunnelConfig struct {
	privateKey string
	addresses  []netip.Addr
	dns        []netip.Addr
	mtu        int
	settings   []string
	peers      []peerConfig
}

func main() {
	configPath := flag.String("config", "", "WireGuard/AmneziaWG .conf file (stdin when empty)")
	socksPort := flag.Int("socks-port", 0, "loopback SOCKS5 port (0 chooses one)")
	httpPort := flag.Int("http-port", 0, "loopback HTTP proxy port (0 disables)")
	statsPort := flag.Int("stats-port", 0, "loopback stats HTTP port (0 chooses one)")
	dnsOverride := flag.String("dns", "", "comma-separated custom DNS servers overriding the profile")
	flag.Parse()

	raw, err := readConfig(*configPath)
	if err != nil {
		log.Fatalf("config: %v", err)
	}
	config, err := parseConfig(raw)
	if err != nil {
		log.Fatalf("config: %v", err)
	}
	if strings.TrimSpace(*dnsOverride) != "" {
		servers, err := parseDNSServers(*dnsOverride)
		if err != nil {
			log.Fatalf("dns: %v", err)
		}
		config.dns = servers
	}
	setDialAddresses(config.addresses)

	netDev, tnet, err := netstack.CreateNetTUN(config.addresses, config.dns, config.mtu)
	if err != nil {
		log.Fatalf("netstack: %v", err)
	}
	// Count decrypted IP traffic at the TUN boundary. The device's UAPI
	// tx_bytes/rx_bytes counters measure encrypted WireGuard packets, so they
	// include transport overhead, padding and retransmissions; users expect
	// the same payload numbers as the OpenVPN/kernel paths.
	traffic := &trafficCounters{}
	tunDev := &countingTun{Device: netDev, counters: traffic}
	logger := device.NewLogger(device.LogLevelError, "bamdad-wg")
	dev := device.NewDevice(tunDev, conn.NewStdNetBind(), logger)
	if err := dev.IpcSet(config.uapi()); err != nil {
		dev.Close()
		log.Fatalf("IpcSet: %v", err)
	}
	if err := dev.Up(); err != nil {
		dev.Close()
		log.Fatalf("device up: %v", err)
	}
	defer dev.Close()

	socksListener, err := net.Listen("tcp", fmt.Sprintf("127.0.0.1:%d", *socksPort))
	if err != nil {
		log.Fatalf("SOCKS listener: %v", err)
	}
	// Windows has one manual proxy field; expose the HTTP proxy on the same
	// port Xray/sing-box use for their mixed listener. It must be listening
	// before READY because the app enables the system proxy on readiness.
	var httpListener net.Listener
	if *httpPort > 0 {
		httpListener, err = net.Listen("tcp", fmt.Sprintf("127.0.0.1:%d", *httpPort))
		if err != nil {
			_ = socksListener.Close()
			log.Fatalf("HTTP proxy listener: %v", err)
		}
	}
	socksPortValue := socksListener.Addr().(*net.TCPAddr).Port
	fmt.Printf("READY %d\n", socksPortValue)
	_ = os.Stdout.Sync()

	statsListener, err := net.Listen("tcp", fmt.Sprintf("127.0.0.1:%d", *statsPort))
	if err != nil {
		_ = socksListener.Close()
		if httpListener != nil {
			_ = httpListener.Close()
		}
		log.Fatalf("stats listener: %v", err)
	}
	statsPortValue := statsListener.Addr().(*net.TCPAddr).Port
	fmt.Printf("STATS %d\n", statsPortValue)
	_ = os.Stdout.Sync()

	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	stats := &byteCounters{counters: traffic}
	go serveStats(ctx, statsListener, stats)
	go serveSocks(ctx, socksListener, tnet)
	if httpListener != nil {
		go serveHTTPProxy(ctx, httpListener, tnet)
	}

	signals := make(chan os.Signal, 1)
	signal.Notify(signals, syscall.SIGINT, syscall.SIGTERM)
	<-signals
	cancel()
	_ = statsListener.Close()
	_ = socksListener.Close()
	if httpListener != nil {
		_ = httpListener.Close()
	}
}

// serveHTTPProxy exposes CONNECT and absolute-form HTTP for the Windows system
// proxy and for macOS/Linux web/secure-web proxy settings.
func serveHTTPProxy(ctx context.Context, listener net.Listener, tnet *netstack.Net) {
	transport := &http.Transport{
		Proxy: nil,
		DialContext: func(dialCtx context.Context, network, address string) (net.Conn, error) {
			return tnet.DialContext(dialCtx, preferredNetwork(network), address)
		},
		ForceAttemptHTTP2: false,
		DisableKeepAlives: true,
	}
	handler := http.HandlerFunc(func(writer http.ResponseWriter, request *http.Request) {
		if request.Method == http.MethodConnect {
			handleHTTPConnect(writer, request, tnet)
			return
		}
		if !request.URL.IsAbs() {
			http.Error(writer, "proxy requires an absolute URI", http.StatusBadRequest)
			return
		}
		outbound := request.Clone(request.Context())
		outbound.RequestURI = ""
		if outbound.URL.Scheme == "" {
			outbound.URL.Scheme = "http"
		}
		outbound.Host = outbound.URL.Host
		outbound.Header.Del("Proxy-Connection")
		outbound.Header.Del("Proxy-Authorization")
		outbound.Close = true
		response, err := transport.RoundTrip(outbound)
		if err != nil {
			http.Error(writer, err.Error(), http.StatusBadGateway)
			return
		}
		defer response.Body.Close()
		for key, values := range response.Header {
			for _, value := range values {
				writer.Header().Add(key, value)
			}
		}
		writer.WriteHeader(response.StatusCode)
		_, _ = io.Copy(writer, response.Body)
	})
	server := &http.Server{
		Handler:           handler,
		ReadHeaderTimeout: socksTimeout,
	}
	go func() {
		<-ctx.Done()
		_ = server.Close()
	}()
	_ = server.Serve(listener)
}

func handleHTTPConnect(writer http.ResponseWriter, request *http.Request, tnet *netstack.Net) {
	hijacker, ok := writer.(http.Hijacker)
	if !ok {
		http.Error(writer, "CONNECT is not supported", http.StatusInternalServerError)
		return
	}
	client, _, err := hijacker.Hijack()
	if err != nil {
		return
	}
	defer client.Close()
	dialCtx, cancel := context.WithTimeout(request.Context(), socksTimeout)
	defer cancel()
	remote, err := tnet.DialContext(dialCtx, preferredNetwork("tcp"), request.Host)
	if err != nil {
		_, _ = client.Write([]byte("HTTP/1.1 502 Bad Gateway\r\n\r\n"))
		return
	}
	defer remote.Close()
	if _, err := client.Write([]byte("HTTP/1.1 200 Connection Established\r\n\r\n")); err != nil {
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

func readConfig(path string) (string, error) {
	var data []byte
	var err error
	if path == "" {
		data, err = io.ReadAll(io.LimitReader(os.Stdin, configMaxBytes))
	} else {
		data, err = os.ReadFile(path)
	}
	if err != nil {
		return "", err
	}
	if len(data) == 0 {
		return "", fmt.Errorf("empty config")
	}
	return string(data), nil
}

func parseConfig(raw string) (tunnelConfig, error) {
	config := tunnelConfig{mtu: defaultMTU}
	section := ""
	for _, line := range strings.Split(raw, "\n") {
		line = strings.TrimSpace(line)
		if line == "" || strings.HasPrefix(line, "#") || strings.HasPrefix(line, ";") {
			continue
		}
		if strings.HasPrefix(line, "[") && strings.HasSuffix(line, "]") {
			section = strings.ToLower(strings.Trim(line, "[]"))
			if section == "peer" {
				config.peers = append(config.peers, peerConfig{})
			}
			continue
		}
		key, value, ok := strings.Cut(line, "=")
		if !ok {
			continue
		}
		key = strings.ToLower(strings.TrimSpace(key))
		value = strings.TrimSpace(value)
		switch section {
		case "interface":
			switch key {
			case "privatekey":
				config.privateKey = value
			case "address":
				for _, item := range splitList(value) {
					addr, err := netip.ParsePrefix(item)
					if err != nil {
						return config, fmt.Errorf("address %q: %w", item, err)
					}
					config.addresses = append(config.addresses, addr.Addr())
				}
			case "dns":
				for _, item := range splitList(value) {
					item = strings.TrimSpace(item)
					if item == "" {
						continue
					}
					addr, err := netip.ParseAddr(item)
					if err == nil {
						config.dns = append(config.dns, addr)
					}
				}
			case "mtu":
				if parsed, err := strconv.Atoi(value); err == nil && parsed > 0 {
					config.mtu = parsed
				}
			case "jc", "jmin", "jmax", "s1", "s2", "s3", "s4",
				"h1", "h2", "h3", "h4", "i1", "i2", "i3", "i4", "i5":
				config.settings = append(config.settings, fmt.Sprintf("%s=%s", key, value))
			}
		case "peer":
			if len(config.peers) == 0 {
				config.peers = append(config.peers, peerConfig{})
			}
			peer := &config.peers[len(config.peers)-1]
			switch key {
			case "publickey":
				peer.publicKey = value
			case "presharedkey":
				peer.preshared = value
			case "endpoint":
				peer.endpoint = value
			case "allowedips":
				for _, item := range splitList(value) {
					if _, err := netip.ParsePrefix(item); err != nil {
						return config, fmt.Errorf("allowed IP %q: %w", item, err)
					}
					peer.allowedIPs = append(peer.allowedIPs, item)
				}
			case "persistentkeepalive":
				if parsed, err := strconv.Atoi(value); err == nil {
					peer.keepalive = parsed
				}
			}
		}
	}
	if config.privateKey == "" {
		return config, fmt.Errorf("missing PrivateKey")
	}
	if len(config.addresses) == 0 {
		return config, fmt.Errorf("missing Address")
	}
	if len(config.dns) == 0 {
		config.dns = []netip.Addr{netip.MustParseAddr(defaultDNS)}
	}
	if len(config.peers) == 0 {
		return config, fmt.Errorf("missing peer PublicKey")
	}
	for index, peer := range config.peers {
		if peer.publicKey == "" {
			return config, fmt.Errorf("peer %d is missing PublicKey", index+1)
		}
	}
	return config, nil
}

func parseDNSServers(value string) ([]netip.Addr, error) {
	var servers []netip.Addr
	for _, raw := range strings.FieldsFunc(value, func(r rune) bool {
		return r == ',' || r == ' ' || r == '\t' || r == '\n'
	}) {
		raw = strings.TrimSpace(raw)
		if raw == "" {
			continue
		}
		address, err := netip.ParseAddr(raw)
		if err != nil {
			return nil, fmt.Errorf("invalid DNS server %q: %w", raw, err)
		}
		servers = append(servers, address)
	}
	if len(servers) == 0 {
		return nil, fmt.Errorf("empty DNS server list")
	}
	return servers, nil
}

func splitList(value string) []string {
	return strings.FieldsFunc(value, func(r rune) bool {
		return r == ',' || r == ' ' || r == '\t'
	})
}

func keyHex(value string) (string, error) {
	raw, err := base64.StdEncoding.DecodeString(strings.TrimSpace(value))
	if err != nil {
		return "", err
	}
	if len(raw) != 32 {
		return "", fmt.Errorf("key is %d bytes, want 32", len(raw))
	}
	return hex.EncodeToString(raw), nil
}

func (config tunnelConfig) uapi() string {
	var out strings.Builder
	privateKey, err := keyHex(config.privateKey)
	if err != nil {
		log.Fatalf("private key: %v", err)
	}
	fmt.Fprintf(&out, "private_key=%s\n", privateKey)
	for _, setting := range config.settings {
		out.WriteString(setting)
		out.WriteByte('\n')
	}
	out.WriteString("replace_peers=true\n")
	for _, peer := range config.peers {
		publicKey, err := keyHex(peer.publicKey)
		if err != nil {
			log.Fatalf("peer public key: %v", err)
		}
		fmt.Fprintf(&out, "public_key=%s\n", publicKey)
		if peer.preshared != "" {
			preshared, err := keyHex(peer.preshared)
			if err != nil {
				log.Fatalf("preshared key: %v", err)
			}
			fmt.Fprintf(&out, "preshared_key=%s\n", preshared)
		}
		if peer.endpoint != "" {
			endpoint, err := net.ResolveUDPAddr("udp", peer.endpoint)
			if err != nil {
				log.Fatalf("endpoint %q: %v", peer.endpoint, err)
			}
			fmt.Fprintf(&out, "endpoint=%s\n", endpoint.String())
		}
		for _, allowed := range peer.allowedIPs {
			fmt.Fprintf(&out, "allowed_ip=%s\n", allowed)
		}
		if peer.keepalive > 0 {
			fmt.Fprintf(&out, "persistent_keepalive_interval=%d\n", peer.keepalive)
		}
	}
	return out.String()
}

type trafficCounters struct {
	up   atomic.Uint64
	down atomic.Uint64
}

// countingTun wraps the gVisor netstack device. WireGuard reads packets that
// applications sent (upload) and writes the decrypted replies back into the
// stack (download), so the byte totals stay payload-accurate in both
// directions on every platform.
type countingTun struct {
	tun.Device
	counters *trafficCounters
}

func (counter *countingTun) Read(bufs [][]byte, sizes []int, offset int) (int, error) {
	n, err := counter.Device.Read(bufs, sizes, offset)
	var bytes uint64
	for index := 0; index < n && index < len(sizes); index++ {
		bytes += uint64(sizes[index])
	}
	if bytes > 0 {
		counter.counters.up.Add(bytes)
	}
	return n, err
}

func (counter *countingTun) Write(bufs [][]byte, offset int) (int, error) {
	n, err := counter.Device.Write(bufs, offset)
	var bytes uint64
	for index := 0; index < n && index < len(bufs); index++ {
		if length := len(bufs[index]) - offset; length > 0 {
			bytes += uint64(length)
		}
	}
	if bytes > 0 {
		counter.counters.down.Add(bytes)
	}
	return n, err
}

type byteCounters struct {
	counters *trafficCounters
	mu       sync.Mutex
	lastUp   uint64
	lastDown uint64
}

func (counters *byteCounters) sample() (up, down uint64) {
	counters.mu.Lock()
	defer counters.mu.Unlock()
	up = counters.counters.up.Load()
	down = counters.counters.down.Load()
	if up < counters.lastUp {
		counters.lastUp = 0
	}
	if down < counters.lastDown {
		counters.lastDown = 0
	}
	deltaUp := up - counters.lastUp
	deltaDown := down - counters.lastDown
	counters.lastUp = up
	counters.lastDown = down
	return deltaUp, deltaDown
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
		remote, err := tnet.DialContext(dialCtx, preferredNetwork("tcp"), net.JoinHostPort(host, strconv.Itoa(int(port))))
		if err != nil {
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
	// RFC 1928: the association ends when the TCP control connection closes.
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

func (a *udpAssociation) handleDatagram(
	ctx context.Context,
	tnet *netstack.Net,
	packet []byte,
	clientAddr *net.UDPAddr,
) {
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
		remote, err := tnet.DialContext(dialCtx, preferredNetwork("udp"), key)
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
		flow = &udpFlow{
			conn:       remote,
			sourceHost: sourceHost,
			sourcePort: sourcePort,
		}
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
