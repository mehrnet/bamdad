//go:build !windows

// SPDX-License-Identifier: GPL-3.0-only

package main

import "syscall"

func hideConsole(attr *syscall.SysProcAttr) {}
