"""Kernel and filesystem facts the Linux port depends on. Runs as root in a disposable privileged
container started by tools/test_linux_platform.py. Prints one JSON line per case."""
import contextlib
import ctypes
import errno
import fcntl
import json
import mmap
import os
import pathlib
import signal
import socket
import stat
import struct
import subprocess
import sys
import tempfile
import threading
import time

libc = ctypes.CDLL(None, use_errno=True)
AT_FDCWD, NOREPLACE, SYS_OPENAT2 = -100, 1, 437
NO_XDEV, NO_MAGICLINKS, NO_SYMLINKS, BENEATH = 1, 2, 4, 8
NOBODY = 65534
BLOCK = {"ext4": ["mkfs.ext4", "-q"], "xfs": ["mkfs.xfs", "-q"], "btrfs": ["mkfs.btrfs", "-q"],
         "vfat": ["mkfs.vfat", "-F32"], "exfat": ["mkfs.exfat"]}
FILESYSTEMS = (*BLOCK, "tmpfs", "overlay")
NATIVE = ("ext4", "xfs", "btrfs")
CASES = {}


class Skip(Exception):
    pass


def case(name):
    def add(function):
        CASES[name] = function
        return function
    return add


def per_fs(name):
    """One case per filesystem, given a fresh directory on it."""
    def add(function):
        for fs in FILESYSTEMS:
            CASES[f"{name}-{fs}"] = lambda fs=fs: with_fs(fs, function)
        return function
    return add


def with_fs(fs, function):
    with mounted(fs) as root:
        return function(root, fs)


def expect(observed, **wanted):
    wrong = {key: (observed.get(key), value) for key, value in wanted.items() if observed.get(key) != value}
    assert not wrong, f"got, wanted: {wrong}; all: {observed}"
    return observed


def run(*args):
    done = subprocess.run(args, capture_output=True, text=True, timeout=60)
    if done.returncode:
        raise RuntimeError(f"{args[0]}: {(done.stderr or done.stdout).strip()[:300]}")
    return done.stdout


def image(fs, where):
    path = pathlib.Path(where, f"{fs}-{time.monotonic_ns()}.img")
    with path.open("wb") as file:
        file.truncate(400 << 20)
    run(*BLOCK[fs], str(path))
    return path


@contextlib.contextmanager
def attached(img, fs):
    """The image mounted on a new directory."""
    point = tempfile.mkdtemp(prefix=f"{fs}-", dir="/mnt")
    try:
        run("mount", "-t", fs, "-o", "loop", str(img), point)
    except RuntimeError as error:
        os.rmdir(point)
        if "unknown filesystem type" in str(error):
            raise Skip(f"this kernel has no {fs}") from None
        raise
    try:
        yield pathlib.Path(point)
    finally:
        run("umount", point)
        os.rmdir(point)


@contextlib.contextmanager
def mounted(fs):
    with tempfile.TemporaryDirectory(dir="/var/tmp") as work:
        if fs == "overlay":  # the container's own root
            assert run("stat", "-f", "-c", "%T", work).strip().startswith("overlay")
            yield pathlib.Path(work)
        elif fs == "tmpfs":
            run("mount", "-t", "tmpfs", "tmpfs", work)
            try:
                yield pathlib.Path(work)
            finally:
                run("umount", work)
        else:
            with attached(image(fs, work), fs) as point:
                yield point


def outcome(action, *args):
    """"ok", or the name of the error."""
    try:
        action(*args)
        return "ok"
    except OSError as error:
        return errno.errorcode.get(error.errno, str(error.errno))


def check(result):
    if result < 0:
        code = ctypes.get_errno()
        raise OSError(code, os.strerror(code))
    return result


def rename_new(old, new):
    check(libc.renameat2(AT_FDCWD, os.fsencode(old), AT_FDCWD, os.fsencode(new), NOREPLACE))


def open_close(*args):
    os.close(os.open(*args))


def openat2(folder, path, flags, resolve):
    how = struct.pack("QQQ", flags | os.O_CLOEXEC, 0, resolve)
    os.close(check(libc.syscall(SYS_OPENAT2, folder, os.fsencode(path), how, len(how))))


def handle(path):
    """The file handle: filesystem-wide identity with a generation, so a reused inode number has another."""
    buffer, mount = ctypes.create_string_buffer(struct.pack("Ii", 128, 0), 136), ctypes.c_int()
    check(libc.name_to_handle_at(AT_FDCWD, os.fsencode(path), buffer, ctypes.byref(mount), 0))
    size, kind = struct.unpack_from("Ii", buffer, 0)
    return f"{kind}:{buffer.raw[8:8 + size].hex()}"


