//go:build unix

package main

import (
	"os"
	"syscall"
)

const suffix = ""

func appData() (string, error) { return os.UserConfigDir() } // ~/Library/Application Support on macOS

func launch(cli string, args []string) error {
	return syscall.Exec(cli, append([]string{cli}, args...), os.Environ())
}
