package main

import (
	"net/netip"
	"testing"

	"github.com/amnezia-vpn/amneziawg-go/tun"
)

// stubDevice lets the counting wrapper be tested without a netstack.
type stubDevice struct {
	tun.Device
	readPackets  int
	writePackets int
}

func (device stubDevice) Read(bufs [][]byte, sizes []int, offset int) (int, error) {
	return device.readPackets, nil
}

func (device stubDevice) Write(bufs [][]byte, offset int) (int, error) {
	return device.writePackets, nil
}

func TestCountingTunCountsPlaintextDirection(t *testing.T) {
	counters := &trafficCounters{}
	device := &countingTun{
		Device:   stubDevice{readPackets: 2, writePackets: 2},
		counters: counters,
	}

	bufs := [][]byte{make([]byte, 100), make([]byte, 200)}
	sizes := []int{80, 150}
	if n, err := device.Read(bufs, sizes, 0); err != nil || n != 2 {
		t.Fatalf("Read = %d, %v", n, err)
	}
	if got := counters.up.Load(); got != 230 {
		t.Fatalf("upload = %d, want 230", got)
	}
	if got := counters.down.Load(); got != 0 {
		t.Fatalf("download = %d before any write", got)
	}

	writes := [][]byte{make([]byte, 300), make([]byte, 50)}
	if n, err := device.Write(writes, 10); err != nil || n != 2 {
		t.Fatalf("Write = %d, %v", n, err)
	}
	if got := counters.down.Load(); got != 330 {
		t.Fatalf("download = %d, want 330", got)
	}

	// The stats endpoint reports deltas, so the controller can accumulate
	// totals without losing traffic between polls.
	stats := &byteCounters{counters: counters}
	up, down := stats.sample()
	if up != 230 || down != 330 {
		t.Fatalf("first sample = %d/%d, want 230/330", up, down)
	}
	counters.up.Add(10)
	counters.down.Add(20)
	up, down = stats.sample()
	if up != 10 || down != 20 {
		t.Fatalf("second sample = %d/%d, want 10/20", up, down)
	}
}

func TestDualStackKeepsBothDialFamilies(t *testing.T) {
	setDialAddresses([]netip.Addr{
		netip.MustParseAddr("10.0.0.2"),
		netip.MustParseAddr("fd00::2"),
	})
	if got := preferredNetwork("tcp"); got != "tcp" {
		t.Fatalf("dual-stack tcp network = %q, want tcp", got)
	}
	if got := preferredNetwork("udp"); got != "udp" {
		t.Fatalf("dual-stack udp network = %q, want udp", got)
	}
	setDialAddresses([]netip.Addr{netip.MustParseAddr("10.0.0.2")})
	if got := preferredNetwork("tcp"); got != "tcp4" {
		t.Fatalf("IPv4-only tcp network = %q, want tcp4", got)
	}
	setDialAddresses([]netip.Addr{netip.MustParseAddr("fd00::2")})
	if got := preferredNetwork("udp"); got != "udp6" {
		t.Fatalf("IPv6-only udp network = %q, want udp6", got)
	}
}

func TestParseConfigSplitsPeersBySectionAndParsesDualStack(t *testing.T) {
	raw := `[Interface]
PrivateKey = AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=
Address = 10.0.0.2/32, fd00::2/128
DNS = 1.1.1.1
I1 = <b 0x0102>

[Peer]
Endpoint = 198.51.100.1:51820
AllowedIPs = 0.0.0.0/0
PublicKey = AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=

[Peer]
Endpoint = 2001:db8::1:51820
PublicKey = AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=
AllowedIPs = ::/0
`
	config, err := parseConfig(raw)
	if err != nil {
		t.Fatalf("parseConfig: %v", err)
	}
	if len(config.peers) != 2 {
		t.Fatalf("peers = %d, want 2", len(config.peers))
	}
	if config.peers[0].endpoint != "198.51.100.1:51820" {
		t.Fatalf("first peer endpoint = %q", config.peers[0].endpoint)
	}
	if config.peers[1].endpoint != "2001:db8::1:51820" {
		t.Fatalf("second peer endpoint = %q", config.peers[1].endpoint)
	}
	if len(config.peers[1].allowedIPs) != 1 || config.peers[1].allowedIPs[0] != "::/0" {
		t.Fatalf("second peer allowed IPs = %#v", config.peers[1].allowedIPs)
	}
	if len(config.settings) != 1 || config.settings[0] != "i1=<b 0x0102>" {
		t.Fatalf("AmneziaWG settings = %#v", config.settings)
	}
}

func TestParseDNSServers(t *testing.T) {
	servers, err := parseDNSServers("1.1.1.1, 2606:4700:4700::1111")
	if err != nil {
		t.Fatalf("parseDNSServers: %v", err)
	}
	if len(servers) != 2 || servers[0].String() != "1.1.1.1" || servers[1].String() != "2606:4700:4700::1111" {
		t.Fatalf("servers = %#v", servers)
	}
	if _, err := parseDNSServers("not-an-ip"); err == nil {
		t.Fatal("invalid DNS was accepted")
	}
}