def statx(path):
    buffer = ctypes.create_string_buffer(256)
    check(libc.statx(AT_FDCWD, os.fsencode(path), 0x100, 0x1FFF, buffer))
    mask, = struct.unpack_from("I", buffer, 0)
    return dict(btime=struct.unpack_from("qI", buffer, 80) if mask & 0x800 else None,
                mnt_id=struct.unpack_from("Q", buffer, 144)[0] if mask & 0x1000 else None,
                dev=struct.unpack_from("II", buffer, 136))


@contextlib.contextmanager
def child(work):
    """Runs work() in another process up to its yield, for the length of the block. Any error ends it."""
    ready, said = os.pipe()
    stay, go = os.pipe()
    pid = os.fork()
    if not pid:
        try:
            os.close(go)
            generator = work()
            value = next(generator)
            os.write(said, json.dumps(value).encode())
            os.close(said)
            os.read(stay, 1)
            for _ in generator:
                pass
        except BaseException as error:
            with contextlib.suppress(OSError):
                os.write(said, json.dumps(f"child failed: {error}").encode())
        os._exit(0)
    os.close(said)
    os.close(stay)
    try:
        value = json.loads(os.read(ready, 65536) or "null")
        assert not str(value).startswith("child failed"), value
        yield pid, value
    finally:
        os.close(ready)
        os.close(go)
        with contextlib.suppress(ChildProcessError):
            os.waitpid(pid, 0)


def holding(path, flags, prot=None):
    def work():
        fd = os.open(path, flags)
        if prot is None:
            yield
        else:  # keeps only the mapping, as a game may
            view = mmap.mmap(fd, 4096, mmap.MAP_SHARED, prot)
            os.close(fd)
            yield
            view.close()
    return child(work)


def in_child(action, uid=0):
    """What action() returns in another process, as another user."""
    def work():
        if uid:
            os.setgroups([])
            os.setresgid(uid, uid, uid)
            os.setresuid(uid, uid, uid)
        yield action()
    with child(work) as (_, value):
        return value


def lease(path, kind, flags=None):
    if flags is None:
        flags = os.O_RDONLY if kind == fcntl.F_RDLCK else os.O_RDWR
    fd = os.open(path, flags)
    try:
        return outcome(fcntl.fcntl, fd, fcntl.F_SETLEASE, kind)
    finally:
        os.close(fd)


READ, WRITE = fcntl.F_RDLCK, fcntl.F_WRLCK


@per_fs("open-file")
def open_file(root, fs):
    """DAT-1: nothing stops an unlink, a rename or a replacement of a file another process has open."""
    seen = {}
    for name in ("unlink", "rename", "replace"):
        path = root / name
        path.write_bytes(b"old")

        def work(path=path):
            fd = os.open(path, os.O_RDWR)
            yield
            os.write(fd, b"lost")
            assert os.fstat(fd).st_nlink == (1 if path.name == "rename" else 0)
        with child(work):
            if name == "replace":
                (root / "new").write_bytes(b"new")
                seen[name] = outcome(os.replace, root / "new", path)
            else:
                seen[name] = outcome(os.unlink, path) if name == "unlink" else outcome(os.rename, path, root / "moved")
        if name == "replace":
            seen["content"] = path.read_text()
    folder = root / "dir"
    folder.mkdir()
    (folder / "world").write_bytes(b"x")
    with holding(folder / "world", os.O_RDWR):
        seen["rename_parent"] = outcome(os.rename, folder, root / "dir2")
    return expect(seen, unlink="ok", rename="ok", replace="ok", content="new", rename_parent="ok")


@per_fs("lease")
def leases(root, fs):
    """DAT-1: what a file lease can and cannot prove about other openers."""
    path = root / "world.ark"
    path.write_bytes(bytes(4096))
    if fs not in ("vfat", "exfat"):
        root.chmod(0o755)
        path.chmod(0o666)
    seen = dict(free_write=lease(path, WRITE), free_read=lease(path, READ), read_on_rdwr=lease(path, READ, os.O_RDWR),
                write_on_rdonly=lease(path, WRITE, os.O_RDONLY), directory=lease(root, READ, os.O_RDONLY))
    for name, flags, prot in (("rw", os.O_RDWR, None), ("ro", os.O_RDONLY, None), ("path", os.O_PATH, None),
                              ("mmap_rw", os.O_RDWR, mmap.PROT_READ | mmap.PROT_WRITE), ("mmap_ro", os.O_RDONLY, mmap.PROT_READ)):
        with holding(path, flags, prot):
            seen[f"{name}_write"], seen[f"{name}_read"] = lease(path, WRITE), lease(path, READ)
    own = os.open(path, os.O_RDONLY)
    seen["own_second_fd"] = lease(path, WRITE)
    os.close(own)
    seen["other_owner"] = in_child(lambda: lease(path, READ), NOBODY)
    program = root / "sleeper"
    program.write_bytes(pathlib.Path("/usr/bin/sleep").read_bytes())
    with contextlib.suppress(OSError):
        program.chmod(0o755)
    running = subprocess.Popen([program, "30"])
    time.sleep(0.2)
    seen["running_write"] = lease(program, WRITE, os.O_RDONLY)
    seen["running_read"] = lease(program, READ)
    running.kill()
    running.wait()
    return expect(seen, free_write="ok", free_read="ok", read_on_rdwr="EAGAIN", write_on_rdonly="ok", directory="EINVAL",
                  rw_write="EAGAIN", rw_read="EAGAIN", ro_write="EAGAIN", ro_read="ok", path_write="ok",
                  mmap_rw_write="EAGAIN", mmap_rw_read="EAGAIN", mmap_ro_write="EAGAIN", mmap_ro_read="ok",
                  own_second_fd="EAGAIN", other_owner="EACCES", running_write="EAGAIN", running_read="ok")


