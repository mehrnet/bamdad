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
	"syscall"
	"time"

	"github.com/amnezia-vpn/amneziawg-go/conn"
	"github.com/amnezia-vpn/amneziawg-go/device"
	"github.com/amnezia-vpn/amneziawg-go/tun/netstack"
)

const (
	defaultMTU     = 1420
	defaultDNS     = "1.1.1.1"
	socksTimeout   = 12 * time.Second
	configMaxBytes = 1 << 20
)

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
	statsPort := flag.Int("stats-port", 0, "loopback stats HTTP port (0 chooses one)")
	flag.Parse()

	raw, err := readConfig(*configPath)
	if err != nil {
		log.Fatalf("config: %v", err)
	}
	config, err := parseConfig(raw)
	if err != nil {
		log.Fatalf("config: %v", err)
	}

	tunDev, tnet, err := netstack.CreateNetTUN(config.addresses, config.dns, config.mtu)
	if err != nil {
		log.Fatalf("netstack: %v", err)
	}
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
	socksPortValue := socksListener.Addr().(*net.TCPAddr).Port
	fmt.Printf("READY %d\n", socksPortValue)
	_ = os.Stdout.Sync()

	statsListener, err := net.Listen("tcp", fmt.Sprintf("127.0.0.1:%d", *statsPort))
	if err != nil {
		_ = socksListener.Close()
		log.Fatalf("stats listener: %v", err)
	}
	statsPortValue := statsListener.Addr().(*net.TCPAddr).Port
	fmt.Printf("STATS %d\n", statsPortValue)
	_ = os.Stdout.Sync()

	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	stats := &byteCounters{device: dev}
	go serveStats(ctx, statsListener, stats)
	go serveSocks(ctx, socksListener, tnet)

	signals := make(chan os.Signal, 1)
	signal.Notify(signals, syscall.SIGINT, syscall.SIGTERM)
	<-signals
	cancel()
	_ = statsListener.Close()
	_ = socksListener.Close()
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
			if len(config.peers) == 0 ||
				(key == "publickey" && config.peers[len(config.peers)-1].publicKey != "") {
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
	if len(config.peers) == 0 || config.peers[0].publicKey == "" {
		return config, fmt.Errorf("missing peer PublicKey")
	}
	return config, nil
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

type byteCounters struct {
	device *device.Device
	mu     sync.Mutex
	lastUp uint64
	lastDown uint64
}

func (counters *byteCounters) sample() (up, down uint64) {
	counters.mu.Lock()
	defer counters.mu.Unlock()
	config, err := counters.device.IpcGet()
	if err != nil {
		return 0, 0
	}
	for _, line := range strings.Split(config, "\n") {
		key, value, ok := strings.Cut(line, "=")
		if !ok {
			continue
		}
		parsed, err := strconv.ParseUint(value, 10, 64)
		if err != nil {
			continue
		}
		switch key {
		case "tx_bytes":
			up += parsed
		case "rx_bytes":
			down += parsed
		}
	}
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
	if _, err := io.ReadFull(client, head[:]); err != nil || head[0] != 5 || head[1] != 1 {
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
	dialCtx, cancel := context.WithTimeout(ctx, socksTimeout)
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
