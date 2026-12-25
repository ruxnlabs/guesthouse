# SPDX-License-Identifier: GPL-2.0-or-later
"""Root-confined symlink and traversal-escape tests:
python3 -IB test-symlinks.py /path/to/guesthouse-fsd
"""

import importlib.util
import os
from pathlib import Path
import signal
import stat
from struct import pack, unpack_from
import subprocess
import sys
import tempfile


def load_service():
    path = Path(__file__).with_name("test-service.py")
    spec = importlib.util.spec_from_file_location("test_service", path)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


SVC = load_service()
DT_LNK = 10


def list_with_types(fs, ino):
    fh, = unpack_from("=Q", fs("OPENDIR", ino, bytes(8)))
    data = fs("READDIR", ino, SVC.io(fh, 0, 16384))
    out = {}
    pos = 0
    while pos < len(data):
        _, _, length, kind = SVC.DIRENT.unpack_from(data, pos)
        pos += SVC.DIRENT.size
        name = data[pos:pos + length]
        out[name] = kind
        pos += (length + 7) & ~7
    fs("RELEASEDIR", ino, pack("=Q16x", fh))
    out.pop(b".", None)
    out.pop(b"..", None)
    return out


def check_mode_symlink(reply, expected_len=None):
    size, = unpack_from("=Q", reply[-88:], 8)
    mode, = unpack_from("=I", reply[-88:], 60)
    assert stat.S_ISLNK(mode), oct(mode)
    if expected_len is not None:
        assert size == expected_len, (size, expected_len)