@case("lease-break")
def lease_break():
    """DAT-1: a new opener waits for the holder, and the notice kills a holder that ignores it."""
    def body(root, _):
        path = root / "world.ark"
        path.write_bytes(b"x")
        seen = dict(break_time=int(pathlib.Path("/proc/sys/fs/lease-break-time").read_text()))

        def hold(handled):
            def work():
                if handled:
                    signal.signal(signal.SIGIO, lambda *_: None)
                fd = os.open(path, os.O_RDWR)
                fcntl.fcntl(fd, fcntl.F_SETLEASE, WRITE)
                yield
                time.sleep(0.5)
                os.close(fd)
            return child(work)
        with hold(True):
            seen["nonblock_open"] = outcome(open_close, path, os.O_RDONLY | os.O_NONBLOCK)
            seen["stat"] = outcome(os.stat, path)
            seen["unlink_while_leased"] = in_child(lambda: outcome(os.rename, path, root / "gone"))
        (root / "gone").rename(path)
        with hold(False) as (pid, _):
            outcome(open_close, path, os.O_RDONLY | os.O_NONBLOCK)
            time.sleep(0.3)
            seen["unhandled"] = os.waitstatus_to_exitcode(os.waitpid(pid, 0)[1])
        with hold(True):
            began = time.monotonic()
            opener = threading.Thread(target=lambda: os.close(os.open(path, os.O_RDONLY)))
            opener.start()
            opener.join(0.4)
            seen["plain_open_waits"] = opener.is_alive()
        opener.join(10)
        seen["waited"] = round(time.monotonic() - began, 1)
        return expect(seen, nonblock_open="EAGAIN", stat="ok", unlink_while_leased="ok", unhandled=-signal.SIGIO, plain_open_waits=True)
    return with_fs("ext4", body)


@per_fs("rename")
def renames(root, fs):
    """DAT-5: what never-replace and plain rename do."""
    for name in ("file", "target"):
        (root / name).write_bytes(b"x")
    for name in ("dir", "empty", "full", "empty2", "dir2"):
        (root / name).mkdir()
    (root / "full/x").write_bytes(b"x")
    new = lambda a, b: outcome(rename_new, root / a, root / b)
    old = lambda a, b: outcome(os.rename, root / a, root / b)
    seen = dict(new_file_on_file=new("file", "target"), new_dir_on_empty=new("dir", "empty"), new_dir_on_full=new("dir", "full"),
                new_file_free=new("file", "file2"), new_dir_free=new("dir", "dir3"),
                dir_on_empty=old("dir2", "empty2"), dir_on_full=old("dir3", "full"), dir_on_file=old("dir3", "target"),
                file_on_dir=old("file2", "dir3"), file_on_file=old("file2", "target"))
    folder = os.open(root, os.O_RDONLY | os.O_DIRECTORY)
    seen["fsync_dir"] = outcome(os.fsync, folder)
    os.close(folder)
    seen["hard_link"] = outcome(os.link, root / "target", root / "link")
    seen["symlink"] = outcome(os.symlink, "target", root / "symlink")
    return expect(seen, new_file_on_file="EEXIST", new_dir_on_empty="EEXIST", new_dir_on_full="EEXIST", new_file_free="ok", new_dir_free="ok",
                  dir_on_empty="ok", dir_on_full="EEXIST" if fs == "xfs" else "ENOTEMPTY", dir_on_file="ENOTDIR", file_on_dir="EISDIR", file_on_file="ok", fsync_dir="ok",
                  **({} if fs in ("vfat", "exfat") else dict(hard_link="ok", symlink="ok")))


