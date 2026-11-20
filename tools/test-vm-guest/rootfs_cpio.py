#!/usr/bin/env python3
"""Convert a verified .tar.gz or .tar rootfs into uncompressed Linux newc without extraction."""
import argparse
import gzip
import io
import os
import pathlib
import shutil
import stat
import tarfile
import tempfile

MAX_ENTRIES = 100_000
MAX_CONTENTS = 512 << 20
MAX_TAR = 768 << 20
MAX_PATH = 4095


def archive_name(name):
    if name.startswith("/") or ".." in name.split("/") or "\0" in name:
        raise ValueError("unsafe tar path")
    name = "/".join(part for part in name.split("/") if part not in ("", "."))
    if len(name.encode()) > MAX_PATH:
        raise ValueError("tar path too long")
    if name.split("/")[0] in ("init", "blazar-input", "TRAILER!!!"):
        raise ValueError("entry collides with the trusted init, job data, or cpio trailer")
    return name


def collect(tar):
    entries = {}
    size = 0
    for index, item in enumerate(tar):
        if index >= MAX_ENTRIES:
            raise ValueError("too many tar members")
        name = archive_name(item.name)
        if not name and item.isdir():
            continue
        if not name or name in entries:
            raise ValueError("empty or duplicate tar member")
        if not (item.isdir() or item.isreg() or item.issym() or item.islnk()):
            raise ValueError("special file in rootfs archive")
        if item.issym():
            target = item.linkname.encode()
            if not target or len(target) > MAX_PATH or b"\0" in target:
                raise ValueError("invalid symbolic link")
        if item.isreg():
            size += item.size
            if item.size < 0 or size > MAX_CONTENTS:
                raise ValueError("rootfs contents too large")
        entries[name] = item

    # newc extraction must never walk through a symlink or depend on archive order.
    for name in list(entries):
        parent = name.rpartition("/")[0]
        while parent:
            if parent in entries:
                if not entries[parent].isdir():
                    raise ValueError("non-directory ancestor in rootfs archive")
            else:
                implicit = tarfile.TarInfo(parent)
                implicit.type, implicit.mode = tarfile.DIRTYPE, 0o755
                entries[parent] = implicit
                if len(entries) > MAX_ENTRIES:
                    raise ValueError("too many rootfs entries")
            parent = parent.rpartition("/")[0]
    if not entries:
        raise ValueError("empty rootfs")
    return entries


def padding(length):
    return b"\0" * (-length % 4)


def write_record(out, inode, name, mode, size, source=None):
    path = name.encode() + b"\0"
    fields = (inode, mode, 0, 0, 2 if stat.S_ISDIR(mode) else 1, 0, size,
              0, 0, 0, 0, len(path), 0)
    header = b"070701" + "".join(f"{value:08x}" for value in fields).encode() + path
    out.write(header)
    out.write(padding(len(header)))
    if source is not None:
        start = out.tell()
        shutil.copyfileobj(source, out, 128 * 1024)
        if out.tell() - start != size:
            raise ValueError("truncated rootfs member")
    out.write(padding(size))


def convert(tar, out):
    entries = collect(tar)
    contents = 0
    for inode, name in enumerate(sorted(entries), start=1):
        item = entries[name]
        if item.isdir():
            write_record(out, inode, name, stat.S_IFDIR | (item.mode & 0o1777), 0)
        elif item.issym():
            data = item.linkname.encode()
            write_record(out, inode, name, stat.S_IFLNK | 0o777, len(data), io.BytesIO(data))
        else:
            # Materialize archive hardlinks as independent regular files. The target
            # is looked up exclusively in the archive; it is never a host path.
            if item.islnk():
                target = entries.get(archive_name(item.linkname))
                if target is None or not target.isreg():
                    raise ValueError("hardlink does not refer to a regular archive file")
                item = target
            contents += item.size
            if contents > MAX_CONTENTS:
                raise ValueError("expanded rootfs contents too large")
            with tar.extractfile(item) as source:
                write_record(out, inode, name, stat.S_IFREG | (item.mode & 0o777), item.size, source)
    write_record(out, len(entries) + 1, "TRAILER!!!", 0, 0)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("source", type=pathlib.Path)
    parser.add_argument("output", type=pathlib.Path)
    args = parser.parse_args()
    if args.source.resolve() == args.output.resolve():
        parser.error("source and output must be different files")
    temp = None
    try:
        # Random access to gzip for each lexically sorted entry would repeatedly
        # decompress the same data. The anonymous staging file is a tar byte
        # stream; member names never become paths on this machine.
        with tempfile.TemporaryFile(dir=args.output.parent) as unpacked:
            with args.source.open("rb") as raw:
                compressed = raw.peek(2)[:2] == b"\x1f\x8b"
                with gzip.GzipFile(fileobj=raw) if compressed else raw as stream:
                    while block := stream.read(1 << 20):
                        if unpacked.tell() + len(block) > MAX_TAR:
                            raise ValueError("uncompressed tar too large")
                        unpacked.write(block)
            unpacked.seek(0)
            with tarfile.open(fileobj=unpacked, mode="r:") as tar, tempfile.NamedTemporaryFile(
                    dir=args.output.parent, prefix=".rootfs-", delete=False) as out:
                temp = out.name
                convert(tar, out)
        os.replace(temp, args.output)
        temp = None
    except (ValueError, OSError, EOFError, tarfile.TarError) as err:
        parser.exit(1, f"rootfs conversion failed: {err}\n")
    finally:
        if temp is not None:
            os.unlink(temp)


if __name__ == "__main__":
    main()
