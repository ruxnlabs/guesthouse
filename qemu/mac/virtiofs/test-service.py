# SPDX-License-Identifier: GPL-2.0-or-later
"""Offline service check: python3 -IB test-service.py /path/to/guesthouse-fsd"""

import os
from pathlib import Path
from random import Random
import signal
from struct import Struct, pack, unpack, unpack_from
import subprocess
import sys
import tempfile


# Linux FUSE 7.31+ (standard-headers/linux/fuse.h), including Linux open flags.
OP = dict(LOOKUP=1, GETATTR=3, SETATTR=4, SYMLINK=6, MKDIR=9, UNLINK=10,
          RMDIR=11, RENAME=12, LINK=13, OPEN=14, READ=15, WRITE=16, RELEASE=18,
          FSYNC=20, FLUSH=25, INIT=26, OPENDIR=27, READDIR=28, RELEASEDIR=29,
          FSYNCDIR=30, CREATE=35, DESTROY=38, RENAME2=45)
REQUEST = Struct("=IIQQIIII")
REPLY = Struct("=IiQ")
DIRENT = Struct("=QQII")
ENTRY_SIZE = 128
ROOT = 1
RDONLY, WRONLY, RDWR, TRUNC = 0, 1, 2, 0o1000
DIRECT_IO = 1
MAX_WRITE = 256 * 1024
EROFS = -30
CREATE = pack("=IIII", RDWR | 0o100 | 0o200, 0o100600, 0, 0)  # O_CREAT | O_EXCL
MKDIR = pack("=II", 0o40700, 0)


def io(fh, offset, size, flags=RDONLY):
    # fuse_read_in and fuse_write_in have the same layout.
    return pack("=QQIIQII", fh, offset, size, 0, 0, flags, 0)


def truncate(fh, size):
    return pack("=I4xQQ64x", (1 << 3) | (1 << 6), fh, size)  # FATTR_SIZE | FATTR_FH


def node(entry):
    assert len(entry) == ENTRY_SIZE
    ident, = unpack_from("=Q", entry)
    assert ident > ROOT
    return ident


class Fuse:
    def __init__(self, process, writable):
        self.process = process
        self.writable = writable
        self.unique = 0
        flags = (1 << 3) | (1 << 5) | (1 << 22)  # ATOMIC_O_TRUNC, BIG_WRITES, MAX_PAGES
        init = self("INIT", 0, pack("=IIII", 7, 35, MAX_WRITE, flags))
        major, minor, max_write = unpack("=II12xI40x", init)
        assert major == 7 and 31 <= minor <= 35, (major, minor)
        if writable:
            assert max_write == MAX_WRITE, max_write

    def __call__(self, op, ino, data=b"", *, error=0):
        """One outstanding frame. error=None accepts any Linux error."""
        self.unique += 1
        label = f"{op} node={ino} unique={self.unique}"
        header = REQUEST.pack(REQUEST.size + len(data), OP[op], self.unique, ino,
                              0, 0, os.getpid(), 0)
        self.process.stdin.write(header + data)
        self.process.stdin.flush()
        header = self.process.stdout.read(REPLY.size)
        assert len(header) == REPLY.size, f"{label}: short reply header"
        size, status, token = REPLY.unpack(header)
        assert token == self.unique and REPLY.size <= size <= REPLY.size + 2**20, label
        if not (status < 0 if error is None else status == error):
            expected = "an error" if error is None else error
            raise AssertionError(f"{label}: got {status}, expected {expected}")
        body = self.process.stdout.read(size - REPLY.size)
        assert len(body) == size - REPLY.size and (not status or not body), label
        return body

    def file_handle(self, reply):
        fh, flags = unpack("=QI4x", reply)
        if self.writable:
            assert flags & DIRECT_IO, flags
        return fh

    def open(self, ino, flags):
        return self.file_handle(self("OPEN", ino, pack("=II", flags, 0)))

    def release(self, ino, fh, flags):
        self("RELEASE", ino, pack("=QI12x", fh, flags))

    def write(self, ino, fh, offset, data, flags=RDWR):
        result = self("WRITE", ino, io(fh, offset, len(data), flags) + data)
        assert unpack("=I4x", result) == (len(data),), "short write"

    def listing(self, ino, sync=False):
        fh, = unpack("=Q8x", self("OPENDIR", ino, bytes(8)))
        data = self("READDIR", ino, io(fh, 0, 4096))
        names = set()
        pos = 0
        while pos < len(data):
            _, _, length, _ = DIRENT.unpack_from(data, pos)
            pos += DIRENT.size
            name = data[pos:pos + length]
            assert length and name not in names, name
            names.add(name)
            pos += (length + 7) & ~7
        assert pos == len(data)
        if sync:
            self("FSYNCDIR", ino, pack("=Q8x", fh))
        self("RELEASEDIR", ino, pack("=Q16x", fh))
        return names - {b".", b".."}