@per_fs("names")
def names(root, fs):
    """DAT-5, 6, 8, 16: names, modes and times a filesystem really keeps."""
    seen = {}
    for label, name in (("non_utf8", b"caf\xe9"), ("backslash", b"a\\b"), ("colon", b"a:b")):
        seen[label] = outcome(open_close, os.fsencode(root) + b"/" + name, os.O_CREAT | os.O_EXCL | os.O_WRONLY)
    (root / "Case").write_bytes(b"x")
    seen["case_sensitive"] = not (root / "case").exists()
    path = root / "private"
    os.close(os.open(path, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600))
    seen["created_0600"] = oct(stat.S_IMODE(path.stat().st_mode))
    seen["chown"] = outcome(os.chown, path, NOBODY, NOBODY)
    os.utime(path, ns=(1_700_000_001_123_456_789,) * 2)
    seen["mtime_kept"] = path.stat().st_mtime_ns - 1_700_000_001_000_000_000
    before = path.stat().st_ctime_ns
    time.sleep(0.05)
    path.chmod(0o600)
    seen["chmod_moves_ctime"] = path.stat().st_ctime_ns != before
    seen["statx"] = {key: value is not None for key, value in statx(path).items()}
    with path.open("rb") as file:
        seen["flock"] = outcome(fcntl.flock, file, fcntl.LOCK_EX | fcntl.LOCK_NB)
    if fs in (*NATIVE, "tmpfs", "overlay"):
        expect(seen, non_utf8="ok", backslash="ok", colon="ok", case_sensitive=True, created_0600="0o600", chown="ok",
               mtime_kept=123_456_789, chmod_moves_ctime=True)
    return seen


@per_fs("identity")
def identity(root, fs):
    """DAT-4: inode numbers return, at once on ext4 and then even with the same birth time. The handle tells."""
    seen = {"reused_after": None}
    folder = root / "install"
    folder.mkdir()
    first, born, was = folder.stat().st_ino, statx(folder)["btime"], outcome(handle, folder)
    seen["handle"] = was if was != "ok" else (was := handle(folder)) and "ok"
    for turn in range(1, 301):
        folder.rmdir()
        folder.mkdir()
        if folder.stat().st_ino == first:
            seen.update(reused_after=turn, btime_differs=statx(folder)["btime"] != born, handle_differs=seen["handle"] == "ok" and handle(folder) != was)
            break
    if fs in NATIVE:
        expect(seen, handle="ok")
        assert seen["reused_after"] is None or seen["handle_differs"], seen
    if fs == "ext4":  # btime_differs depends on the clock tick
        expect(seen, reused_after=1)
    return seen


@case("remount")
def remount():
    """DAT-4: what survives a remount of the same filesystem."""
    seen = {}
    with tempfile.TemporaryDirectory(dir="/var/tmp") as work:
        for fs in NATIVE:
            try:
                img, other = image(fs, work), image("ext4", work)
                with attached(img, fs) as root:
                    (root / "d").mkdir()
                    one, x = (root / "d").stat(), statx(root / "d")
                    uuid, was = run("blkid", "-s", "UUID", "-o", "value", str(img)).strip(), handle(root / "d")
                with attached(other, "ext4"), attached(img, fs) as root:
                    two, y = (root / "d").stat(), statx(root / "d")
                    seen[fs] = dict(dev_same=one.st_dev == two.st_dev, ino_same=one.st_ino == two.st_ino, btime_same=x["btime"] == y["btime"],
                                    mnt_id_same=x["mnt_id"] == y["mnt_id"], handle_same=was == handle(root / "d"), uuid_same=uuid == run("blkid", "-s", "UUID", "-o", "value", str(img)).strip())
            except Skip as why:
                seen[fs] = str(why)
    expect(seen["ext4"], dev_same=False, ino_same=True, btime_same=True, handle_same=True, uuid_same=True)
    return seen


@case("btrfs-subvolume")
def subvolume():
    def body(root, _):
        run("btrfs", "subvolume", "create", str(root / "sub"))
        (root / "f").write_bytes(b"x")
        fd = os.open(root, os.O_RDONLY | os.O_DIRECTORY)
        seen = dict(dev_differs=(root / "sub").stat().st_dev != root.stat().st_dev, rename=outcome(os.rename, root / "f", root / "sub/f"),
                    mnt_id_same=statx(root)["mnt_id"] == statx(root / "sub")["mnt_id"],
                    no_xdev=outcome(openat2, fd, "sub", os.O_RDONLY | os.O_DIRECTORY, NO_XDEV), ino=(root / "sub").stat().st_ino)
        os.close(fd)
        return expect(seen, dev_differs=True, rename="EXDEV", mnt_id_same=True, no_xdev="ok")
    return with_fs("btrfs", body)


