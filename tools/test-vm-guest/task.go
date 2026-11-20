package main

import (
	"bytes"
	"context"
	"encoding/base64"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os/exec"
	"path"
	"strings"
	"syscall"
	"time"
	"unicode"
	"unicode/utf8"
)

const outputLimit = 24 * 1024

type task struct {
	Args        []string `json:"argv"`
	Nonce       string   `json:"nonce"`
	ReviewFiles []string `json:"review_files,omitempty"`
}

func decodeTask(data []byte) (task, error) {
	var t task
	decoder := json.NewDecoder(bytes.NewReader(data))
	decoder.DisallowUnknownFields()
	if !utf8.Valid(data) || decoder.Decode(&t) != nil || decoder.Decode(new(any)) != io.EOF {
		return task{}, errors.New("invalid test description")
	}
	if len(t.Nonce) != 32 || strings.Trim(t.Nonce, "0123456789abcdef") != "" {
		return task{}, errors.New("invalid test nonce")
	}
	if len(t.Args) == 0 || len(t.Args) > 64 || !path.IsAbs(t.Args[0]) || t.Args[0] == "/" || path.Clean(t.Args[0]) != t.Args[0] {
		return task{}, errors.New("invalid test program")
	}
	total := 0
	shellScript := len(t.Args) == 3 && t.Args[0] == "/bin/sh" && t.Args[1] == "-c"
	if t.ReviewFiles != nil && (!shellScript || !validReviewFiles(t.ReviewFiles)) {
		return task{}, errors.New("invalid review manifest")
	}
	for i, arg := range t.Args {
		total += len(arg)
		invalid := func(r rune) bool {
			if shellScript && i == 2 && (r == '\n' || r == '\t') {
				return false
			}
			return unicode.IsControl(r) || r == '\u00ad' || r == '\u061c' ||
				r >= '\u200b' && r <= '\u200f' || r >= '\u2028' && r <= '\u202e' ||
				r >= '\u2060' && r <= '\u206f' || r == '\ufeff'
		}
		if len(arg) > 4096 || total > 16384 || strings.IndexFunc(arg, invalid) != -1 {
			return task{}, errors.New("invalid test argument")
		}
	}
	return t, nil
}

type result struct {
	Code      int    `json:"exit_code"`
	Stdout    string `json:"stdout"`
	Stderr    string `json:"stderr"`
	Truncated bool   `json:"truncated"`
}

// os/exec drains each pipe to its own writer. Excess bytes are never retained.
type boundedOutput struct {
	data      []byte
	truncated bool
}

func (out *boundedOutput) Write(data []byte) (int, error) {
	n := min(outputLimit-len(out.data), len(data))
	out.data = append(out.data, data[:n]...)
	out.truncated = out.truncated || n < len(data)
	return len(data), nil
}

func (out *boundedOutput) display() (string, bool) {
	text := bytes.ToValidUTF8(out.data, []byte("\uFFFD"))
	if len(text) <= outputLimit {
		return string(text), out.truncated
	}
	end := outputLimit
	for !utf8.RuneStart(text[end]) {
		end--
	}
	return string(text[:end]), true
}

func run(ctx context.Context, t task, dir string, env []string, attr *syscall.SysProcAttr) result {
	cmd := exec.CommandContext(ctx, t.Args[0], t.Args[1:]...)
	cmd.Dir = dir
	cmd.Env = env
	cmd.SysProcAttr = attr
	// A background process may still hold a pipe after the test program exits.
	// PID 1 tears down the entire guest after reporting the main program's result.
	cmd.WaitDelay = time.Second
	var out, errOut boundedOutput
	cmd.Stdout, cmd.Stderr = &out, &errOut
	err := cmd.Run()
	if ctx.Err() != nil {
		return result{Code: 124, Stderr: "Test exceeded its time limit."}
	}
	if cmd.ProcessState == nil {
		return result{Code: 127, Stderr: "The registered test program could not start."}
	}
	code := cmd.ProcessState.ExitCode()
	if status, ok := cmd.ProcessState.Sys().(syscall.WaitStatus); ok && status.Signaled() {
		code = 128 + int(status.Signal())
	}
	if code < 0 || (err != nil && cmd.ProcessState.Success() && !errors.Is(err, exec.ErrWaitDelay)) {
		return result{Code: 125, Stderr: "The guest could not collect the test result."}
	}
	stdout, stdoutMore := out.display()
	stderr, stderrMore := errOut.display()
	return result{code, stdout, stderr, stdoutMore || stderrMore || errors.Is(err, exec.ErrWaitDelay)}
}

func writeResult(dst io.Writer, nonce string, r result) error {
	data, err := json.Marshal(r)
	if err != nil {
		return err
	}
	_, err = fmt.Fprintf(dst, "BLAZAR-TEST-RESULT %s %s\n", nonce, base64.StdEncoding.EncodeToString(data))
	return err
}
