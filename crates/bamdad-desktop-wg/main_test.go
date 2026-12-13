package main

import (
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