@case("bind-mount")
def bind_mount():
    """DAT-5, 6: a bind mount is an ordinary directory until somebody asks for its mount id."""
    def body(root, _):
        saved, outside = root / "SavedArks", root / "outside"
        (saved / "nested").mkdir(parents=True)
        outside.mkdir()
        (outside / "keep").write_bytes(b"x")
        (saved / "a").write_bytes(b"x")
        run("mount", "--bind", str(outside), str(saved / "nested"))
        try:
            fd = os.open(saved, os.O_RDONLY | os.O_DIRECTORY)
            seen = dict(is_link=(saved / "nested").is_symlink(), st_dev_same=(saved / "nested").stat().st_dev == saved.stat().st_dev,
                        is_mount_by_dev=os.path.ismount(saved / "nested"), mnt_id_differs=statx(saved)["mnt_id"] != statx(saved / "nested")["mnt_id"],
                        walked=sorted(str(p.relative_to(saved)) for p in saved.rglob("*")), rename=outcome(os.rename, saved / "a", saved / "nested/a"),
                        link=outcome(os.link, saved / "a", saved / "nested/a"), no_xdev=outcome(openat2, fd, "nested", os.O_RDONLY, NO_XDEV),
                        beneath=outcome(openat2, fd, "nested/keep", os.O_RDONLY, BENEATH), rmdir=outcome(os.rmdir, saved / "nested"))
            done = subprocess.run(["rm", "-rf", str(saved)], capture_output=True, text=True)
            seen.update(recursive_delete=done.stderr.strip()[-40:], target_emptied=not (outside / "keep").exists())
            os.close(fd)
        finally:
            run("umount", str(saved / "nested"))
        return expect(seen, is_link=False, st_dev_same=True, is_mount_by_dev=False, mnt_id_differs=True, rename="EXDEV", link="EXDEV",
                      no_xdev="EXDEV", beneath="ok", rmdir="EBUSY", target_emptied=True)
    return with_fs("ext4", body)


@case("openat2")
def beneath():
    def body(root, _):
        (root / "in").mkdir()
        (root / "in/real").mkdir()
        (root / "out").mkdir()
        for name, target in (("in/away", "../out"), ("in/abs", "/etc"), ("in/near", "real")):
            os.symlink(target, root / name)
        fd = os.open(root / "in", os.O_RDONLY | os.O_DIRECTORY)
        go = lambda path, how: outcome(openat2, fd, path, os.O_RDONLY, how)
        seen = dict(dotdot=go("../out", BENEATH), dotdot_back=go("real/..", BENEATH), dotdot_out_and_in=go("../in/real", BENEATH), link_out=go("away", BENEATH), link_abs=go("abs", BENEATH),
                    link_inside=go("near", BENEATH), link_inside_no_symlinks=go("near", BENEATH | NO_SYMLINKS), magic=outcome(openat2, AT_FDCWD, "/proc/self/cwd", os.O_RDONLY, NO_MAGICLINKS),
                    trailing_link_nofollow=go("near", BENEATH | NO_SYMLINKS), unknown_flag=go("real", 1 << 20))
        os.close(fd)
        return expect(seen, dotdot="EXDEV", dotdot_back="ok", dotdot_out_and_in="EXDEV", link_out="EXDEV", link_abs="EXDEV", link_inside="ok",
                      link_inside_no_symlinks="ELOOP", magic="ELOOP", unknown_flag="EINVAL")
    return with_fs("ext4", body)


@case("special-files")
def special():
    """DAT-6: opening a FIFO with no writer blocks, and O_NONBLOCK lets fstat tell."""
    def body(root, _):
        os.mkfifo(root / "fifo")
        sock = socket.socket(socket.AF_UNIX)
        sock.bind(str(root / "sock"))
        pid = os.fork()
        if not pid:
            os.open(root / "fifo", os.O_RDONLY)
            os._exit(0)
        time.sleep(0.5)
        seen = dict(fifo_blocks=os.waitpid(pid, os.WNOHANG) == (0, 0))
        os.kill(pid, signal.SIGKILL)
        os.waitpid(pid, 0)
        fd = os.open(root / "fifo", os.O_RDONLY | os.O_NONBLOCK | os.O_NOFOLLOW)
        seen.update(nonblock_is_fifo=stat.S_ISFIFO(os.fstat(fd).st_mode), socket_open=outcome(open_close, root / "sock", os.O_RDONLY | os.O_NONBLOCK))
        os.close(fd)
        os.symlink("x", root / "link")
        seen["link_nofollow"] = outcome(open_close, root / "link", os.O_RDONLY | os.O_NOFOLLOW)
        return expect(seen, fifo_blocks=True, nonblock_is_fifo=True, socket_open="ENXIO", link_nofollow="ELOOP")
    return with_fs("ext4", body)


