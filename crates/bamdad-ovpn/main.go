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
	"errors"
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
	"runtime"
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
	// coreHello is the first datagram the core sends so this bridge learns its
	// ephemeral UDP port. It is not an IP packet and must not reach the stack.
	coreHello = "BAMDAD"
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

// pollTunCounters feeds /traffic from the kernel TUN counters. From the host's
// point of view the first value is packets the core wrote into the kernel
// (download) and the second is packets the kernel handed to the core (upload).
func pollTunCounters(ctx context.Context, name string, counters *byteCounters) {
	for {
		select {
		case <-ctx.Done():
			return
		default:
		}
		down, up := readTunCounters(name)
		counters.down.Store(down)
		counters.up.Store(up)
		time.Sleep(time.Second)
	}
}

// parseDarwinNetstat extracts interface byte counters from `netstat -bI`.
func parseDarwinNetstat(name, output string) (uint64, uint64) {
	inIndex, outIndex := -1, -1
	for _, line := range strings.Split(output, "\n") {
		fields := strings.Fields(line)
		if len(fields) == 0 {
			continue
		}
		if fields[0] == "Name" {
			for i, field := range fields {
				switch field {
				case "Ibytes":
					inIndex = i
				case "Obytes":
					outIndex = i
				}
			}
			continue
		}
		if inIndex < 0 || outIndex < 0 || len(fields) <= inIndex || len(fields) <= outIndex {
			continue
		}
		if fields[0] != name {
			continue
		}
		inBytes, errIn := strconv.ParseUint(fields[inIndex], 10, 64)
		outBytes, errOut := strconv.ParseUint(fields[outIndex], 10, 64)
		if errIn == nil && errOut == nil {
			return inBytes, outBytes
		}
	}
	return 0, 0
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
	Close() error
}

// packetBridge owns the loopback UDP socket between the OpenVPN core and the
// gVisor netstack. The download reader is persistent; the device can be
// swapped when the server pushes a different tunnel address on reconnect.
type packetBridge struct {
	packet   *net.UDPConn
	counters *byteCounters
	peer     atomic.Pointer[net.UDPAddr]
	mu       sync.Mutex
	current  packetDevice
	key      string
}

func newPacketBridge(packet *net.UDPConn, counters *byteCounters) *packetBridge {
	return &packetBridge{packet: packet, counters: counters}
}

func (b *packetBridge) device() packetDevice {
	b.mu.Lock()
	defer b.mu.Unlock()
	return b.current
}

func (b *packetBridge) matches(key string) bool {
	b.mu.Lock()
	defer b.mu.Unlock()
	return b.current != nil && b.key == key
}

func (b *packetBridge) setDevice(key string, device packetDevice) {
	b.mu.Lock()
	old := b.current
	b.current = device
	b.key = key
	b.mu.Unlock()
	if old != nil {
		_ = old.Close()
	}
	if device != nil {
		b.startUpload(device)
	}
}

