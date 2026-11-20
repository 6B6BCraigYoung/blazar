"""Offline fixture, appended to the source bootstrap function definitions."""
from pathlib import Path


def executable(path, data=b"\x7fELFtrusted-fixture"):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(data)
    path.chmod(0o700)


def refused(root):
    try:
        fd, _ = installed(root, "/home/fixture", os.geteuid(), "linux")
    except (OSError, ValueError):
        return
    os.close(fd)
    raise AssertionError("untrusted installation accepted")


tree = Path(sys.argv[1])
root_fd = os.open(tree, os.O_RDONLY | os.O_DIRECTORY)
home_dir = tree / "home/fixture"
project = tree / "project"
rogue = project / "blazar-mcp"
executable(rogue, b"\x7fELFuntrusted-fixture")
os.environ["PATH"] = str(project)
refused(root_fd)

hub = home_dir / ".blazar/bin/blazar-hub"
executable(hub)
fd, name = installed(root_fd, "/home/fixture", os.geteuid(), "linux")
assert name == "/home/fixture/.blazar/bin/blazar-hub"
os.replace(rogue, hub)
assert os.pread(fd, 24, 0) == b"\x7fELFtrusted-fixture"
os.close(fd)

system = tree / "usr/local/bin/blazar-mcp"
executable(system)
fd, name = installed(root_fd, "/home/fixture", os.geteuid(), "linux")
assert name == "/usr/local/bin/blazar-mcp"
os.close(fd)

first = hub.with_name("blazar-mcp")
first.symlink_to(system)
refused(root_fd)
first.unlink()
os.link(system, first)
refused(root_fd)
first.unlink()
executable(first)
first.chmod(0o777)
refused(root_fd)
first.chmod(0o700)
first.parent.chmod(0o770)
refused(root_fd)
first.parent.chmod(0o700)
executable(first, b"#!/bin/sh\n")
refused(root_fd)
first.parent.rename(first.parent.with_name("moved"))
first.parent.symlink_to(first.parent.with_name("moved"), target_is_directory=True)
refused(root_fd)
os.close(root_fd)

os.environ.update(SSH_AUTH_SOCK="/fake/private-agent", XDG_DATA_HOME="/fake/data",
                  ANTHROPIC_API_KEY="ignored-fixture", BLAZAR_HUB_TOKEN="ignored-fixture")
protected = protected_args("/home/fixture")
assert protected[-6:] == ["--protect-path", "/fake/private-agent",
                            "--protect-path", "/fake/data/containers",
                            "--protect-path", "/fake/data/blazar"]

assert "ignored-fixture" not in protected
assert set(bin_dirs("/home/fixture") + list(SOURCE_FORMULA_DIRS)) <= set(protected)

# Standard Homebrew links are permitted only into a listed package/version/bin.
first.parent.unlink()
first.parent.mkdir()
system.unlink()
brew_bin = tree / "opt/homebrew/bin"
brew_bin.mkdir(parents=True)
brew = brew_bin / "blazar-mcp"
actual = tree / "opt/homebrew/Cellar/blazar/1.2_3/bin/blazar-mcp"
executable(actual, bytes.fromhex("cffaedfe") + b"synthetic-mach-o")
brew.symlink_to("../Cellar/blazar/1.2_3/bin/blazar-mcp")
root_fd = os.open(tree, os.O_RDONLY | os.O_DIRECTORY)
fd, picked = installed(root_fd, "/home/fixture", os.geteuid(), "darwin")
assert picked == "/opt/homebrew/Cellar/blazar/1.2_3/bin/blazar-mcp"
assert os.pread(fd, 4, 0) == bytes.fromhex("cffaedfe")
os.close(fd)
refused(root_fd)
brew.unlink()
brew.symlink_to("../../some-project/bin/blazar-mcp")
refused(root_fd)
brew.unlink()
brew.symlink_to("../Cellar/blazar/1.2_3/bin/blazar-mcp")
actual.parent.chmod(0o770)
try:
    installed(root_fd, "/home/fixture", os.geteuid(), "darwin")
except ValueError:
    pass
else:
    raise AssertionError("writable Cellar accepted")
actual.parent.chmod(0o700)
brew.unlink()
first.symlink_to("/usr/local/bin/blazar-mcp")
system.symlink_to("/home/fixture/.blazar/bin/blazar-mcp")
refused(root_fd)
first.unlink()
system.unlink()

if sys.platform in ("linux", "darwin"):
    # Use only the system's no-op image in the synthetic install tree. Replace
    # its original path after validation and run the already verified file.
    import shutil
    import subprocess
    shutil.copyfile("/usr/bin/true", first)
    first.chmod(0o700)
    if sys.platform == "darwin":
        subprocess.run(["/bin/chmod", "+a", "everyone allow write", str(first)], check=True)
        try:
            installed(root_fd, "/home/fixture", os.geteuid(), "darwin")
        except ValueError:
            pass
        else:
            raise AssertionError("write ACL accepted")
        subprocess.run(["/bin/chmod", "-N", str(first)], check=True)
    fd, picked = installed(root_fd, "/home/fixture", os.geteuid(), sys.platform)
    os.rename(first, first.with_name("original"))
    executable(first, b"unusable-replacement")
    if sys.platform == "darwin":
        assert mac_exec(root_fd, "/home/fixture", os.geteuid(), fd, [picked], {"PATH": "/usr/bin:/bin"}) == 0
        assert not list((home_dir / ".blazar").glob("source-*"))
    else:
        pid = os.fork()
        if pid == 0:
            try:
                os.execve(fd, [picked], {"PATH": "/usr/bin:/bin"})
            finally:
                os._exit(1)
        assert os.waitpid(pid, 0)[1] == 0
    os.close(fd)
os.close(root_fd)
