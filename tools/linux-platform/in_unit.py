"""native.py's stand-in for the game, run by the shipped game unit and then again by bwrap inside it. Checks what the
unit hides, then prints one JSON line about the sandbox. Copied beside stub.py, whose isolation check it uses.

    in_unit.py HUB_PID SECRET RECORD BWRAP_ARGUMENT...
"""
import errno
import json
import os
import pathlib
import sys

GAMES = pathlib.Path("/srv/ark-server-hub")


def write_error():
    """The error that writing to the game folder gives, or None when it works."""
    try:
        (GAMES / "sandbox-check").write_text("")
    except OSError as error:
        return errno.errorcode[error.errno]
    (GAMES / "sandbox-check").unlink()
    return None


def in_unit(hub_pid, secret, record):
    import stub
    stub.check_isolation(hub_pid, pathlib.Path(secret))
    assert pathlib.Path(record).exists(), "the unit doesn't show the game's launch records"
    # Writable here, so the refusal inside bwrap is bwrap's.
    assert write_error() is None, write_error()


if __name__ == "__main__":
    if sys.argv[1:] == ["inside"]:
        print(json.dumps(dict(label=pathlib.Path("/proc/self/attr/current").read_text().strip(), pid=os.getpid(), write=write_error())))
    else:
        hub_pid, secret, record, *sandbox = sys.argv[1:]
        in_unit(int(hub_pid), secret, record)
        os.execv("/usr/bin/bwrap", ["bwrap", *sandbox, "/usr/bin/python3", "-B", os.path.abspath(__file__), "inside"])