@case("missing-mount")
def missing_mount():
    """DAT-3: an unmounted disk is an empty folder that takes writes."""
    with tempfile.TemporaryDirectory(dir="/var/tmp") as work:
        img, point = image("ext4", work), pathlib.Path(work, "backups")
        point.mkdir()
        run("mount", "-o", "loop", str(img), str(point))
        (point / "TheIsland.zip").write_bytes(b"x")
        (point / ".root-id").write_text("7f3a")
        held = os.open(point, os.O_RDONLY | os.O_DIRECTORY)
        mount_id = statx(point)["mnt_id"]
        seen = dict(unmount_while_held=run("sh", "-c", f"umount {point} 2>&1 || true").strip()[-15:])
        run("umount", "-l", str(point))  # as a pulled disk: gone from the tree
        seen.update(exists=point.is_dir(), listed=sorted(os.listdir(point)), mount_id_differs=mount_id != statx(point)["mnt_id"],
                    write=outcome((point / "stray.zip").write_bytes, b"x"), held_still_old=sorted(os.listdir(held)))
        os.close(held)
        run("sh", "-c", f"mount -o loop {img} {point} && umount {point}")
        seen["stray_on_root_disk"] = os.listdir(point)
        return expect(seen, unmount_while_held="target is busy.", exists=True, listed=[], mount_id_differs=True, write="ok",
                      stray_on_root_disk=["stray.zip"])


@case("frozen-disk")
def frozen():
    """NET-9: a write to a stuck disk cannot be ended, not even by SIGKILL. Other disks go on."""
    def body(root, _):
        (root / "log").touch()
        run("fsfreeze", "-f", str(root))
        try:
            pid = os.fork()
            if not pid:
                (root / "log").write_bytes(b"x")
                os._exit(0)
            time.sleep(0.5)
            os.kill(pid, signal.SIGKILL)
            time.sleep(0.5)
            state = pathlib.Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()[0]
            seen = dict(state_after_sigkill=state, stat=outcome(os.stat, root / "log"), other_disk=outcome(pathlib.Path("/var/tmp/other").write_bytes, b"x"))
        finally:
            run("fsfreeze", "-u", str(root))
        seen["ends_after_thaw"] = os.waitstatus_to_exitcode(os.waitpid(pid, 0)[1])
        return expect(seen, state_after_sigkill="D", other_disk="ok", ends_after_thaw=-signal.SIGKILL)
    return with_fs("ext4", body)


@case("errno")
def errnos():
    """DAT-2, 5: Windows error numbers in shared code mean something else here."""
    seen = {number: errno.errorcode.get(number) for number in (3, 15, 17, 18, 21, 32, 33, 53, 67, 80, 123, 145, 161, 183)}
    assert (seen[17], seen[18], seen[21], seen[123], seen[32], seen[33]) == ("EEXIST", "EXDEV", "EISDIR", "ENOMEDIUM", "EPIPE", "EDOM"), seen
    return seen


def take(kind, path):
    fd = os.open(path, os.O_RDWR)
    if kind == "flock":
        fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
    else:
        fcntl.fcntl(fd, 37, struct.pack("hhqqi4x", fcntl.F_WRLCK, 0, 0, 0, 0))  # F_OFD_SETLK
    return fd


@case("locks")
def locks():
    """BLD-21: the kernel drops a lock at kill -9, unless another process inherited the descriptor."""
    seen = {}
    path = pathlib.Path("/var/tmp/hub.lock")
    path.touch()
    for kind in ("flock", "ofd"):
        for leak in (False, True):
            # The holder is replaced by python through exec so that only an inheritable descriptor survives in its child.
            holder = subprocess.Popen([sys.executable, __file__, "--hold", kind, str(path), str(int(leak))], stdout=subprocess.PIPE, text=True)
            helper = int(holder.stdout.readline())
            seen[f"{kind}_second"] = outcome(take, kind, path)
            holder.kill()
            holder.wait()
            time.sleep(0.2)
            seen[f"{kind}_after_kill{'_with_leak' if leak else ''}"] = outcome(lambda: os.close(take(kind, path)))
            os.kill(helper, signal.SIGKILL)
            time.sleep(0.2)
            seen[f"{kind}_after_helper{'_with_leak' if leak else ''}"] = outcome(lambda: os.close(take(kind, path)))
    first = take("flock", path)
    path.unlink()
    path.touch()
    seen["deleted_lock_file_gives_two_owners"] = outcome(lambda: os.close(take("flock", path)))
    os.close(first)
    return expect(seen, flock_second="EAGAIN", ofd_second="EAGAIN", flock_after_kill="ok", ofd_after_kill="ok",
                  flock_after_kill_with_leak="EAGAIN", ofd_after_kill_with_leak="EAGAIN", flock_after_helper_with_leak="ok",
                  deleted_lock_file_gives_two_owners="ok")