def read_only(fs, ino, fh):
    for flags in (WRONLY, RDWR, WRONLY | TRUNC):
        fs("OPEN", ino, pack("=II", flags, 0), error=EROFS)
    fs("WRITE", ino, io(fh, 0, 1) + b"x", error=EROFS)
    fs("SETATTR", ino, truncate(fh, 0), error=EROFS)
    fs("CREATE", ROOT, CREATE + b"new\0", error=EROFS)
    fs("MKDIR", ROOT, MKDIR + b"new\0", error=EROFS)
    fs("RMDIR", ROOT, b"empty\0", error=EROFS)
    fs("RENAME", ROOT, pack("=Q", ROOT) + b"file\0new\0", error=EROFS)
    fs("RENAME2", ROOT, pack("=Q8x", ROOT) + b"file\0new\0", error=EROFS)
    fs("UNLINK", ROOT, b"file\0", error=EROFS)


def read_write(fs, root, old, reader):
    directory = node(fs("MKDIR", ROOT, MKDIR + b"work\0"))
    assert node(fs("LOOKUP", ROOT, b"work\0")) == directory
    created = fs("CREATE", directory, CREATE + b"draft\0")
    ino = node(created[:ENTRY_SIZE])
    fh = fs.file_handle(created[ENTRY_SIZE:])
    assert node(fs("LOOKUP", directory, b"draft\0")) == ino != old
    assert fs.listing(directory) == {b"draft"}
    draft = root / "work" / "draft"

    payload = Random(0).randbytes(MAX_WRITE)
    fs.write(ino, fh, 0, payload)
    writer = fs.open(ino, WRONLY)
    other = fs.open(ino, RDONLY)
    assert len({reader, writer, other, fh}) == 4
    fs("READ", ino, io(writer, 0, 1), error=None)
    fs("WRITE", ino, io(other, 0, 1, RDWR) + b"x", error=None)
    fs("SETATTR", ino, truncate(other, 0), error=None)
    fs("READ", old, io(other, 0, 1), error=None)
    fs("WRITE", old, io(fh, 0, 1) + b"x", error=None)
    fs("WRITE", ino, io(fh, 0, 2) + b"x", error=None)
    fs("WRITE", ino, io(fh, 2**63 - 1, 1) + b"x", error=None)
    fs("SETATTR", ino, truncate(fh, 2**63), error=None)

    fs.write(ino, writer, 4093, b"changed", WRONLY)
    expected = payload[:4093] + b"changed" + payload[4100:]
    assert fs("READ", ino, io(other, 4091, 12)) == expected[4091:4103]
    assert fs("READ", ino, io(other, 0, MAX_WRITE)) == draft.read_bytes() == expected
    fs.release(ino, writer, WRONLY)
    fs("WRITE", ino, io(writer, 0, 1, WRONLY) + b"x", error=None)
    fs.release(ino, other, RDONLY)

    expected = expected[:8193]
    result = fs("SETATTR", ino, truncate(fh, len(expected)))
    assert unpack_from("=Q", result, 24) == (len(expected),)  # fuse_attr_out.attr.size
    fs("FLUSH", ino, pack("=Q16x", fh))
    fs("FSYNC", ino, pack("=Q8x", fh))
    assert fs("READ", ino, io(fh, 0, MAX_WRITE, RDWR)) == draft.read_bytes() == expected

    # Publish over an existing file while both versions are still open.
    fs("RENAME2", directory, pack("=QI4x", ROOT, 1) + b"draft\0file\0", error=-17)
    assert (root / "file").read_bytes() == b"original"
    identity = draft.stat().st_ino
    fs("RENAME", directory, pack("=Q", ROOT) + b"draft\0file\0")
    assert not draft.exists() and (root / "file").stat().st_ino == identity
    fs("LOOKUP", directory, b"draft\0", error=None)
    assert node(fs("LOOKUP", ROOT, b"file\0")) == ino
    assert unpack_from("=Q", fs("GETATTR", ino, bytes(16)), 24) == (len(expected),)
    assert fs.listing(directory, sync=True) == set()
    assert fs.listing(ROOT, sync=True) == {b"file", b"work", b"empty"}
    assert fs("READ", old, io(reader, 0, 32)) == b"original"
    assert fs("READ", ino, io(fh, 0, MAX_WRITE, RDWR)) == expected
    assert (root / "file").read_bytes() == expected
    published = root.parent.name.encode() + b".bin"
    fs("RENAME2", ROOT, pack("=Q8x", ROOT) + b"file\0" + published + b"\0")
    assert node(fs("LOOKUP", ROOT, published + b"\0")) == ino
    assert fs.listing(ROOT) == {published, b"work", b"empty"}
    fresh = fs.open(ino, RDONLY)
    assert fresh not in (reader, fh)
    assert fs("READ", ino, io(fresh, 0, MAX_WRITE)) == expected
    fs.release(ino, fresh, RDONLY)
    fs("UNLINK", ROOT, published + b"\0")
    fs("WRITE", ino, io(fh, 0, 1) + b"x", error=None)
    assert fs("READ", ino, io(fh, 0, MAX_WRITE, RDWR)) == expected
    fs.release(ino, fh, RDWR)
    fs("RMDIR", ROOT, b"work\0")
    assert fs.listing(ROOT) == {b"empty"}


