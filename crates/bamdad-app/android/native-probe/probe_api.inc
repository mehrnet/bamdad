
// Bamdad userspace WireGuard/AmneziaWG probe bridge. Appended to
// api-android.go by scripts/patch-amneziawg-probe.sh so the //export
// directives live in a cgo file and reuse the existing JNI package.

//export awgProbeStart
func awgProbeStart(settings string, addresses string, dns string, mtu int32) int32 {
	return probeStart(settings, addresses, dns, mtu)
}

//export awgProbeStartPacket
func awgProbeStartPacket(fd int32, addresses string, dns string, mtu int32) int32 {
	return probeStartPacket(fd, addresses, dns, mtu)
}

//export awgProbeStop
func awgProbeStop(port int32) {
	probeStop(port)
}
