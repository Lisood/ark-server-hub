"""Loopback-only mock validation of the test utility, no ASA or BattlEye service."""
from concurrent.futures import ThreadPoolExecutor
import importlib.util
from pathlib import Path
import socket
import zlib


spec = importlib.util.spec_from_file_location(
    "probe", Path(__file__).resolve().parents[2] / "tools/test_battleye_rcon.py")
module = importlib.util.module_from_spec(spec)
spec.loader.exec_module(module)


def packet(payload):
    data = bytes([255]) + payload
    return b"BE" + zlib.crc32(data).to_bytes(4, "little") + data


def test(case):
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as server, ThreadPoolExecutor(1) as pool:
        server.bind(("127.0.0.1", 0))
        server.settimeout(3)
        result = pool.submit(module.probe, server.getsockname()[1], "fixture")
        msg, peer = server.recvfrom(256)
        assert msg == packet(b"\x00fixture") and peer[0] == "127.0.0.1"
        server.sendto(packet(b"\0\0" if case == "reject" else b"\0\1"), peer)
        if case != "reject":
            assert server.recvfrom(256) == (packet(b"\1\0players"), peer)
            server.sendto(packet(b"\2\1benign notice"), peer)
            assert server.recvfrom(256) == (packet(b"\2\1"), peer)
            if case == "success":
                server.sendto(packet(b"\1\0\0\2\1(0 players in total)"), peer)
                server.sendto(packet(b"\1\0\0\2\0Players on server:\n"), peer)
            elif case == "unrecognized":
                server.sendto(packet(b"\1\0Unknown command"), peer)
            else:
                server.sendto(packet(b"\1\0Players on server:\n(0 players in total)") + b"bad", peer)
        try:
            result.result(timeout=5)
        except ValueError:
            assert case != "success"
        else:
            assert case == "success"
        print(case, "passed")


for case in ("success", "reject", "unrecognized", "checksum"):
    test(case)
