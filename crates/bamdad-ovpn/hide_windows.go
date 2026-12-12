//go:build windows

// SPDX-License-Identifier: GPL-3.0-only

package main

import "syscall"

// Hide the console window the OpenVPN 3 core would otherwise create. The app
// is a GUI-subsystem binary, so a console child gets its own window unless it
// is created with CREATE_NO_WINDOW.
func hideConsole(attr *syscall.SysProcAttr) {
	attr.HideWindow = true
	attr.CreationFlags |= 0x08000000 // CREATE_NO_WINDOW
}
