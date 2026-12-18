"""Read/write checks for the official Permissions plugin on a disposable server."""
import json
import os
import socket
import struct
import time


def read_packet(stream):
    size = struct.unpack("<i", stream.read(4))[0]
    if not 10 <= size <= 65536:
        raise ValueError("invalid RCON reply size")
    packet = stream.read(size)
    return (*struct.unpack_from("<ii", packet), packet[8:-2].decode(errors="replace"))


def query(command):
    with socket.create_connection(("127.0.0.1", 27020), 4) as sock:
        sock.settimeout(8)
        with sock.makefile("rb") as stream:
            for request, kind, value in [(11, 3, os.environ["ASA_ADMIN_PASSWORD"]), (12, 2, command)]:
                body = struct.pack("<ii", request, kind) + value.encode() + b"\x00\x00"
                sock.sendall(struct.pack("<i", len(body)) + body)
                for _ in range(4):
                    received, mode, contents = read_packet(stream)
                    if received == -1:
                        raise ValueError("RCON rejected fixture authentication")
                    if received == request and (mode == 2 if kind == 3 else mode == 0):
                        break
                else:
                    raise ValueError("RCON reply id/type mismatch")
        return contents


if __name__ == "__main__":
    deadline = time.monotonic() + 225
    while time.monotonic() < deadline:
        try:
            roster = query("ListPlayers")
            if "no players connected" in roster.casefold():
                break
        except (OSError, EOFError, struct.error):
            pass
        time.sleep(4)
    else:
        raise RuntimeError("ASA did not answer ListPlayers within the deadline")
    group = "HubPluginCompatibilityProbe"
    results = {"ListPlayers": roster}
    print(json.dumps(["ListPlayers", roster]), flush=True)
    for command in ["Permissions.ListGroups", "Permissions.AddGroup " + group,
                    "Permissions.Grant " + group + " HubProbe.Read",
                    "Permissions.GroupPermissions " + group, "Permissions.ListGroups",
                    "Permissions.RemoveGroup " + group, "Permissions.ListGroups"]:
        reply = query(command)
        print(json.dumps([command, reply]), flush=True)
        if command.startswith("Permissions.GroupPermissions") and "HubProbe.Read" not in reply:
            raise RuntimeError("the plugin did not report the permission we granted")
        if command == "Permissions.ListGroups":
            if "Permissions.Grant " + group + " HubProbe.Read" in results:
                if (group in reply) == ("Permissions.RemoveGroup " + group in results):
                    raise RuntimeError("the plugin did not report expected group membership")
        results[command] = reply
