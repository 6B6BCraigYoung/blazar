package main

import (
	"bytes"
	"encoding/base64"
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func TestOptInReviewWireAndOriginalManifest(t *testing.T) {
	dir := t.TempDir()
	names := []string{"sub/file", "blank"}
	if err := os.Mkdir(filepath.Join(dir, "sub"), 0700); err != nil {
		t.Fatal(err)
	}
	write := func(name, value string) {
		t.Helper()
		if err := os.WriteFile(filepath.Join(dir, name), []byte(value), 0600); err != nil {
			t.Fatal(err)
		}
	}
	write(names[0], "old\r\n")
	write(names[1], "clear")
	write("ignored", "outside")
	u, g := uint32(os.Getuid()), uint32(os.Getgid())
	before, err := originalFiles(dir, names, u, g)
	if err != nil {
		t.Fatal(err)
	}
	write(names[0], "修改\n")
	write(names[1], "")
	write("new", "ignored")
	got := changedFiles(dir, names, before, u, g)
	if len(got.Files) != 2 || got.Files[0].Index != 0 || got.Files[1].Index != 1 || string(got.Files[0].After) != "修改\n" || len(got.Files[1].After) != 0 || got.Notice != "" {
		t.Fatal("expected complete changed entries in manifest order")
	}
	if len(got.Files[0].Before) != 64 {
		t.Fatal("missing original digest")
	}
	var buf bytes.Buffer
	if err := writeChanges(&buf, sampleNonce, got); err != nil {
		t.Fatal(err)
	}
	data, ok := strings.CutPrefix(strings.TrimSuffix(buf.String(), "\n"), "BLAZAR-SHELL-CHANGES "+sampleNonce+" ")
	body, err := base64.StdEncoding.DecodeString(data)
	if !ok || err != nil || !strings.Contains(string(body), `"after":""`) || bytes.Contains(body, []byte("old")) || bytes.Contains(body, []byte("outside")) {
		t.Fatal("unexpected review frame")
	}
	for _, args := range [][]string{{"/bin/sh", "-c", "true"}, {"/bin/true"}} {
		payload, _ := json.Marshal(task{args, sampleNonce, names})
		_, err := decodeTask(payload)
		if (err == nil) != (len(args) == 3) {
			t.Fatal("review accepted for invalid command")
		}
	}
	for _, bad := range [][]string{nil, {}, {"."}, {"../a"}, {"a/../b"}, {"abs", "/path"}, {"dup", "dup"}} {
		if validReviewFiles(bad) {
			t.Fatal("bad manifest accepted")
		}
	}
}

func TestReviewRejectsPartialOrUnrepresentableEdits(t *testing.T) {
	for _, scenario := range []string{"missing", "link", "hardlink", "parent-link", "mode", "binary", "too-big", "many", "total-before", "total-after"} {
		t.Run(scenario, func(t *testing.T) {
			dir := t.TempDir()
			if err := os.Mkdir(filepath.Join(dir, "nested"), 0700); err != nil {
				t.Fatal(err)
			}
			names := []string{"nested/a", "nested/b", "c", "d", "e", "f", "g", "h", "i"}
			write := func(p, v string) {
				t.Helper()
				if err := os.WriteFile(filepath.Join(dir, p), []byte(v), 0600); err != nil {
					t.Fatal(err)
				}
			}
			check := func(err error) {
				t.Helper()
				if err != nil {
					t.Fatal(err)
				}
			}
			for _, p := range names {
				old := "old"
				if scenario == "total-before" {
					old = strings.Repeat("a", reviewFileBytes)
				}
				write(p, old)
			}
			u, g := uint32(os.Getuid()), uint32(os.Getgid())
			before, err := originalFiles(dir, names, u, g)
			check(err)
			write(names[0], "changed")
			p := filepath.Join(dir, names[1])
			notice := "unsupported"
			switch scenario {
			case "missing":
				check(os.Remove(p))
			case "link":
				check(os.Remove(p))
				check(os.Symlink(filepath.Join(dir, "c"), p))
			case "hardlink":
				check(os.Link(p, filepath.Join(dir, "alias")))
			case "parent-link":
				check(os.Rename(filepath.Join(dir, "nested"), filepath.Join(dir, "other")))
				check(os.Symlink("other", filepath.Join(dir, "nested")))
			case "mode":
				check(os.Chmod(p, 0700))
			case "binary":
				write(names[1], "x\x00")
			case "too-big":
				notice = "limit"
				write(names[1], strings.Repeat("a", reviewFileBytes+1))
			case "many", "total-before", "total-after":
				notice = "limit"
				new := "changed"
				if scenario == "total-after" {
					new = strings.Repeat("b", reviewFileBytes)
				}
				for _, p := range names {
					write(p, new)
				}
			}
			got := changedFiles(dir, names, before, u, g)
			if len(got.Files) != 0 || got.Notice != notice {
				t.Fatalf("expected a complete rejection; got %q, %d files", got.Notice, len(got.Files))
			}
		})
	}
}

func TestSmallGrowthCanBeExportedFromFullManifest(t *testing.T) {
	dir := t.TempDir()
	names := []string{"small"}
	write := func(name string, data []byte) {
		t.Helper()
		if err := os.WriteFile(filepath.Join(dir, name), data, 0600); err != nil {
			t.Fatal(err)
		}
	}
	write("small", []byte{'x'})
	big := make([]byte, 2*1024*1024)
	for i := 0; i < 8; i++ {
		name := string(rune('a' + i))
		names = append(names, name)
		length := len(big)
		if i == 7 {
			length--
		}
		write(name, big[:length])
	}
	u, g := uint32(os.Getuid()), uint32(os.Getgid())
	before, err := originalFiles(dir, names, u, g)
	if err != nil {
		t.Fatal(err)
	}
	write("small", []byte("grew"))
	got := changedFiles(dir, names, before, u, g)
	if got.Notice != "" || len(got.Files) != 1 || string(got.Files[0].After) != "grew" {
		t.Fatal("unexpected omission of an in-bounds edit")
	}
}
