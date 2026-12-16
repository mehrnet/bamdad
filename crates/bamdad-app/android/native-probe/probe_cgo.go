//go:build android

package main

/*
extern int bamdad_probe_protect_fd(int fd);
*/
import "C"

func probeProtectFD(fd int) bool {
	if fd < 0 {
		return false
	}
	return C.bamdad_probe_protect_fd(C.int(fd)) != 0
}
