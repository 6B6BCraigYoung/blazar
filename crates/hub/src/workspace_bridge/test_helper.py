"""Start a workspace source helper from the installation roots supplied by Blazar."""
import os
import pwd
import re
import stat
import sys

NAMES = ("blazar-mcp", "blazar-hub")
MACH = {bytes.fromhex(h) for h in ("feedface", "cefaedfe", "feedfacf", "cffaedfe",
                                    "cafebabe", "bebafeca", "cafebabf", "bfbafeca")}


def bin_dirs(home):
    return [home + p[1:] if p.startswith("~/") else p for p in SOURCE_BIN_DIRS]


def trusted(info, uid):
    return info.st_uid in (0, uid) and not info.st_mode & 0o022


def acl_safe(fd):
    if sys.platform != "darwin":
        return True
    # Darwin ACL grants are independent of the POSIX group write bit. Accept
    # the usual deny-only ACLs and read permissions on a private installation.
    import ctypes as c
    import errno
    lib = c.CDLL("/usr/lib/libSystem.B.dylib", use_errno=True)
    lib.acl_get_fd_np.restype = c.c_void_p
    acl = lib.acl_get_fd_np(fd, 0x100)  # ACL_TYPE_EXTENDED
    if not acl:
        return c.get_errno() == errno.ENOENT
    acl = c.c_void_p(acl)
    lib.acl_to_text.restype = c.c_void_p
    try:
        ptr = lib.acl_to_text(acl, None)
        if not ptr:
            return False
        try:
            for row in c.string_at(ptr).splitlines():
                if row.startswith(b"!#acl"):
                    continue
                fields = row.rsplit(b":", 2)
                if len(fields) != 3:
                    return False
                tag, perms = fields[-2:]
                if tag == b"deny":
                    continue
                if tag != b"allow" or any(p not in {
                    b"read", b"list", b"execute", b"search", b"readattr", b"readextattr",
                    b"readsecurity", b"synchronize"
                } for p in perms.split(b",")):
                    return False
            return True
        finally:
            lib.acl_free(c.c_void_p(ptr))
    finally:
        lib.acl_free(acl)


def open_dir(root, path, uid):
    parent = os.dup(root)
    try:
        safe = trusted(os.fstat(parent), uid) and acl_safe(parent)
        for component in path[1:].split("/"):
            if component in ("", ".", ".."):
                raise ValueError("invalid installation component")
            child = os.open(component, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=parent)
            os.close(parent)
            parent = child
            safe = safe and trusted(os.fstat(parent), uid) and acl_safe(parent)
        return parent, safe
    except BaseException:
        os.close(parent)
        raise


def allowed_target(path, dirs):
    directory, name = os.path.split(path)
    if name not in NAMES:
        return False
    if directory in dirs:
        return True
    version_dir, bin_name = os.path.split(directory)
    formula, version = os.path.split(version_dir)
    return (bin_name == "bin" and formula in SOURCE_FORMULA_DIRS
            and re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9._+-]{0,127}", version) is not None)


def candidate(root, path, dirs, uid, system):
    seen = set()
    while len(seen) < 8 and path not in seen:
        seen.add(path)
        directory, name = os.path.split(path)
        try:
            parent, safe = open_dir(root, directory, uid)
            try:
                info = os.stat(name, dir_fd=parent, follow_symlinks=False)
                if not safe or info.st_uid not in (0, uid):
                    raise ValueError("unsafe installation")
                if stat.S_ISLNK(info.st_mode):
                    dest = os.readlink(name, dir_fd=parent)
                    path = os.path.normpath(os.path.join(directory, dest))
                    if not allowed_target(path, dirs):
                        raise ValueError("unregistered installation target")
                    continue
                if not stat.S_ISREG(info.st_mode):
                    raise ValueError("unsafe installation")
                fd = os.open(name, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=parent)
            finally:
                os.close(parent)
        except FileNotFoundError:
            if len(seen) == 1:
                return None
            raise ValueError("missing installation target")
        try:
            info = os.fstat(fd)
            magic = os.pread(fd, 4, 0)
            if (not stat.S_ISREG(info.st_mode) or info.st_nlink != 1 or not trusted(info, uid) or not acl_safe(fd)
                    or info.st_mode & 0o6000 or not info.st_mode & 0o111
                    or (magic not in MACH if system == "darwin" else magic != b"\x7fELF")):
                raise ValueError("unsafe installation file")
            return fd, path
        except BaseException:
            os.close(fd)
            raise
    raise ValueError("invalid installation link chain")


def installed(root, home, uid, system):
    if system not in ("linux", "darwin") or not home.startswith("/") or os.path.normpath(home) != home or home == "/":
        raise ValueError("invalid workspace host")
    dirs = bin_dirs(home)
    for name in NAMES:
        for directory in dirs:
            found = candidate(root, directory + "/" + name, dirs, uid, system)
            if found is not None:
                return found
    raise FileNotFoundError("source helper unavailable")