def test_confined_and_escapes(helper, option):
    with tempfile.TemporaryDirectory() as tmp:
        base = Path(tmp).resolve()
        root = base / "Shared"
        root.mkdir()
        root.chmod(0o700)
        # Sibling directory sharing the same path prefix as root ("Shared2")
        sibling = base / "Shared2"
        sibling.mkdir()
        sibling_secret = sibling / "secret.txt"
        sibling_secret.write_bytes(b"prefix-escape")
        outside = base / "outside.txt"
        outside.write_bytes(b"outside-secret")

        # Legitimate in-root files and directories
        (root / "hello.txt").write_bytes(b"hello")
        sub = root / "sub"
        sub.mkdir()
        (sub / "nested.txt").write_bytes(b"nested")
        (root / ".dotdir").mkdir()
        dotfile = root / ".dotdir" / "secret"
        dotfile.write_bytes(b"dot")
        os.link(outside, root / "hardlink.txt")

        # Allowed in-root symlinks
        (root / "rel_file").symlink_to("hello.txt")
        (root / "rel_dir").symlink_to("sub")
        (sub / "rel_up").symlink_to("../hello.txt")
        (root / "abs_in").symlink_to(root / "hello.txt")
        (sub / "abs_up").symlink_to(root / "hello.txt")
        (root / "chain1").symlink_to("chain2")
        (root / "chain2").symlink_to("sub/nested.txt")
        (root / "dangling_ok").symlink_to("sub/future.txt")
        (root / "dot_link").symlink_to(".dotdir/secret")

        # Disallowed traversal-escape, loop, hardlink, and outside symlinks
        (root / "esc_rel").symlink_to("../outside.txt")
        (sub / "esc_nested").symlink_to("../../outside.txt")
        (root / "esc_abs").symlink_to(outside)
        (root / "esc_etc").symlink_to("/etc/hosts")
        (root / "esc_prefix").symlink_to(sibling_secret)
        (root / "esc_slash").symlink_to("/")
        (root / "esc_chain1").symlink_to("esc_chain2")
        (root / "esc_chain2").symlink_to("../outside.txt")
        (root / "esc_hard").symlink_to("hardlink.txt")
        (root / "esc_dangling_up").symlink_to("sub/../../outside.txt")
        (root / "esc_missing_dotdot").symlink_to("nope/../../outside.txt")
        (root / "loop_self").symlink_to("loop_self")
        (root / "loop_a").symlink_to("loop_b")
        (root / "loop_b").symlink_to("loop_a")
        # Deep chain exceeding GHFS_SYMLINK_MAX_DEPTH (40)
        for i in range(45):
            nxt = f"deep_{i + 1}" if i < 44 else "hello.txt"
            (root / f"deep_{i}").symlink_to(nxt)

        with subprocess.Popen(SVC.service(helper, option, root), cwd="/", env={},
                              stdin=subprocess.PIPE, stdout=subprocess.PIPE) as proc:
            try:
                fs = SVC.Fuse(proc, option)
                entries = list_with_types(fs, SVC.ROOT)

                # All confined symlinks appear as DT_LNK
                for name in (b"rel_file", b"rel_dir", b"abs_in", b"chain1", b"chain2", b"dangling_ok"):
                    assert entries.get(name) == DT_LNK, (option, name, entries)
                # Dotfile symlink only visible in project mode
                assert (b"dot_link" in entries) == fs.project

                # Escaping, hardlink, and loop symlinks are completely hidden from READDIR
                for bad in (
                    b"esc_rel", b"esc_abs", b"esc_etc", b"esc_prefix", b"esc_slash",
                    b"esc_chain1", b"esc_chain2", b"esc_hard", b"esc_dangling_up",
                    b"esc_missing_dotdot", b"loop_self", b"loop_a", b"loop_b", b"deep_0",
                ):
                    assert bad not in entries, (option, bad)
                    fs("LOOKUP", SVC.ROOT, bad + b"\0", error=None)
                    if fs.writable:
                        fs("UNLINK", SVC.ROOT, bad + b"\0", error=None)
                        fs("RENAME", SVC.ROOT, pack("=Q", SVC.ROOT) + bad + b"\0renamed\0", error=None)

                # Verify LOOKUP + GETATTR + READLINK + st_size + OPEN refusal on confined symlinks
                rel_lookup = fs("LOOKUP", SVC.ROOT, b"rel_file\0")
                rel_ino = SVC.node(rel_lookup)
                rel_target = fs("READLINK", rel_ino)
                assert rel_target == b"hello.txt"
                check_mode_symlink(rel_lookup, len(rel_target))
                check_mode_symlink(fs("GETATTR", rel_ino, bytes(16)), len(rel_target))
                fs("OPEN", rel_ino, pack("=II", SVC.RDONLY, 0), error=None)

                # Host-absolute symlink inside root must rewrite to relative target (never leak host path)
                abs_lookup = fs("LOOKUP", SVC.ROOT, b"abs_in\0")
                abs_ino = SVC.node(abs_lookup)
                target = fs("READLINK", abs_ino)
                assert target == b"hello.txt", target
                assert str(root).encode() not in target
                check_mode_symlink(abs_lookup, len(target))
                check_mode_symlink(fs("GETATTR", abs_ino, bytes(16)), len(target))

                sub_ino = SVC.node(fs("LOOKUP", SVC.ROOT, b"sub\0"))
                sub_entries = list_with_types(fs, sub_ino)
                assert sub_entries.get(b"rel_up") == DT_LNK
                assert sub_entries.get(b"abs_up") == DT_LNK
                assert b"esc_nested" not in sub_entries
                fs("LOOKUP", sub_ino, b"esc_nested\0", error=None)

                abs_up_lookup = fs("LOOKUP", sub_ino, b"abs_up\0")
                abs_up_ino = SVC.node(abs_up_lookup)
                abs_up_target = fs("READLINK", abs_up_ino)
                assert abs_up_target == b"../hello.txt"
                check_mode_symlink(abs_up_lookup, len(abs_up_target))
                check_mode_symlink(fs("GETATTR", abs_up_ino, bytes(16)), len(abs_up_target))

                # Chained confined symlink works
                c1_ino = SVC.node(fs("LOOKUP", SVC.ROOT, b"chain1\0"))
                assert fs("READLINK", c1_ino) == b"chain2"

                # Dotfile symlink obeys project mode
                if fs.project:
                    d_ino = SVC.node(fs("LOOKUP", SVC.ROOT, b"dot_link\0"))
                    assert fs("READLINK", d_ino) == b".dotdir/secret"
                else:
                    fs("LOOKUP", SVC.ROOT, b"dot_link\0", error=None)

                # Host retargeting attack after LOOKUP must be caught on READLINK and GETATTR
                retarget = root / "retarget"
                retarget.symlink_to("hello.txt")
                rt_ino = SVC.node(fs("LOOKUP", SVC.ROOT, b"retarget\0"))
                assert fs("READLINK", rt_ino) == b"hello.txt"
                tmp_link = root / ".tmp_retarget"
                tmp_link.symlink_to(outside)
                tmp_link.replace(retarget)
                fs("READLINK", rt_ino, error=None)
                fs("GETATTR", rt_ino, bytes(16), error=None)
                retarget.unlink()

                # Guest FUSE_SYMLINK creation tests
                if fs.writable:
                    # Relative in-root creation succeeds, can rename and unlink
                    created = fs("SYMLINK", SVC.ROOT, b"guest_link\0sub/nested.txt\0")
                    g_ino = SVC.node(created)
                    g_target = fs("READLINK", g_ino)
                    assert g_target == b"sub/nested.txt"
                    check_mode_symlink(created, len(g_target))
                    check_mode_symlink(fs("GETATTR", g_ino, bytes(16)), len(g_target))
                    fs("RENAME", SVC.ROOT, pack("=Q", SVC.ROOT) + b"guest_link\0guest_moved\0")
                    assert fs("READLINK", g_ino) == b"sub/nested.txt"
                    fs("UNLINK", SVC.ROOT, b"guest_moved\0")
                    assert not (root / "guest_moved").exists()

                    # Nested relative creation going up to root succeeds
                    n_created = fs("SYMLINK", sub_ino, b"to_root\0../hello.txt\0")
                    n_ino = SVC.node(n_created)
                    assert fs("READLINK", n_ino) == b"../hello.txt"
                    fs("UNLINK", sub_ino, b"to_root\0")

                    # Escaping, absolute, self-loop, and hidden (when !project) targets all refused
                    bad_creations = [
                        (SVC.ROOT, b"bad1\0../outside.txt\0"),
                        (SVC.ROOT, b"bad2\0/etc/hosts\0"),
                        (SVC.ROOT, b"bad3\0" + str(root / "hello.txt").encode() + b"\0"),
                        (SVC.ROOT, b"bad4\0sub/../../outside.txt\0"),
                        (SVC.ROOT, b"bad5\0bad5\0"),
                        (SVC.ROOT, b"bad6\0hardlink.txt\0"),
                        (sub_ino, b"bad7\0../../outside.txt\0"),
                    ]
                    if not fs.project:
                        bad_creations.append((SVC.ROOT, b"bad8\0.dotdir/secret\0"))
                    for parent_id, payload in bad_creations:
                        fs("SYMLINK", parent_id, payload, error=None)
                    for n in ("bad1", "bad2", "bad3", "bad4", "bad5", "bad6", "bad8"):
                        assert not (root / n).exists() and not (root / n).is_symlink(), n
                    assert not (sub / "bad7").exists() and not (sub / "bad7").is_symlink()
                else:
                    fs("SYMLINK", SVC.ROOT, b"ro_link\0hello.txt\0", error=SVC.EROFS)

                fs("DESTROY", 0)
                proc.stdin.close()
                assert proc.wait(timeout=5) == 0
            finally:
                if proc.poll() is None:
                    proc.kill()
        assert outside.read_bytes() == b"outside-secret"
        assert sibling_secret.read_bytes() == b"prefix-escape"
    print(f"confined symlinks {option} passed")


def timeout(_signum, _frame):
    raise TimeoutError("test-symlinks.py timed out")


if __name__ == "__main__":
    if len(sys.argv) != 2 or not __debug__:
        sys.exit(__doc__)
    signal.signal(signal.SIGALRM, timeout)
    signal.alarm(60)
    helper = Path(sys.argv[1]).resolve(strict=True)
    for option in ("--sandbox", "--sandbox-rw", "--sandbox-project", "--sandbox-project-rw"):
        test_confined_and_escapes(helper, option)
