"""Smoke-test ark-server-hubctl MCP over real stdio with the hub closed, on Windows or Linux. Run with python -I."""
import argparse
import json
import os
import pathlib
import queue
import subprocess
import tempfile
import threading


MODERN = "2026-07-28"
META = {
    "io.modelcontextprotocol/protocolVersion": MODERN,
    "io.modelcontextprotocol/clientCapabilities": {},
}


def resolve_exe(release, explicit=None):
    if explicit:
        return pathlib.Path(explicit)
    profile = "release" if release else "debug"
    binary = "ark-server-hubctl.exe" if os.name == "nt" else "ark-server-hubctl"
    target_dir = os.environ.get("CARGO_TARGET_DIR")
    if target_dir:
        candidate = pathlib.Path(target_dir) / profile / binary
        if candidate.is_file():
            return candidate
    return pathlib.Path(__file__).resolve().parent.parent / "target" / "current" / profile / binary


def smoke(exe):
    env = os.environ.copy()
    runtime_dir = tempfile.TemporaryDirectory(prefix="ark-hub-mcp-smoke-") if os.name != "nt" else None
    try:
        if runtime_dir is not None:
            os.chmod(runtime_dir.name, 0o700)
            env["RUNTIME_DIRECTORY"] = runtime_dir.name

        config_out = subprocess.check_output([exe, "mcp", "config", "claude-desktop"], env=env, encoding="utf-8")
        config = json.loads(config_out)
        server_cfg = config["mcpServers"]["ark-server-hub"]
        assert server_cfg["args"] == ["mcp"], config
        assert pathlib.Path(server_cfg["command"]).name == pathlib.Path(exe).name, config

        with subprocess.Popen(
            [exe, "mcp"],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            env=env,
            encoding="utf-8",
        ) as proc:
            lines = queue.Queue()

            def read():
                for line in proc.stdout:
                    lines.put(line)
                lines.put(None)

            reader = threading.Thread(target=read)
            reader.start()

            def send(method, params, request_id=None):
                message = {"jsonrpc": "2.0", "method": method, "params": params}
                if request_id is not None:
                    message["id"] = request_id
                proc.stdin.write(json.dumps(message) + "\n")
                proc.stdin.flush()
                if request_id is None:
                    return None
                try:
                    line = lines.get(timeout=15)
                except queue.Empty as error:
                    raise AssertionError(f"No reply to {method}") from error
                assert line and line.endswith("\n"), f"Invalid reply to {method}: {line!r}"
                reply = json.loads(line)
                assert reply["jsonrpc"] == "2.0" and reply["id"] == request_id, reply
                return reply["result"]

            try:
                legacy = send("initialize", {
                    "protocolVersion": "2025-11-25", "capabilities": {},
                    "clientInfo": {"name": "Smoke test", "version": "1"},
                }, 1)
                assert legacy["protocolVersion"] == "2025-11-25", legacy
                send("notifications/initialized", {})
                assert send("ping", {}, 2) == {}
                legacy_tools = send("tools/list", {}, 3)
                assert "resultType" not in legacy_tools, legacy_tools
                assert any(tool["name"] == "list_servers" for tool in legacy_tools["tools"])
                for tool in legacy_tools["tools"]:
                    # The Claude API refuses tools whose input schema combines schemas at the top level.
                    combined = {"oneOf", "anyOf", "allOf", "not", "if", "then", "else"} & tool["inputSchema"].keys()
                    assert not combined, (tool["name"], combined)

                discover = send("server/discover", {"_meta": META}, 4)
                assert MODERN in discover["supportedVersions"], discover
                assert discover["resultType"] == "complete" and discover["cacheScope"] == "private", discover
                modern_tools = send("tools/list", {"_meta": META}, 5)
                assert modern_tools["resultType"] == "complete" and modern_tools["ttlMs"] == 0, modern_tools
                assert modern_tools["tools"] == legacy_tools["tools"]
                result = send("tools/call", {"_meta": META, "name": "list_servers"}, 6)
                assert result["isError"] is True and result["structuredContent"]["error"] == "hub_not_running", result
                assert "Ark Server Hub isn't running" in result["content"][0]["text"], result
                if os.name != "nt":
                    assert "systemctl start ark-server-hub" in result["content"][0]["text"], result
                result = send("tools/call", {"_meta": META, "name": "wipe_world", "arguments": {"id": "s", "confirm": "x"}}, 7)
                assert result["isError"] is True and result["structuredContent"]["error"] == "invalid_arguments", result

                proc.stdin.close()
                assert proc.wait(timeout=5) == 0
                assert lines.get(timeout=5) is None, "Unexpected extra output from ark-server-hubctl"
            finally:
                if proc.poll() is None:
                    proc.kill()
                    proc.wait(timeout=5)
                reader.join(timeout=5)
    finally:
        if runtime_dir is not None:
            runtime_dir.cleanup()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--release", action="store_true", help="test the release binary")
    parser.add_argument("--exe", help="explicit path to ark-server-hubctl executable")
    args = parser.parse_args()
    exe = resolve_exe(args.release, args.exe)
    if not exe.is_file():
        raise SystemExit(f"{exe} is missing. Build ark-server-hubctl before running the smoke test.")
    smoke(exe)
    print("MCP stdio smoke test passed")


if __name__ == "__main__":
    main()
