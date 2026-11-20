package main

import (
	"context"
	"errors"
	"io"
	"io/fs"
	"net"
	"os"
	"path/filepath"
	"runtime"
	"syscall"
	"time"
	"unsafe"
)

const (
	inputDir = "/blazar-input"
	workDir  = inputDir + "/work"
	homeDir  = inputDir + "/home"
	tempDir  = inputDir + "/tmp"
	testUID  = 65534
)

func mountFilesystems() error {
	for _, dir := range []string{"/dev", "/proc"} {
		if err := os.MkdirAll(dir, 0755); err != nil {
			return err
		}
	}
	if err := syscall.Mount("devtmpfs", "/dev", "devtmpfs", syscall.MS_NOSUID|syscall.MS_NOEXEC, "mode=0755"); err != nil {
		return err
	}
	return syscall.Mount("proc", "/proc", "proc", syscall.MS_NODEV|syscall.MS_NOSUID|syscall.MS_NOEXEC, "hidepid=2")
}

func console() (*os.File, error) {
	const name = "/dev/hvc0"
	deadline := time.Now().Add(5 * time.Second)
	for {
		_, err := os.Stat(name)
		if err == nil {
			break
		}
		if !os.IsNotExist(err) || time.Now().After(deadline) {
			return nil, errors.New("guest console unavailable")
		}
		time.Sleep(25 * time.Millisecond)
	}
	for _, node := range []string{"/dev/console", name} {
		if err := os.Chown(node, 0, 0); err != nil {
			return nil, err
		}
		if err := os.Chmod(node, 0600); err != nil {
			return nil, err
		}
	}
	f, err := os.OpenFile(name, os.O_RDWR|syscall.O_NOCTTY|syscall.O_NOFOLLOW, 0)
	if err != nil {
		return nil, err
	}
	var tty syscall.Termios
	if _, _, errno := syscall.Syscall(syscall.SYS_IOCTL, f.Fd(), syscall.TCGETS, uintptr(unsafe.Pointer(&tty))); errno != 0 {
		f.Close()
		return nil, errno
	}
	tty.Iflag, tty.Oflag, tty.Lflag = 0, 0, 0
	tty.Cc[syscall.VMIN], tty.Cc[syscall.VTIME] = 1, 0
	if _, _, errno := syscall.Syscall(syscall.SYS_IOCTL, f.Fd(), syscall.TCSETS, uintptr(unsafe.Pointer(&tty))); errno != 0 {
		f.Close()
		return nil, errno
	}
	return f, nil
}

func readTask() (task, error) {
	st, err := os.Lstat(inputDir)
	if err != nil || !st.IsDir() || st.Sys().(*syscall.Stat_t).Uid != 0 || st.Mode().Perm()&0022 != 0 {
		return task{}, errors.New("invalid guest input directory")
	}
	const name = inputDir + "/task.json"
	file, err := os.OpenFile(name, os.O_RDONLY|syscall.O_NOFOLLOW|syscall.O_NONBLOCK, 0)
	if err != nil {
		return task{}, err
	}
	defer file.Close()
	st, err = file.Stat()
	if err != nil || !st.Mode().IsRegular() || st.Mode().Perm() != 0600 {
		return task{}, errors.New("invalid guest task")
	}
	mode := st.Sys().(*syscall.Stat_t)
	if mode.Uid != 0 || mode.Gid != 0 || mode.Nlink != 1 || st.Size() > 65_536 {
		return task{}, errors.New("invalid guest task ownership or size")
	}
	data, err := io.ReadAll(io.LimitReader(file, 65_537))
	if err != nil || len(data) > 65_536 {
		return task{}, errors.New("cannot read guest task")
	}
	t, err := decodeTask(data)
	if err != nil {
		return task{}, err
	}
	// Even an unrelated process launched later in this boot never needs the nonce.
	return t, os.Remove(name)
}

func prepareWork() error {
	links, err := net.Interfaces()
	if err != nil {
		return err
	}
	for _, link := range links {
		if link.Name != "lo" {
			return errors.New("guest has a network adapter")
		}
	}
	st, err := os.Lstat(workDir)
	if err != nil || !st.IsDir() {
		return errors.New("missing work directory")
	}
	if err := filepath.WalkDir(workDir, func(_ string, d fs.DirEntry, walkErr error) error {
		if walkErr != nil {
			return walkErr
		}
		st, err := d.Info()
		if err != nil {
			return err
		}
		stat := st.Sys().(*syscall.Stat_t)
		if stat.Uid != testUID || stat.Gid != testUID || st.Mode()&(os.ModeSetuid|os.ModeSetgid|os.ModeSticky) != 0 {
			return errors.New("invalid snapshot ownership")
		}
		switch {
		case st.IsDir() && st.Mode().Perm() == 0700:
		case st.Mode().IsRegular() && stat.Nlink == 1 && (st.Mode().Perm() == 0600 || st.Mode().Perm() == 0700):
		default:
			return errors.New("invalid snapshot entry")
		}
		return nil
	}); err != nil {
		return err
	}
	for _, dir := range []string{homeDir, tempDir} {
		if err := os.Mkdir(dir, 0700); err != nil {
			return err
		}
		if err := os.Chown(dir, testUID, testUID); err != nil {
			return err
		}
	}
	return nil
}