@case("proc-cmdline")
def cmdline():
    """DAT-9, RUN-22: any local user reads arguments, not the environment."""
    secret = subprocess.Popen(["sleep", "60"], executable="/usr/bin/sleep", env={"TOKEN": "canary"})
    bait = subprocess.Popen([sys.executable, "-c", "import time; time.sleep(60)", "?ServerPassword=canary"])
    time.sleep(0.2)
    read = lambda pid, name: in_child(lambda: pathlib.Path(f"/proc/{pid}/{name}").read_bytes().decode(errors="replace"), NOBODY)
    seen = dict(cmdline="canary" in read(bait.pid, "cmdline"),
                environ=in_child(lambda: outcome(open, f"/proc/{secret.pid}/environ", "rb"), NOBODY),
                maps=in_child(lambda: outcome(open, f"/proc/{secret.pid}/maps", "rb"), NOBODY),
                cwd=in_child(lambda: outcome(os.readlink, f"/proc/{secret.pid}/cwd"), NOBODY),
                exe=in_child(lambda: outcome(os.readlink, f"/proc/{secret.pid}/exe"), NOBODY),
                fd=in_child(lambda: outcome(os.listdir, f"/proc/{secret.pid}/fd"), NOBODY))
    for process in (secret, bait):
        process.kill()
        process.wait()
    return expect(seen, cmdline=True, environ="EACCES", maps="EACCES", cwd="EACCES", exe="EACCES", fd="EACCES")


@case("peer-cred")
def peer_cred():
    """DAT-14: identity is fixed at connect; supplementary groups come from SO_PEERGROUPS."""
    path = "/var/tmp/hub.sock"
    server = socket.socket(socket.AF_UNIX)
    server.bind(path)
    os.chown(path, 0, 4444)
    os.chmod(path, 0o660)
    server.listen()

    def work(uid, groups):
        def body():
            os.setgroups(groups)
            os.setresgid(uid, uid, uid)
            os.setresuid(uid, uid, uid)
            client = socket.socket(socket.AF_UNIX)
            result = outcome(client.connect, path)
            yield result
            client.close()
        return body
    seen = {}
    with child(work(1001, [])) as (_, value):
        seen["outside_group"] = value
    with child(work(1002, [4444])) as (_, value):
        seen["in_group"] = value
        peer, _ = server.accept()
        pid, uid, gid = struct.unpack("3i", peer.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))
        raw = peer.getsockopt(socket.SOL_SOCKET, 59, 256)  # SO_PEERGROUPS
        seen.update(uid=uid, primary_gid=gid, groups=list(struct.unpack(f"{len(raw) // 4}I", raw)))
        seen["pidfd"] = outcome(lambda: peer.getsockopt(socket.SOL_SOCKET, 77, 4))  # SO_PEERPIDFD, Linux 6.5
        peer.close()
    os.unlink(path)
    return expect(seen, outside_group="EACCES", in_group="ok", uid=1002, primary_gid=1002, groups=[4444])


@case("nice")
def nice():
    """NET-12: an unprivileged thread cannot raise its priority again, and only that thread changes."""
    def unprivileged():
        result = {}

        def lower():
            tid = threading.get_native_id()
            os.setpriority(os.PRIO_PROCESS, tid, 10)
            result["back"] = outcome(os.setpriority, os.PRIO_PROCESS, tid, 0)
            result["after"] = os.getpriority(os.PRIO_PROCESS, tid)
        worker = threading.Thread(target=lower)
        worker.start()
        worker.join()
        result["main_thread"] = os.getpriority(os.PRIO_PROCESS, threading.get_native_id())
        result["idle_io_back"] = None
        fresh = threading.Thread(target=lambda: result.update(new_thread=os.getpriority(os.PRIO_PROCESS, threading.get_native_id())))
        fresh.start()
        fresh.join()
        # ioprio_set(IOPRIO_WHO_PROCESS, this thread, idle), then back to best effort
        ioprio = 251 if os.uname().machine == "x86_64" else 30
        result["io_idle"] = libc.syscall(ioprio, 1, 0, 3 << 13)
        result["idle_io_back"] = libc.syscall(ioprio, 1, 0, (2 << 13) | 4)
        result["above_normal"] = outcome(os.setpriority, os.PRIO_PROCESS, 0, -1)
        return result
    return expect(in_child(unprivileged, NOBODY), back="EACCES", after=10, main_thread=0, new_thread=0, above_normal="EACCES")


