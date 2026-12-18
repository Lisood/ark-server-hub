"""Check that headless Linux programs link only the C library, libm and libgcc_s.

    python3 -I tools/linux-evidence/headless/elf_needed.py [--glibc-max 2.39] PROGRAM...
    python3 -I tools/linux-evidence/headless/elf_needed.py --self-test

Reads each program's ELF dynamic section (DT_NEEDED) and GNU version needs itself, so it needs no
binutils. Fails on any other library, and names the graphical, GPU, keyring or session-bus ones that
"Cargo and package contracts" in LINUX_RELEASE_PLAN.md keeps out of the daemon and CLI. With --glibc-max
it also fails on a GLIBC_ symbol version above that floor.
"""
import argparse
import re
import struct
import sys
import tempfile
from pathlib import Path

ALLOWED = re.compile(r"(libc\.so\.6|libm\.so\.6|libgcc_s\.so\.1|ld-linux-[\w.-]+\.so\.\d+)")
GRAPHICAL = re.compile(r"x11|xcb|xcursor|xi\.so|xrandr|xkbcommon|wayland|libgl|egl|glx|vulkan|drm|gbm|nvidia|mesa|secret|keyring|kwallet"
                       r"|dbus|gtk|gdk|glib|gio|fontconfig|freetype|atk|pango|cairo|asound|pulse|portal|ssl|crypto", re.I)
SHT_DYNAMIC, SHT_GNU_VERNEED, DT_NEEDED = 6, 0x6FFFFFFE, 1


def read(path):
    """(NEEDED names, GLIBC_ versions) of an ELF file."""
    data = Path(path).read_bytes()
    if data[:4] != b"\x7fELF" or data[4] not in (1, 2) or data[5] not in (1, 2):
        raise ValueError(f"{path} is not an ELF file")
    wide, end = data[4] == 2, "<" if data[5] == 1 else ">"
    if wide:
        shoff, = struct.unpack_from(end + "Q", data, 0x28)
        shentsize, shnum = struct.unpack_from(end + "HH", data, 0x3A)
        section, dyn = end + "IIQQQQIIQQ", end + "qQ"
    else:
        shoff, = struct.unpack_from(end + "I", data, 0x20)
        shentsize, shnum = struct.unpack_from(end + "HH", data, 0x2E)
        section, dyn = end + "IIIIIIIIII", end + "iI"
    sections = [struct.unpack_from(section, data, shoff + i * shentsize) for i in range(shnum)]

    def text(index, offset):
        start = sections[index][4] + offset
        return data[start:data.index(b"\0", start)].decode()

    needed, versions = [], set()
    for _, kind, _, _, offset, size, link, info, _, _ in sections:
        if kind == SHT_DYNAMIC:
            for at in range(offset, offset + size, struct.calcsize(dyn)):
                tag, value = struct.unpack_from(dyn, data, at)
                if tag == 0:
                    break
                if tag == DT_NEEDED:
                    needed.append(text(link, value))
        elif kind == SHT_GNU_VERNEED:
            at = offset
            for _ in range(info):
                _, count, _, aux, following = struct.unpack_from(end + "HHIII", data, at)
                entry = at + aux
                for _ in range(count):
                    _, _, _, name, step = struct.unpack_from(end + "IHHII", data, entry)
                    versions.add(text(link, name))
                    entry += step
                at += following
    return needed, versions


def glibc(versions):
    """The highest GLIBC_x.y in `versions`, as a tuple, or ()."""
    return max((tuple(int(n) for n in v[6:].split(".")) for v in versions if re.fullmatch(r"GLIBC_\d+(\.\d+)*", v)), default=())


def problems(needed, versions, glibc_max=None):
    found = []
    for name in needed:
        if GRAPHICAL.search(name):
            found.append(f"links {name}, a graphical, GPU, keyring, session-bus or TLS library the headless build must not need")
        elif not ALLOWED.fullmatch(name):
            found.append(f"links {name}, which is not libc, libm or libgcc_s")
    if not any(name == "libc.so.6" for name in needed):
        found.append("does not link libc.so.6, so this is not the dynamically linked program that was built")
    if glibc_max and glibc(versions) > glibc_max:
        found.append(f"needs GLIBC_{'.'.join(map(str, glibc(versions)))}, above the {'.'.join(map(str, glibc_max))} floor")
    return found


def self_test():
    assert problems(["libgcc_s.so.1", "libm.so.6", "libc.so.6", "ld-linux-aarch64.so.1"], {"GLIBC_2.17", "GLIBC_2.39"}, (2, 39)) == []
    assert problems(["libc.so.6"], {"GLIBC_2.41"}, (2, 39)) == ["needs GLIBC_2.41, above the 2.39 floor"]
    for name in ("libX11.so.6", "libwayland-client.so.0", "libEGL.so.1", "libvulkan.so.1", "libdbus-1.so.3", "libsecret-1.so.0", "libssl.so.3"):
        assert "graphical" in problems([name, "libc.so.6"], set())[0], name
    assert "not libc" in problems(["libz.so.1", "libc.so.6"], set())[0]
    assert "does not link" in problems([], set())[0]
    assert glibc({"GLIBC_2.2.5", "GLIBC_2.34", "GCC_3.0"}) == (2, 34)
    # This interpreter is a real dynamically linked ELF program on Linux.
    if sys.platform == "linux":
        needed, versions = read(Path(sys.executable).resolve())
        assert "libc.so.6" in needed and glibc(versions) >= (2, 17), (needed, sorted(versions))
    with tempfile.NamedTemporaryFile() as other:
        other.write(b"#!/bin/sh\n")
        other.flush()
        try:
            read(other.name)
        except ValueError:
            pass
        else:
            raise AssertionError("a script was read as ELF")
    print("self-test passed")


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("programs", nargs="*", type=Path)
    parser.add_argument("--glibc-max", type=lambda text: tuple(int(n) for n in text.split(".")))
    parser.add_argument("--self-test", action="store_true")
    options = parser.parse_args()
    if options.self_test:
        self_test()
        return 0
    if not options.programs:
        parser.error("name at least one program")
    failed = False
    for program in options.programs:
        needed, versions = read(program)
        found = problems(needed, versions, options.glibc_max)
        failed |= bool(found)
        top = ".".join(map(str, glibc(versions))) or "none"
        print(f"{'FAIL' if found else 'PASS'} {program.name}: NEEDED {', '.join(needed)}; highest GLIBC_{top}")
        for problem in found:
            print(f"     {program.name} {problem}")
    return int(failed)


if __name__ == "__main__":
    sys.exit(main())
