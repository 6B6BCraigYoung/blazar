"""Publish a verified macOS bundle while keeping the previous installation recoverable."""

import ctypes
import errno
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile


def swap(source, installed):
    # Darwin renamex_np(RENAME_SWAP) exchanges two directory entries atomically.
    rename = ctypes.CDLL(None, use_errno=True).renamex_np
    rename.argtypes = [ctypes.c_char_p, ctypes.c_char_p, ctypes.c_uint]
    if rename(os.fsencode(source), os.fsencode(installed), 0x00000002):
        error = ctypes.get_errno()
        raise OSError(error, os.strerror(error), str(installed))


def save_previous(staged, backup):
    try:
        staged.rename(backup)
    except OSError as error:
        if error.errno != errno.EXDEV:
            raise
        with tempfile.TemporaryDirectory(dir=backup.parent) as tmp:
            copy = Path(tmp) / staged.name
            subprocess.run(["ditto", str(staged), str(copy)], check=True)
            copy.rename(backup)


def publish(source, installed, backup):
    if source.resolve() == installed.resolve():
        raise ValueError("source and installed app must be different")
    if installed.is_symlink() or (installed.exists() and not installed.is_dir()):
        raise ValueError(f"unexpected installation target: {installed}")

    directory = Path(tempfile.mkdtemp(prefix=".blazar-install-", dir=installed.parent))
    staged = directory / installed.name
    preserve = False
    try:
        subprocess.run(["ditto", str(source), str(staged)], check=True)
        subprocess.run(["codesign", "--verify", "--deep", "--strict", str(staged)], check=True)
        if installed.exists():
            if backup.exists():
                raise FileExistsError(backup)
            preserve = True
            try:
                swap(staged, installed)
            except OSError:
                preserve = False
                raise
            # Keep the old bundle until its rollback copy is safely in place.
            try:
                save_previous(staged, backup)
            except Exception:
                swap(staged, installed)
                preserve = False
                raise
            preserve = False
            print(f"rollback copy: {backup}")
        else:
            staged.rename(installed)
    finally:
        if preserve:
            print(f"previous installation kept in {directory}", file=sys.stderr)
        else:
            shutil.rmtree(directory)


if __name__ == "__main__":
    publish(*(Path(arg) for arg in sys.argv[1:]))