def moved_entries(fs, root):
    # A host move or new hard link must revoke writes even for an open file.
    folder = root / "moving"
    folder.mkdir()
    item = folder / "data"
    item.write_bytes(b"keep")
    directory = node(fs("LOOKUP", ROOT, b"moving\0"))
    ino = node(fs("LOOKUP", directory, b"data\0"))
    fh = fs.open(ino, RDWR)
    outside = root.parent / "moved"
    os.link(item, outside)
    fs("WRITE", ino, io(fh, 0, 1, RDWR) + b"x", error=None)
    fs("SETATTR", ino, truncate(fh, 0), error=None)
    assert outside.read_bytes() == b"keep"
    outside.unlink()
    for target in (root / ".hidden-dir", outside):
        folder.rename(target)
        fs("CREATE", directory, CREATE + b"bad\0", error=None)
        fs("UNLINK", directory, b"data\0", error=None)
        fs("WRITE", ino, io(fh, 0, 1, RDWR) + b"x", error=None)
        fs("SETATTR", ino, truncate(fh, 0), error=None)
        fs("OPEN", ino, pack("=II", WRONLY | TRUNC, 0), error=None)
        assert (target / "data").read_bytes() == b"keep"
        target.rename(folder)
    fs.release(ino, fh, RDWR)
    fh = fs.open(ino, WRONLY | TRUNC)
    assert item.read_bytes() == b""
    fs.write(ino, fh, 0, b"new", WRONLY)
    fs.release(ino, fh, WRONLY)
    assert item.read_bytes() == b"new"
    fs("SETATTR", ino, pack("=I12xQ64x", 1 << 3, 2))  # FATTR_SIZE without a handle
    assert item.read_bytes() == b"ne"
    item.unlink()
    folder.rmdir()


def exercise(fs, root):
    assert fs.listing(ROOT) == {b"empty"}
    # A host file appearing after INIT must be visible to a new directory stream.
    (root / "file").write_bytes(b"original")
    assert fs.listing(ROOT) == {b"file", b"empty"}
    ino = node(fs("LOOKUP", ROOT, b"file\0"))
    reader = fs.open(ino, RDONLY)
    assert fs("READ", ino, io(reader, 0, 32)) == b"original"
    for name in (b".hidden\0", b"symbolic\0", b"hard\0", b"../outside\0"):
        fs("LOOKUP", ROOT, name, error=None)
        if fs.writable:
            fs("UNLINK", ROOT, name, error=None)
            fs("RENAME", ROOT, pack("=Q", ROOT) + b"file\0" + name, error=None)
    if fs.writable:
        for name in (b".new\0", b"../new\0", b"empty/new\0", b"a\0b\0", b"no-null"):
            fs("CREATE", ROOT, CREATE + name, error=None)
        fs("LINK", ROOT, pack("=Q", ino) + b"alias\0", error=None)
        fs("SYMLINK", ROOT, b"alias\0file\0", error=None)
        moved_entries(fs, root)
        read_write(fs, root, ino, reader)
    else:
        read_only(fs, ino, reader)
    fs.release(ino, reader, RDONLY)
    fs("DESTROY", 0)


def check(helper, writable):
    option = "--sandbox-rw" if writable else "--sandbox"
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp).resolve() / "Shared Files"
        root.mkdir()
        (root / "empty").mkdir()
        (root / ".hidden").write_bytes(b"hidden")
        outside = root.parent / "outside"
        outside.write_bytes(b"private")
        (root / "symbolic").symlink_to(outside)
        os.link(outside, root / "hard")
        with subprocess.Popen([helper, option, root], cwd="/", env={},
                              stdin=subprocess.PIPE, stdout=subprocess.PIPE) as proc:
            try:
                fs = Fuse(proc, writable)
                exercise(fs, root)
                proc.stdin.close()
                assert proc.wait(timeout=5) == 0
            finally:
                if proc.poll() is None:
                    proc.kill()
        assert outside.read_bytes() == b"private" and outside.samefile(root / "hard")
        assert (root / "symbolic").is_symlink() and (root / ".hidden").read_bytes() == b"hidden"
        remaining = {"empty", ".hidden", "symbolic", "hard"}
        if not writable:
            assert (root / "file").read_bytes() == b"original"
            remaining.add("file")
        assert {p.name for p in root.iterdir()} == remaining
        print(f"{option} passed ({fs.unique} requests)")


def timeout(signum, frame):
    raise TimeoutError("guesthouse-fsd did not finish in time")


if __name__ == "__main__":
    if len(sys.argv) != 2 or not __debug__:
        sys.exit(__doc__)
    signal.signal(signal.SIGALRM, timeout)
    signal.alarm(15)
    for writable in (False, True):
        check(Path(sys.argv[1]).resolve(strict=True), writable)
