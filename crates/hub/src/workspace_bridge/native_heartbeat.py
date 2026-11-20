"""Relay notebook lease pulses from an SSH mux channel to its native supervisor."""
import os
import re
import select
import socket
import stat
import sys
import time


def relay(directory):
    if not re.fullmatch(r"/tmp/blazar-ws\.[A-Za-z0-9]{10}", directory):
        raise ValueError()
    dir_fd = os.open(directory, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    try:
        info = os.fstat(dir_fd)
        if info.st_uid != os.geteuid() or stat.S_IMODE(info.st_mode) != 0o700:
            raise ValueError()
        os.fchdir(dir_fd)
    finally:
        os.close(dir_fd)

    os.umask(0o077)
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as listener:
        listener.bind("heartbeat")
        endpoint = os.lstat("heartbeat")
        peer = None
        accepted = False
        try:
            listener.listen(1)
            os.write(1, b"ready\n")
            started = time.monotonic()
            last_pulse = None
            while True:
                # Closing the notebook writer revokes the lease even before
                # the supervisor connects. Never grant a pulse at startup.
                deadline = (last_pulse if last_pulse is not None else started) + 12
                if not accepted:
                    deadline = min(deadline, started + 20)
                inputs = [0]
                if not accepted:
                    inputs.append(listener)
                elif peer is not None:
                    inputs.append(peer)
                ready, _, _ = select.select(inputs, [], [], max(0, deadline - time.monotonic()))
                now = time.monotonic()
                if now >= deadline:
                    raise TimeoutError()
                if 0 in ready:
                    pulses = os.read(0, 256)
                    if not pulses:
                        return
                    if pulses.strip(b"."):
                        raise ValueError()
                    last_pulse = now
                if listener in ready:
                    peer, _ = listener.accept()
                    peer.settimeout(2)
                    accepted = True
                    listener.close()
                if peer is not None and peer in ready:
                    try:
                        data = peer.recv(1)
                    except ConnectionResetError:
                        data = b""
                    if data:
                        raise ValueError()
                    # A normally exiting supervisor may close this socket
                    # before its last response reaches the notebook.
                    peer.close()
                    peer = None
                if peer is not None and last_pulse is not None and (0 in ready or listener in ready):
                    try:
                        peer.sendall(b".")
                    except (BrokenPipeError, ConnectionResetError):
                        peer.close()
                        peer = None
        finally:
            if peer is not None:
                peer.close()
            try:
                if os.path.samestat(os.lstat("heartbeat"), endpoint):
                    os.unlink("heartbeat")
            except FileNotFoundError:
                pass


if __name__ == "__main__":
    try:
        if len(sys.argv) != 2:
            raise ValueError()
        relay(sys.argv[1])
    except (OSError, ValueError):
        sys.exit("Native heartbeat channel closed")