@case("ports")
def ports():
    """NET-10: what a bind refuses, as an unprivileged user with the usual first port of 1024."""
    def body():
        bind = lambda port: outcome(lambda: socket.socket().bind(("127.0.0.1", port)))
        server = socket.socket()
        server.bind(("127.0.0.1", 0))
        server.listen()
        low, high = map(int, pathlib.Path("/proc/sys/net/ipv4/ip_local_port_range").read_text().split())
        with socket.socket() as dialled:
            dialled.connect(server.getsockname())
            mine = dialled.getsockname()[1]
        return dict(first=int(pathlib.Path("/proc/sys/net/ipv4/ip_unprivileged_port_start").read_text()), privileged=bind(80),
                    in_use=bind(server.getsockname()[1]), absent_address=outcome(lambda: socket.socket().bind(("203.0.113.9", 0))),
                    range=[low, high], outgoing_port_in_range=low <= mine <= high)
    return expect(in_child(body, NOBODY), first=1024, privileged="EACCES", in_use="EADDRINUSE", absent_address="EADDRNOTAVAIL", outgoing_port_in_range=True)


@case("casefold")
def casefold():
    if not os.path.exists("/sys/fs/ext4/features/casefold"):
        raise Skip("this kernel has no ext4 casefold (CONFIG_UNICODE)")
    with tempfile.TemporaryDirectory(dir="/var/tmp") as work:
        img = pathlib.Path(work, "img")
        with img.open("wb") as file:
            file.truncate(64 << 20)
        run("mkfs.ext4", "-q", "-O", "casefold", str(img))
        with attached(img, "ext4") as root:
            (root / "d").mkdir()
            run("chattr", "+F", str(root / "d"))
            (root / "d/World").write_bytes(b"x")
            return expect(dict(folded=(root / "d/world").exists()), folded=True)


@case("xvfb")
def xvfb():
    """RUN-19: -displayfd picks a free number with no race, and a cookie keeps other users out."""
    def start(number, *options):
        ready, said = os.pipe()
        auth = f"/var/tmp/xauth-{number}"
        run("xauth", "-f", auth, "add", ":0", "MIT-MAGIC-COOKIE-1", "%032x" % (number + 1))
        server = subprocess.Popen(["Xvfb", "-displayfd", str(said), "-nolisten", "tcp", "-screen", "0", "640x480x16", "-auth", auth, *options],
                                  pass_fds=(said,), stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        os.close(said)
        return server, ready
    rounds, stale = [], 0
    pathlib.Path("/tmp/.X0-lock").write_text("%10d\n" % 4194000)  # left by a crash
    for _ in range(10):
        servers = [start(n) for n in range(4)]
        numbers = []
        for server, ready in servers:
            with os.fdopen(ready) as pipe:
                numbers.append(pipe.readline().strip())
        rounds.append(len({n for n in numbers if n}))
        for server, _ in servers:
            server.kill()
            server.wait()
        stale = max(stale, len(list(pathlib.Path("/tmp").glob(".X*-lock"))))
    server, ready = start(9)
    with os.fdopen(ready) as pipe:
        number = pipe.readline().strip()
    run("xauth", "-f", "/var/tmp/good", "add", f":{number}", "MIT-MAGIC-COOKIE-1", "%032x" % 10)
    run("chmod", "644", "/var/tmp/good")
    info = lambda env: subprocess.run(["xdpyinfo", "-display", f":{number}"], capture_output=True, env={"PATH": os.environ["PATH"], **env}).returncode
    seen = dict(started=rounds, most_stale_locks=stale, with_cookie=info({"XAUTHORITY": "/var/tmp/good"}), without=info({"XAUTHORITY": "/nonexistent"}))
    server.kill()
    server.wait()
    return expect(seen, started=[4] * 10, with_cookie=0, without=1)


def hold_lock(kind, path, leak):
    fd = take(kind, path)
    os.set_inheritable(fd, leak == "1")
    helper = subprocess.Popen(["sleep", "60"], close_fds=False)
    print(helper.pid, flush=True)
    time.sleep(60)


def report(name, function):
    began = time.monotonic()
    try:
        status, value = "PASS", function()
    except Skip as why:
        status, value = "SKIP", str(why)
    except Exception as error:
        status, value = "FAIL", f"{type(error).__name__}: {error}"
    print(json.dumps(dict(case=name, status=status, seconds=round(time.monotonic() - began, 1), observed=value)), flush=True)
    return status


def main(cases):
    if sys.argv[1:2] == ["--list"]:
        print(json.dumps(list(cases)))
        return
    for name in sys.argv[1:] or cases:
        report(name, cases[name])


if __name__ == "__main__":
    if sys.argv[1:2] == ["--hold"]:
        hold_lock(*sys.argv[2:])
    else:
        main(CASES)
