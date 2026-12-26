//go:build linux

package main

import (
	"os"
	"path/filepath"
	"strconv"
	"strings"
)

// readTunCounters returns (download, upload) bytes from the kernel TUN
// statistics. Linux exposes these under /sys/class/net/<iface>/statistics.
func readTunCounters(name string) (uint64, uint64) {
	base := filepath.Join("/sys/class/net", name, "statistics")
	return readCounterFile(filepath.Join(base, "rx_bytes")),
		readCounterFile(filepath.Join(base, "tx_bytes"))
}

func readCounterFile(path string) uint64 {
	data, err := os.ReadFile(path)
	if err != nil {
		return 0
	}
	value, err := strconv.ParseUint(strings.TrimSpace(string(data)), 10, 64)
	if err != nil {
		return 0
	}
	return value
}
