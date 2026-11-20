package main

import (
	"bytes"
	"context"
	"encoding/base64"
	"encoding/json"
	"fmt"
	"os"
	"strings"
	"testing"
	"time"
	"unicode/utf8"
)

const sampleNonce = "0123456789abcdef0123456789abcdef"

func TestTaskValidation(t *testing.T) {
	valid := task{[]string{"/bin/sh", "", "with a space", "中文"}, sampleNonce, nil}
	b, err := json.Marshal(valid)
	if err != nil {
		t.Fatal(err)
	}
	got, err := decodeTask(b)
	if err != nil || len(got.Args) != 4 || got.Args[1] != "" || got.Nonce != sampleNonce {
		t.Fatal("registered task changed on decode")
	}
	shell := task{[]string{"/bin/sh", "-c", "set -e\n\tprintf '%s' ok\n"}, sampleNonce, nil}
	body, _ := json.Marshal(shell)
	if got, err := decodeTask(body); err != nil || got.Args[2] != shell.Args[2] {
		t.Fatal("guest shell text changed on decode")
	}
	for _, bad := range []task{
		{nil, sampleNonce, nil}, {[]string{"sh"}, sampleNonce, nil}, {[]string{"/bin/../bin/sh"}, sampleNonce, nil},
		{[]string{"/bin/sh", "line\nfeed"}, sampleNonce, nil}, {[]string{"/bin/sh", strings.Repeat("a", 4097)}, sampleNonce, nil},
		{[]string{"/bin/sh", "-c", "echo\rdifferent"}, sampleNonce, nil}, {[]string{"/bin/sh", "-c", "ls\u202e"}, sampleNonce, nil},
		{[]string{"/bin/sh", "-c", "a\nb", "extra"}, sampleNonce, nil},
		{[]string{"/bin/sh"}, strings.ToUpper(sampleNonce), nil}, {[]string{"/bin/sh"}, "abc", nil},
	} {
		body, _ := json.Marshal(bad)
		if _, err := decodeTask(body); err == nil {
			t.Error("invalid task accepted")
		}
	}
	for _, invalid := range []string{string(b) + " null", strings.TrimSuffix(string(b), "}") + `,"cwd":"/"}`} {
		if _, err := decodeTask([]byte(invalid)); err == nil {
			t.Error("unexpected data accepted")
		}
	}
}

// The test binary serves as a synthetic project program in a private directory.
func TestFixtureProgram(t *testing.T) {
	if len(os.Args) < 5 || os.Args[2] != "--" {
		return
	}
	if os.Args[3] == "wait" {
		time.Sleep(5 * time.Second)
		os.Exit(0)
	}
	if os.Getenv("BLAZAR_GUEST_TEST_PARENT") != "" || os.Getenv("HOME") != os.Getenv("TMPDIR") {
		os.Exit(30)
	}
	switch os.Args[3] {
	case "argv":
		b, _ := json.Marshal(os.Args[4:])
		fmt.Fprint(os.Stdout, string(b))
		fmt.Fprint(os.Stderr, "stderr\n")
		os.Exit(19)
	case "flood":
		fmt.Fprint(os.Stdout, strings.Repeat("s", outputLimit+1))
		fmt.Fprint(os.Stderr, strings.Repeat("e", outputLimit+2))
		os.Exit(0)
	}
	os.Exit(40)
}

func fixture(t *testing.T, ctx context.Context, action string, args ...string) result {
	t.Helper()
	t.Setenv("BLAZAR_GUEST_TEST_PARENT", "synthetic")
	dir := t.TempDir()
	exe, err := os.Executable()
	if err != nil {
		t.Fatal(err)
	}
	argv := append([]string{exe, "-test.run=^TestFixtureProgram$", "--", action}, args...)
	env := []string{"PATH=/usr/bin:/bin", "HOME=" + dir, "TMPDIR=" + dir}
	return run(ctx, task{argv, sampleNonce, nil}, dir, env, nil)
}

func TestRunExactArgumentsAndStreams(t *testing.T) {
	got := fixture(t, context.Background(), "argv", "", "two words", "$literal")
	if got.Code != 19 || got.Stdout != `["","two words","$literal"]` || got.Stderr != "stderr\n" || got.Truncated {
		t.Fatal("unexpected project exit, arguments, or output")
	}
}

func TestOutputLimitsAndResultFrame(t *testing.T) {
	got := fixture(t, context.Background(), "flood", "ignored")
	if got.Code != 0 || !got.Truncated || got.Stdout != strings.Repeat("s", outputLimit) || got.Stderr != strings.Repeat("e", outputLimit) {
		t.Fatal("did not cap both streams")
	}
	var dst bytes.Buffer
	if err := writeResult(&dst, sampleNonce, got); err != nil {
		t.Fatal(err)
	}
	text := dst.String()
	prefix := "BLAZAR-TEST-RESULT " + sampleNonce + " "
	if !strings.HasPrefix(text, prefix) || strings.Count(text, "\n") != 1 || !strings.HasSuffix(text, "\n") {
		t.Fatal("invalid result framing")
	}
	data, err := base64.StdEncoding.DecodeString(text[len(prefix) : len(text)-1])
	var decoded result
	if err != nil || json.Unmarshal(data, &decoded) != nil || decoded != got {
		t.Fatal("invalid result payload")
	}
}

func TestBinaryOutputRemainsBoundedUTF8(t *testing.T) {
	var out boundedOutput
	out.Write(bytes.Repeat([]byte{0xff, 'a'}, outputLimit))
	got, trimmed := out.display()
	if !trimmed || !utf8.ValidString(got) || len(got) > outputLimit {
		t.Fatal("invalid or unbounded display text")
	}
}

func TestTimeoutAndMissingProgram(t *testing.T) {
	ctx, cancel := context.WithTimeout(context.Background(), 150*time.Millisecond)
	defer cancel()
	if got := fixture(t, ctx, "wait", "ignored"); got.Code != 124 || got.Stdout != "" {
		t.Fatal("deadline failed")
	}
	dir := t.TempDir()
	got := run(context.Background(), task{[]string{dir + "/missing"}, sampleNonce, nil}, dir, []string{}, nil)
	if got.Code != 127 || got.Stderr != "The registered test program could not start." || strings.Contains(got.Stderr, dir) {
		t.Fatal("unexpected startup failure")
	}
}
