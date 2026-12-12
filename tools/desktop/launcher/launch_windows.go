package main

import (
	"os"
	"os/exec"
	"os/signal"
)

const suffix = ".exe"

func appData() (string, error) { return os.UserCacheDir() } // %LOCALAPPDATA%, not roaming

func launch(cli string, args []string) error {
	// Ctrl+C reaches both processes. Let the console client decide when to exit.
	signal.Notify(make(chan os.Signal, 1), os.Interrupt)
	cmd := exec.Command(cli, args...)
	cmd.Stdin, cmd.Stdout, cmd.Stderr = os.Stdin, os.Stdout, os.Stderr
	err := cmd.Run()
	if exit, ok := err.(*exec.ExitError); ok {
		os.Exit(exit.ExitCode())
	}
	return err
}
