"""Query the local BattlEye server's administrative roster on an empty ASA fixture.

Run inside the server network namespace with HUB_BE_RCON_PASSWORD set:
    python3 test_battleye_rcon.py --port 27991

Uses the vendor's admin protocol: https://www.battleye.com/downloads/BERConProtocol.txt
"""
import argparse
import os
import re
import socket
import struct
import time
import zlib


def send(sock, payload):
    body = b"\xff" + payload
    sock.send(b"BE" + struct.pack("<I", zlib.crc32(body)) + body)


def receive(sock, deadline):
    remaining = deadline - time.monotonic()
    if remaining <= 0:
        raise TimeoutError("BattlEye admin request timed out")
    sock.settimeout(remaining)
    packet = sock.recv(65535)
    if (len(packet) < 8 or packet[:2] != b"BE" or packet[6] != 255
            or struct.unpack_from("<I", packet, 2)[0] != zlib.crc32(packet[6:])):
        raise ValueError("Invalid BattlEye admin packet or checksum")
    return packet[7:]


def query(sock, request):
    # Each retry has a deadline even if unsolicited server messages arrive.
    parts = {}
    expected_count = None
    for _ in range(3):
        send(sock, request)
        deadline = time.monotonic() + 3
        while True:
            try:
                reply = receive(sock, deadline)
            except TimeoutError:
                break
            if reply.startswith(b"\x02") and len(reply) >= 2:
                send(sock, reply[:2])
                continue
            if request[0] == 0 and reply.startswith(b"\x00"):
                if reply != b"\x00\x01":
                    raise ValueError("BattlEye admin login rejected")
                return b""
            if request[0] == 1 and reply.startswith(request[:2]):
                data = reply[2:]
                if not data.startswith(b"\x00"):
                    return data
                if len(data) < 3 or not 0 <= data[2] < data[1]:
                    raise ValueError("Invalid BattlEye admin response fragment")
                if expected_count is not None and expected_count != data[1]:
                    raise ValueError("Inconsistent BattlEye admin response fragment count")
                expected_count = data[1]
                parts[data[2]] = data[3:]
                if len(parts) == expected_count:
                    return b"".join(parts[i] for i in range(expected_count))
    raise TimeoutError("No BattlEye admin response before deadline")


def probe(port, password):
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sock:
        sock.connect(("127.0.0.1", port))
        try:
            query(sock, b"\x00" + password.encode("ascii"))
        except TimeoutError as exc:
            raise TimeoutError("BattlEye admin login received no reply") from exc
        try:
            roster = query(sock, b"\x01\x00players").decode("ascii", errors="replace")
        except TimeoutError as exc:
            raise TimeoutError("BattlEye authenticated the admin but the roster query timed out") from exc
    count = re.search(r"\((\d+) players? in total\)", roster, re.IGNORECASE)
    if not count or "players on server" not in roster.lower():
        raise ValueError("Authenticated but did not receive a recognizable BattlEye roster")
    if int(count.group(1)) != 0:
        raise ValueError("Expected an empty disposable server")
    print("BattlEye admin login succeeded and returned a roster of zero players")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--port", required=True, type=int)
    parser.add_argument("--config", help="read RConPassword from the disposable server configuration")
    args = parser.parse_args()
    password = os.environ.get("HUB_BE_RCON_PASSWORD")
    if args.config:
        with open(args.config, encoding="utf-8-sig") as source:
            fields = [line.strip().split(maxsplit=1) for line in source]
        password = next((f[1] for f in fields if len(f) == 2 and f[0].lower() == "rconpassword"), None)
    if not password or not password.isascii() or not 0 < args.port < 65536:
        parser.error("Set HUB_BE_RCON_PASSWORD to an ASCII secret and supply a valid UDP port")
    try:
        probe(args.port, password)
    except (OSError, ValueError) as exc:
        parser.exit(1, f"BattlEye admin probe failed: {exc}\n")
