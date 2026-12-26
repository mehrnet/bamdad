//go:build !linux && !darwin

package main

// readTunCounters has no kernel counter source on this platform yet.
func readTunCounters(name string) (uint64, uint64) {
	return 0, 0
}