func runUnprivileged(t task, originals *[]reviewedFile) result {
	failed := result{Code: 125, Stderr: "The isolated guest could not prepare the registered test."}
	if err := prepareWork(); err != nil {
		return failed
	}
	if t.ReviewFiles != nil {
		var err error
		*originals, err = originalFiles(workDir, t.ReviewFiles, testUID, testUID)
		if err != nil {
			return failed
		}
	}
	// no_new_privs is per thread and inherited by fork/exec. The Go process
	// stays on this OS thread through cmd.Start.
	runtime.LockOSThread()
	defer runtime.UnlockOSThread()
	const prSetNoNewPrivs = 38
	if _, _, err := syscall.Syscall6(syscall.SYS_PRCTL, prSetNoNewPrivs, 1, 0, 0, 0, 0); err != 0 {
		return failed
	}
	// RLIMIT_NPROC applies to the sole unprivileged uid across the whole guest.
	const rlimitNProc = 6
	for _, limit := range []struct {
		resource int
		value    uint64
	}{
		{rlimitNProc, 128}, {syscall.RLIMIT_NOFILE, 1024}, {syscall.RLIMIT_CORE, 0},
	} {
		if syscall.Setrlimit(limit.resource, &syscall.Rlimit{Cur: limit.value, Max: limit.value}) != nil {
			return failed
		}
	}
	syscall.Umask(0077)
	ctx, cancel := context.WithTimeout(context.Background(), 90*time.Second)
	defer cancel()
	attr := &syscall.SysProcAttr{
		Setsid:     true,
		Credential: &syscall.Credential{Uid: testUID, Gid: testUID, Groups: []uint32{}},
	}
	return run(ctx, t, workDir, []string{"HOME=" + homeDir, "TMPDIR=" + tempDir, "PATH=/usr/bin:/bin", "LANG=C", "LC_ALL=C"}, attr)
}

// A project may leave processes in other sessions. A successful ECHILD from
// PID 1 means no user process can still modify the tree during inspection.
func reapGuest() bool {
	deadline := time.Now().Add(2 * time.Second)
	for time.Now().Before(deadline) {
		if err := syscall.Kill(-1, syscall.SIGKILL); err != nil && err != syscall.ESRCH {
			return false
		}
		var st syscall.WaitStatus
		id, err := syscall.Wait4(-1, &st, syscall.WNOHANG, nil)
		if err == syscall.ECHILD {
			return true
		}
		if err != nil && err != syscall.EINTR {
			return false
		}
		if id == 0 {
			time.Sleep(10 * time.Millisecond)
		}
	}
	return false
}

func boot() {
	if mountFilesystems() != nil {
		return
	}
	port, err := console()
	if err != nil {
		return
	}
	defer port.Close()
	t, err := readTask()
	if err != nil {
		return
	}
	var originals []reviewedFile
	r := runUnprivileged(t, &originals)
	// This program runs as PID 1 of a disposable VM. Stop everything left
	// in the guest, including children no longer in the initial process group.
	if t.ReviewFiles != nil {
		changes := reviewFailure("unavailable")
		if reapGuest() && originals != nil {
			changes = changedFiles(workDir, t.ReviewFiles, originals, testUID, testUID)
		}
		if writeChanges(port, t.Nonce, changes) != nil {
			return
		}
	} else {
		_ = syscall.Kill(-1, syscall.SIGKILL)
	}
	if writeResult(port, t.Nonce, r) == nil {
		const tcdrain = 0x5409 // Linux TCSBRK with nonzero argument
		_, _, _ = syscall.Syscall(syscall.SYS_IOCTL, port.Fd(), tcdrain, 1)
	}
}

func main() {
	if os.Getpid() != 1 || os.Geteuid() != 0 {
		os.Exit(125)
	}
	boot()
	_ = syscall.Reboot(syscall.LINUX_REBOOT_CMD_POWER_OFF)
	// PID 1 cannot safely exit. The host enforces an independent VM deadline.
	for {
		time.Sleep(time.Hour)
	}
}