def protected_args(home):
    paths = bin_dirs(home) + list(SOURCE_FORMULA_DIRS)
    paths.append(home + "/.blazar")
    for key in ("CLAUDE_CONFIG_DIR", "CODEX_HOME", "GNUPGHOME", "BLAZAR_HUB_TOKEN_FILE",
                "BLAZAR_HUB_SESSION", "AWS_SHARED_CREDENTIALS_FILE", "SSH_AUTH_SOCK",
                "XDG_RUNTIME_DIR", "REGISTRY_AUTH_FILE", "CONTAINERS_STORAGE_CONF", "CONTAINERS_CONF"):
        if os.environ.get(key):
            paths.append(os.path.abspath(os.environ[key]))
    for key, suffix in (("XDG_CONFIG_HOME", "containers"), ("XDG_DATA_HOME", "containers"),
                        ("XDG_DATA_HOME", "blazar")):
        if os.environ.get(key):
            paths.append(os.path.join(os.path.abspath(os.environ[key]), suffix))
    return [item for path in paths for item in ("--protect-path", path)]


def mac_exec(root, home, uid, fd, args, env):
    # Darwin lacks fexecve. Stage only bytes read from the validated descriptor
    # in the user's reserved Blazar area and unlink the image as soon as exec succeeds.
    import ctypes as c
    import signal
    import subprocess
    import secrets

    home_fd, safe = open_dir(root, home, uid)
    try:
        if not safe:
            raise ValueError("unsafe home")
        try:
            os.mkdir(".blazar", mode=0o700, dir_fd=home_fd)
        except FileExistsError:
            pass
        storage = os.open(".blazar", os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=home_fd)
    finally:
        os.close(home_fd)

    def stopped(_sig, _frame):
        raise InterruptedError("source closed")

    def private_cwd():
        os.fchdir(storage)
        os.close(storage)

    child = None
    handled = [signal.SIGTERM, signal.SIGHUP, signal.SIGINT]
    handlers = {sig: signal.signal(sig, stopped) for sig in handled}
    try:
        info = os.fstat(storage)
        if info.st_uid != uid or not trusted(info, uid) or not acl_safe(storage):
            raise ValueError("unsafe private staging area")
        name = "source-" + secrets.token_hex(16)
        os.mkdir(name, mode=0o700, dir_fd=storage)
        try:
            stage = os.open(name, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=storage)
            try:
                image = os.open("helper", os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600, dir_fd=stage)
                before = os.fstat(fd)
                with os.fdopen(image, "wb") as dst:
                    # Keep platform quarantine and other extended attributes when
                    # staging the executable (Darwin COPYFILE_DATA | COPYFILE_XATTR).
                    lib = c.CDLL("/usr/lib/libSystem.B.dylib", use_errno=True)
                    if lib.fcopyfile(fd, dst.fileno(), None, 0x0c) != 0:
                        raise OSError(c.get_errno(), "could not stage helper")
                    after = os.fstat(fd)
                    if (after.st_nlink != 1 or before.st_ctime_ns != after.st_ctime_ns
                            or before.st_size != os.fstat(dst.fileno()).st_size):
                        raise ValueError("installation changed during staging")
                    os.fchmod(dst.fileno(), 0o500)
                # The sole inherited descriptor fixes the trusted working directory
                # during exec and is closed before the helper begins.
                child = subprocess.Popen(args, executable="./" + name + "/helper", env=env,
                                         pass_fds=(storage,), preexec_fn=private_cwd)
            finally:
                try:
                    os.unlink("helper", dir_fd=stage)
                except FileNotFoundError:
                    pass
                finally:
                    os.close(stage)
        finally:
            os.rmdir(name, dir_fd=storage)
        return child.wait()
    finally:
        if child is not None and child.poll() is None:
            child.kill()
            child.wait()
        for sig, handler in handlers.items():
            signal.signal(sig, handler)
        os.close(storage)


def main(args):
    uid = os.geteuid()
    registered = args[:2] == ["__mcp-workspace", "--registered-test"]
    if sys.platform not in ("darwin", "linux") or (registered and (sys.platform != "linux" or uid == 0)):
        print("unsupported-source", flush=True)
        return 1
    if sys.platform == "linux" and os.execve not in os.supports_fd:
        raise ValueError("descriptor execution unavailable")
    root = os.open("/", os.O_RDONLY | os.O_DIRECTORY)
    home = pwd.getpwuid(uid).pw_dir
    try:
        fd, path = installed(root, home, uid, sys.platform)
        try:
            cmd = [path, *args, *protected_args(home)]
            env = {"HOME": home, "PATH": "/usr/bin:/bin"}
            os.chdir("/")
            if sys.platform == "darwin":
                return mac_exec(root, home, uid, fd, cmd, env)
            os.execve(fd, cmd, env)
        finally:
            os.close(fd)
    finally:
        os.close(root)
