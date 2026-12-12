// Build in a clean installation prefix containing bin/, share/ and optional lib/:
// copy *.go here, then CGO_ENABLED=0 GO111MODULE=off go build -trimpath -o <outside-stage> .
package main

import (
	"embed"
	"fmt"
	"io/fs"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"strings"
)

// Include the full installation tree (even Python __init__.py), not the Go sources.
//
//go:embed all:*/*
var payload embed.FS

func main() {
	if err := run(os.Args[1:]); err != nil {
		fmt.Fprintln(os.Stderr, "borg launcher:", err)
		os.Exit(1)
	}
}

func run(args []string) error {
	base, err := appData()
	if err != nil {
		return err
	}
	if !filepath.IsAbs(base) {
		return fmt.Errorf("expected absolute app data path, got %q", base)
	}
	prefix := filepath.Join(base, "Borg", "runtime")
	if err := install(prefix); err != nil {
		return err
	}
	cli := filepath.Join(prefix, "bin", "borg"+suffix)

	// The old updater checks an exact version line, then asks its replacement
	// for a daemon handoff. Neither step should trigger a second download.
	probe := len(args) == 1 && args[0] == "--version"
	handoff := (len(args) == 2 || (len(args) == 3 && args[2] == "--force")) &&
		args[0] == "update" && args[1] == "--handoff-only"
	if !probe && !handoff {
		return launch(cli, args)
	}
	v, err := version(cli)
	if err != nil {
		return err
	}
	if probe {
		fmt.Println(v)
	} else {
		fmt.Printf("%s installed. The bundled daemon starts on next launch; live handoff from the legacy Rust daemon is not supported.\n", v)
	}
	return nil
}

func version(cli string) (string, error) {
	out, err := exec.Command(cli, "--version").Output()
	if err != nil {
		return "", fmt.Errorf("%s --version: %w", cli, err)
	}
	match := regexp.MustCompile(`^(borg [0-9]+\.[0-9]+\.[0-9]+)( \(grail [^\r\n]+\))?\r?\n?$`).FindSubmatch(out)
	if match == nil {
		return "", fmt.Errorf("unexpected version from %s: %q", cli, out)
	}
	return string(match[1]), nil
}

func install(prefix string) error {
	// Once published, this prefix belongs to Grail's in-place updater. Never
	// restore bundled files, even if an update temporarily removes one.
	if _, err := os.Lstat(prefix); !os.IsNotExist(err) {
		return err
	}
	parent := filepath.Dir(prefix)
	if err := os.MkdirAll(parent, 0700); err != nil {
		return err
	}
	stage, err := os.MkdirTemp(parent, ".install-")
	if err != nil {
		return err
	}
	defer os.RemoveAll(stage)
	err = fs.WalkDir(payload, ".", func(name string, entry fs.DirEntry, err error) error {
		if err != nil {
			return err
		}
		path := filepath.Join(stage, filepath.FromSlash(name))
		if entry.IsDir() {
			return os.MkdirAll(path, 0700)
		}
		data, err := payload.ReadFile(name)
		if err != nil {
			return err
		}
		mode := fs.FileMode(0600)
		if strings.HasPrefix(name, "bin/") || strings.HasPrefix(name, "lib/") {
			mode = 0700
		}
		return os.WriteFile(path, data, mode)
	})
	if err != nil {
		return err
	}
	if _, err := os.Stat(filepath.Join(stage, "bin", "borgd"+suffix)); err != nil {
		return err
	}
	if _, err := version(filepath.Join(stage, "bin", "borg"+suffix)); err != nil {
		return err
	}
	if err := os.Rename(stage, prefix); err != nil {
		// A concurrent first launch may have published its complete tree first.
		if _, statErr := os.Stat(prefix); statErr != nil {
			return err
		}
	}
	return nil
}
