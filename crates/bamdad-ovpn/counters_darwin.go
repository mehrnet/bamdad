//go:build darwin

package main

import "os/exec"

// readTunCounters returns (download, upload) bytes from macOS netstat
// interface counters. Linux's /sys/class/net path does not exist on Darwin.
func readTunCounters(name string) (uint64, uint64) {
	output, err := exec.Command("netstat", "-bI", name).Output()
	if err != nil {
		return 0, 0
	}
	return parseDarwinNetstat(name, string(output))
}
