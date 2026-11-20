package main

import (
	"bytes"
	"crypto/sha256"
	"encoding/base64"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"io/fs"
	"os"
	"path/filepath"
	"strings"
	"syscall"
	"unicode/utf8"
)

const (
	maxReviewFiles   = 8
	reviewFileBytes  = 16 * 1024
	reviewTotalBytes = 64 * 1024
	maxSnapshotBytes = 16 * 1024 * 1024
)

type fileChange struct {
	Index  int    `json:"index"`
	Before string `json:"before_sha256"`
	After  []byte `json:"after"`
}

type changes struct {
	Files  []fileChange `json:"files"`
	Notice string       `json:"notice,omitempty"`
}

func reviewFailure(code string) changes { return changes{Files: []fileChange{}, Notice: code} }

func validReviewFiles(names []string) bool {
	if len(names) == 0 || len(names) > 256 {
		return false
	}
	seen := make(map[string]bool, len(names))
	for _, name := range names {
		if !fs.ValidPath(name) || name == "." || strings.ContainsAny(name, "\x00\\") || seen[name] {
			return false
		}
		seen[name] = true
	}
	return true
}

type reviewedFile struct {
	hash [sha256.Size]byte
	size int
	mode os.FileMode
	text bool
}

var (
	errUnsupported = errors.New("unsupported review entry")
	errLimit       = errors.New("review limit exceeded")
)

// Called only before a project starts or after PID 1 has reaped every remaining
// child. The tree cannot be renamed while component and descriptor checks run.
func reviewFile(root, name string, uid, gid uint32, budget *int) (reviewedFile, []byte, error) {
	var file reviewedFile
	dir := root
	parts := strings.Split(name, "/")
	for _, p := range parts[:len(parts)-1] {
		dir = filepath.Join(dir, p)
		st, err := os.Lstat(dir)
		if err != nil || !st.IsDir() {
			return file, nil, errUnsupported
		}
	}
	leaf := filepath.Join(dir, parts[len(parts)-1])
	entry, err := os.Lstat(leaf)
	if err != nil || !entry.Mode().IsRegular() {
		return file, nil, errUnsupported
	}
	f, err := os.OpenFile(leaf, os.O_RDONLY|syscall.O_NOFOLLOW|syscall.O_NONBLOCK, 0)
	if err != nil {
		return file, nil, errUnsupported
	}
	defer f.Close()
	st, err := f.Stat()
	if err != nil || !st.Mode().IsRegular() {
		return file, nil, errUnsupported
	}
	stat := st.Sys().(*syscall.Stat_t)
	if stat.Uid != uid || stat.Gid != gid || stat.Nlink != 1 || st.Mode()&(os.ModeSetuid|os.ModeSetgid|os.ModeSticky) != 0 {
		return file, nil, errUnsupported
	}
	if st.Size() > 2*1024*1024 || st.Size() > int64(*budget) {
		return file, nil, errLimit
	}
	*budget -= int(st.Size())
	data, err := io.ReadAll(io.LimitReader(f, st.Size()+1))
	if err != nil || int64(len(data)) != st.Size() {
		return file, nil, errUnsupported
	}
	file.hash = sha256.Sum256(data)
	file.size = len(data)
	file.mode = st.Mode().Perm()
	if len(data) > reviewFileBytes {
		return file, nil, nil
	}
	file.text = utf8.Valid(data) && !bytes.ContainsRune(data, '\x00')
	return file, data, nil
}

func originalFiles(root string, names []string, uid, gid uint32) ([]reviewedFile, error) {
	if !validReviewFiles(names) {
		return nil, errUnsupported
	}
	out := make([]reviewedFile, len(names))
	budget := maxSnapshotBytes
	for i, name := range names {
		file, _, err := reviewFile(root, name, uid, gid, &budget)
		if err != nil {
			return nil, err
		}
		out[i] = file
	}
	return out, nil
}

func changedFiles(root string, names []string, originals []reviewedFile, uid, gid uint32) changes {
	if len(originals) != len(names) || !validReviewFiles(names) {
		return reviewFailure("unavailable")
	}
	out := changes{Files: []fileChange{}}
	// Unchanged files may already fill the input limit. Allow the full
	// authorized growth of the changed files before rejecting post-run IO.
	before, after, budget := 0, 0, maxSnapshotBytes+reviewTotalBytes
	for i, name := range names {
		current, data, err := reviewFile(root, name, uid, gid, &budget)
		if errors.Is(err, errLimit) {
			return reviewFailure("limit")
		}
		if err != nil || current.mode != originals[i].mode {
			return reviewFailure("unsupported")
		}
		if current.hash == originals[i].hash {
			continue
		}
		before += originals[i].size
		after += current.size
		if len(out.Files) >= maxReviewFiles || originals[i].size > reviewFileBytes || current.size > reviewFileBytes || before > reviewTotalBytes || after > reviewTotalBytes {
			return reviewFailure("limit")
		}
		if !originals[i].text || !current.text {
			return reviewFailure("unsupported")
		}
		out.Files = append(out.Files, fileChange{i, hex.EncodeToString(originals[i].hash[:]), data})
	}
	return out
}

func writeChanges(dst io.Writer, nonce string, c changes) error {
	data, err := json.Marshal(c)
	if err != nil {
		return err
	}
	_, err = fmt.Fprintf(dst, "BLAZAR-SHELL-CHANGES %s %s\n", nonce, base64.StdEncoding.EncodeToString(data))
	return err
}