func main() {
	configPath := flag.String("config", "", "OpenVPN .ovpn profile")
	authUser := flag.String("auth-user", "", "OpenVPN username")
	authPass := flag.String("auth-pass", "", "OpenVPN password")
	authFile := flag.String("auth-file", "", "file with username/password/response lines")
	authRetry := flag.String("auth-retry", "", "OpenVPN auth-retry policy")
	keyPass := flag.String("key-pass", "", "private key password")
	socksPort := flag.Int("socks-port", 0, "loopback SOCKS5 port")
	httpPort := flag.Int("http-port", 0, "loopback HTTP proxy port")
	statsPort := flag.Int("stats-port", 0, "loopback stats HTTP port")
	nativeTun := flag.Bool("native-tun", false, "use a helper-owned TUN instead of the gVisor netstack")
	tunFD := flag.Int("tun-fd", 3, "inherited TUN descriptor for --native-tun")
	controlFile := flag.String("control-file", "", "helper control file for --native-tun")
	controlAck := flag.String("control-ack", "", "helper control acknowledgement file")
	readyFile := flag.String("ready-file", "", "write this file once --native-tun is connected")
	dnsOverride := flag.String("dns", "", "comma-separated DNS override")
	corePath := flag.String("core", "", "bamdad-ovpn-core binary")
	flag.Parse()

	if *authFile != "" {
		// The core reads this at connect time; remove it when supervision
		// ends so credentials do not linger on disk.
		defer os.Remove(*authFile)
	}

	if *configPath == "" {
		log.Fatal("--config is required")
	}
	if *nativeTun && runtime.GOOS == "windows" {
		log.Fatal("--native-tun is not implemented on Windows yet")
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

	// In proxy mode the core writes raw IP packets to this UDP socket and the
	// gVisor netstack owns the other end. In native-TUN mode the helper passes
	// a kernel descriptor as fd 3 and none of that exists.
	var packet *net.UDPConn
	packetPort := 0
	if !*nativeTun {
		var err error
		packet, err = net.ListenUDP("udp4", &net.UDPAddr{IP: net.IPv4(127, 0, 0, 1)})
		if err != nil {
			log.Fatalf("packet bridge: %v", err)
		}
		defer packet.Close()
		// Give the encrypted-side bridge room for large receive bursts. The
		// core already asks for 4 MiB; mirror and raise it here so neither end
		// drops datagrams under load. Failures are non-fatal on platforms that
		// cap them.
		_ = packet.SetReadBuffer(8 * 1024 * 1024)
		_ = packet.SetWriteBuffer(8 * 1024 * 1024)
		packetPort = packet.LocalAddr().(*net.UDPAddr).Port
	}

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
	if *nativeTun {
		if name := os.Getenv("BAMDAD_TUN_NAME"); name != "" {
			go pollTunCounters(ctx, name, counters)
		}
	}

	args := []string{"--config", *configPath}
	nativeFD := *tunFD
	if *nativeTun {
		args = append(args, "--tun-fd", strconv.Itoa(nativeFD))
	} else {
		args = append(args, "--packet-port", strconv.Itoa(packetPort))
	}
	if *authFile != "" {
		// Prefer the file over argv so the password is not visible in process
		// listings. The core reads username, password, and an optional static
		// challenge response from it.
		args = append(args, "--auth-file", *authFile)
	}
	if *authUser != "" || *authPass != "" {
		args = append(args, "--auth-user", *authUser, "--auth-pass", *authPass)
	}
	if *keyPass != "" {
		args = append(args, "--key-pass", *keyPass)
	}
	if *authRetry != "" {
		args = append(args, "--auth-retry", *authRetry)
	}
	if info, err := os.Stat(*corePath); err != nil {
		log.Printf("OpenVPN core %s: %v", *corePath, err)
	} else {
		log.Printf("starting OpenVPN core %s (%d bytes)", *corePath, info.Size())
	}
	// The core is a separate process. A Windows loader failure (missing
	// Visual C++ DLL, wrong architecture, quarantined file) exits before it
	// can write a byte, which used to surface only as "did not connect".
	// Probing --version turns that into an actionable message.
	probe := exec.Command(*corePath, "--version")
	if probe.SysProcAttr == nil {
		probe.SysProcAttr = &syscall.SysProcAttr{}
	}
	hideConsole(probe.SysProcAttr)
	if output, err := probe.CombinedOutput(); err != nil {
		log.Printf("OpenVPN core failed to start: %v%s", err, describeCoreExit(err))
		log.Printf("OpenVPN core directory %s: %s", filepath.Dir(*corePath),
			joinNames(filepath.Dir(*corePath)))
		if *authFile != "" {
			_ = os.Remove(*authFile)
		}
		os.Exit(1)
	} else if version := strings.TrimSpace(string(output)); version != "" {
		log.Printf("OpenVPN core: %s", strings.SplitN(version, "\n", 2)[0])
	}
	// The Windows core writes crash reports here; clear an old one so a report
	// read after this run always belongs to this core process.
	crashReport := crashReportPath()
	if crashReport != "" {
		_ = os.Remove(crashReport)
	}
	core := exec.Command(*corePath, args...)
	// The app has no console on Windows; without CREATE_NO_WINDOW the core
	// would open a terminal window for every connection.
	if core.SysProcAttr == nil {
		core.SysProcAttr = &syscall.SysProcAttr{}
	}
	hideConsole(core.SysProcAttr)
	core.Stderr = os.Stderr
	if *nativeTun {
		tunFile := os.NewFile(uintptr(*tunFD), "bamdad-tun")
		if tunFile == nil {
			log.Fatalf("invalid tun fd %d", *tunFD)
		}
		// ExtraFiles[0] becomes fd 3 in the child, matching --tun-fd 3.
		core.ExtraFiles = []*os.File{tunFile}
	}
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

	var tnet atomic.Pointer[netstack.Net]
	var socksListener net.Listener
	var httpListener net.Listener
	connected := false
	var bridge *packetBridge
	if packet != nil {
		bridge = newPacketBridge(packet, counters)
		bridge.startDownload()
	}

	go func() {
		signals := make(chan os.Signal, 1)
		signal.Notify(signals, syscall.SIGINT, syscall.SIGTERM)
		<-signals
		cancel()
		_ = core.Process.Kill()
	}()

	scanner := bufio.NewScanner(stdout)
	scanner.Buffer(make([]byte, 64*1024), 4*1024*1024)
scanLoop:
	for scanner.Scan() {
		line := scanner.Text()
		switch {
		case strings.HasPrefix(line, "TUN "):
			if *nativeTun {
				var settings tunSettings
				if err := json.Unmarshal([]byte(strings.TrimPrefix(line, "TUN ")), &settings); err == nil {
					log.Printf("native tun settings: %+v", settings)
					if *controlFile != "" {
						var control strings.Builder
						for _, address := range settings.Addresses {
							fmt.Fprintf(&control, "replace-addr %s/%d %s\n",
								address.Addr, address.Prefix, address.Gateway)
						}
						mtu := settings.MTU
						if mtu <= 0 || mtu > defaultMTU {
							mtu = defaultMTU
						}
						fmt.Fprintf(&control, "mtu %d\n", mtu)
						for _, raw := range settings.Routes {
							var route struct {
								Addr   string `json:"addr"`
								Prefix int    `json:"prefix"`
								IPv6   bool   `json:"ipv6"`
							}
							if json.Unmarshal(raw, &route) == nil && route.Prefix > 0 {
								fmt.Fprintf(&control, "route %s/%d\n", route.Addr, route.Prefix)
							}
						}
						if strings.TrimSpace(*dnsOverride) == "" {
							dnsValues := settings.DNS
							if len(dnsValues) == 0 {
								dnsValues = []string{"1.1.1.1", "8.8.8.8"}
							}
							for _, server := range dnsValues {
								if _, err := netip.ParseAddr(strings.TrimSpace(server)); err == nil {
									fmt.Fprintf(&control, "dns %s\n", strings.TrimSpace(server))
								}
							}
						}
						acknowledged := *controlAck == ""
						if err := os.WriteFile(*controlFile, []byte(control.String()), 0600); err != nil {
							log.Printf("native tun control: %v", err)
						} else if *controlAck != "" {
							_ = os.Remove(*controlAck)
							for i := 0; i < 40; i++ {
								if data, err := os.ReadFile(*controlAck); err == nil {
									_ = os.Remove(*controlAck)
									if strings.TrimSpace(string(data)) == "ok" {
										acknowledged = true
									}
									break
								}
								time.Sleep(100 * time.Millisecond)
							}
						}
						if !acknowledged {
							log.Printf("native tun control was not acknowledged by the helper")
							_ = core.Process.Kill()
							break scanLoop
						}
					}
				}
				_, _ = fmt.Fprintln(stdin, "TUN_OK")
				break
			}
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
			setDialAddresses(addresses)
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
			if mtu <= 0 || mtu > defaultMTU {
				mtu = defaultMTU
			}
			key := fmt.Sprintf("%v|%v|%d", addresses, dns, mtu)
			if !bridge.matches(key) {
				log.Printf("tun settings: addresses=%v dns=%v mtu=%d", addresses, dns, mtu)
				device, network, err := netstack.CreateNetTUN(addresses, dns, mtu)
				if err != nil {
					log.Printf("netstack: %v", err)
					_ = core.Process.Kill()
					break
				}
				tnet.Store(network)
				bridge.setDevice(key, device)
			}
			_, _ = fmt.Fprintln(stdin, "TUN_OK")
		case strings.HasPrefix(line, "EVENT "):
			var event coreEvent
			if err := json.Unmarshal([]byte(strings.TrimPrefix(line, "EVENT ")), &event); err != nil {
				continue
			}
			if event.Name == "CONNECTED" && !connected {
				if *nativeTun {
					connected = true
					// The app's engine readiness check is SOCKS-based; native
					// tunnel startup is driven by the helper state instead.
					fmt.Printf("READY 0\n")
					_ = os.Stdout.Sync()
					if *readyFile != "" {
						_ = os.WriteFile(*readyFile, []byte("ready\n"), 0600)
					}
					log.Printf("OpenVPN connected on the helper-owned tun")
					continue
				}
				network := tnet.Load()
				if network == nil {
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
				go serveSocks(ctx, listener, &tnet)
				if *httpPort > 0 {
					httpListenerValue, err := net.Listen("tcp", fmt.Sprintf("127.0.0.1:%d", *httpPort))
					if err != nil {
						log.Printf("HTTP proxy listener: %v", err)
					} else {
						httpListener = httpListenerValue
						go serveHTTPProxy(ctx, httpListenerValue, &tnet)
					}
				}
			}
			// Surface every core event. The app log is the only diagnostic
			// a user can send back from Windows/macOS, and a failed connect
			// used to end with just "did not connect".
			if event.Info != "" {
				log.Printf("OpenVPN event %s: %s", event.Name, event.Info)
			} else {
				log.Printf("OpenVPN event %s", event.Name)
			}
		case strings.HasPrefix(line, "TRAFFIC "):
			var up, down uint64
			if _, err := fmt.Sscanf(strings.TrimPrefix(line, "TRAFFIC "), "%d %d", &up, &down); err == nil {
				counters.up.Store(up)
				counters.down.Store(down)
			}
		case strings.HasPrefix(line, "LOG "):
			log.Print(strings.TrimPrefix(line, "LOG "))
		default:
			// The core and its startup path can write plain text to stdout
			// (for example a crash handler or a config warning). Keep it
			// instead of dropping the only clue to a silent exit.
			if text := strings.TrimSpace(line); text != "" {
				log.Printf("OpenVPN: %s", text)
			}
		}
	}
	if err := scanner.Err(); err != nil {
		log.Printf("OpenVPN core output: %v", err)
	}
	if err := core.Wait(); err != nil {
		log.Printf("OpenVPN core exited: %v%s", err, describeCoreExit(err))
		if crashReport != "" {
			if data, readErr := os.ReadFile(crashReport); readErr == nil && len(data) > 0 {
				log.Printf("OpenVPN crash report:\n%s", strings.TrimSpace(string(data)))
			}
		}
		if isMissingDLL(err) {
			// A loader failure leaves no other trace: the process dies
			// before main(). List what is installed so the next report
			// shows whether the Visual C++ runtime was shipped.
			log.Printf("OpenVPN core directory %s: %s", filepath.Dir(*corePath),
				joinNames(filepath.Dir(*corePath)))
		}
	} else {
		log.Print("OpenVPN core exited cleanly")
	}
	if socksListener != nil {
		_ = socksListener.Close()
	}
	if httpListener != nil {
		_ = httpListener.Close()
	}
	if !connected {
		log.Print("OpenVPN did not connect")
		if *authFile != "" {
			_ = os.Remove(*authFile)
		}
		os.Exit(1)
	}
}

// describeCoreExit annotates Windows loader exit codes so a user report says
// what is broken instead of only "did not connect".
func describeCoreExit(err error) string {
	if runtime.GOOS != "windows" {
		return ""
	}
	var exitErr *exec.ExitError
	if !errors.As(err, &exitErr) {
		return ""
	}
	switch uint32(exitErr.ExitCode()) {
	case 0xc0000135:
		return " (a required DLL is missing; the Visual C++ runtime must be next to the core)"
	case 0xc0000139:
		return " (a DLL export is missing; mixed Visual C++ runtime versions)"
	case 0xc000007b:
		return " (wrong architecture; a 32-bit DLL in a 64-bit process)"
	case 0xc0000005:
		return " (access violation)"
	case 0xc0000409:
		return " (terminated by a stack/security check)"
	}
	return ""
}

func crashReportPath() string {
	if runtime.GOOS != "windows" {
		return ""
	}
	temp := os.Getenv("TEMP")
	if temp == "" {
		temp = os.TempDir()
	}
	return filepath.Join(temp, "bamdad-ovpn-crash.log")
}

func isMissingDLL(err error) bool {
	if runtime.GOOS != "windows" {
		return false
	}
	var exitErr *exec.ExitError
	return errors.As(err, &exitErr) && uint32(exitErr.ExitCode()) == 0xc0000135
}

func joinNames(dir string) string {
	entries, err := os.ReadDir(dir)
	if err != nil {
		return err.Error()
	}
	names := make([]string, 0, len(entries))
	for _, entry := range entries {
		names = append(names, entry.Name())
	}
	return strings.Join(names, ", ")
}

// startPacketDownload copies decrypted packets from the OpenVPN core into the
// current netstack. It runs once and follows device swaps, so a reconnect that
// changes the tunnel address does not leave a stale reader behind.
func (b *packetBridge) startDownload() {
	buffer := make([]byte, 65535)
	go func() {
		for {
			n, address, err := b.packet.ReadFromUDP(buffer)
			if err != nil {
				return
			}
			b.peer.Store(address)
			if n < 1 {
				continue
			}
			if n == len(coreHello) && string(buffer[:n]) == coreHello {
				// The core sends a small hello datagram first so this side
				// learns its ephemeral UDP port. 'B' has an IP version nibble
				// of 4, so this has to be filtered before the version check.
				continue
			}
			version := buffer[0] >> 4
			if version != 4 && version != 6 {
				continue
			}
			// OpenVPN -> netstack is the download direction.
			b.counters.down.Add(uint64(n))
			if b.counters.down.Load() == uint64(n) {
				log.Printf("first OpenVPN packet: %d bytes (version %d)", n, version)
			}
			if device := b.device(); device != nil {
				if _, err := device.Write([][]byte{buffer[:n]}, 0); err != nil {
					log.Printf("netstack write: %v", err)
				}
			}
		}
	}()
}

// startPacketUpload copies packets produced by the netstack back to the
// OpenVPN core. Each netstack device gets its own reader; closing the device
// ends this goroutine.
func (b *packetBridge) startUpload(device packetDevice) {
	readBuffers := [][]byte{make([]byte, 65535)}
	readSizes := make([]int, 1)
	go func() {
		for {
			if _, err := device.Read(readBuffers, readSizes, 0); err != nil {
				return
			}
			n := readSizes[0]
			if n <= 0 {
				continue
			}
			// Netstack -> OpenVPN is the upload direction.
			b.counters.up.Add(uint64(n))
			if b.counters.up.Load() == uint64(n) {
				log.Printf("first netstack packet: %d bytes (version %d)", n,
					readBuffers[0][0]>>4)
			}
			if target := b.peer.Load(); target != nil {
				_, _ = b.packet.WriteToUDP(readBuffers[0][:n], target)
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

func serveSocks(ctx context.Context, listener net.Listener, tnet *atomic.Pointer[netstack.Net]) {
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

// serveHTTPProxy exposes an HTTP proxy (CONNECT and absolute-form requests)
// over the same netstack. Windows only has one manual proxy field, so the
// system proxy uses this port for OpenVPN just like the Xray/sing-box mixed
// inbound.
func serveHTTPProxy(ctx context.Context, listener net.Listener, tnet *atomic.Pointer[netstack.Net]) {
	transport := &http.Transport{
		Proxy: nil,
		DialContext: func(dialCtx context.Context, network, address string) (net.Conn, error) {
			current := tnet.Load()
			if current == nil {
				return nil, fmt.Errorf("netstack is not ready")
			}
			return current.DialContext(dialCtx, preferredNetwork(network), address)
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

func handleHTTPConnect(writer http.ResponseWriter, request *http.Request, tnet *atomic.Pointer[netstack.Net]) {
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
	current := tnet.Load()
	if current == nil {
		_, _ = client.Write([]byte("HTTP/1.1 503 Service Unavailable\r\n\r\n"))
		return
	}
	dialCtx, cancel := context.WithTimeout(request.Context(), socksTimeout)
	defer cancel()
	remote, err := current.DialContext(dialCtx, preferredNetwork("tcp"), request.Host)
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

func handleSocks(ctx context.Context, tnet *atomic.Pointer[netstack.Net], client net.Conn) {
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
	network := tnet.Load()
	if network == nil {
		writeSocksReply(client, 1, nil)
		return
	}
	switch head[1] {
	case 1:
		dialCtx, cancel := context.WithTimeout(ctx, socksTimeout)
		defer cancel()
		remote, err := network.DialContext(dialCtx, preferredNetwork("tcp"), net.JoinHostPort(host, strconv.Itoa(int(port))))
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
		serveSocksUDP(ctx, network, client)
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
