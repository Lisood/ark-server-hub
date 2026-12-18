# Performance harness

Measures the budgets in `budgets.toml` against a running host. Python standard library and `rustc` only.
Use a disposable host with an empty data root on an isolated test network. The install generator overwrites
files under `perf01` through `perf11` and the Linux runner script changes ownership of the entire runners
folder. The detection test deliberately crashes and restarts the stand-ins.

The harness accepts self-signed HTTPS connections without verifying the certificate. Use only synthetic
profiles and a short-lived test key. Supply it through `ARK_HUB_TOKEN` in the harness process environment
so the key stays out of command history and process arguments. Revoke it and clear the variable after the run.

| File | What it is |
| --- | --- |
| `perf.py` | The harness. Every command prints one JSON result (`--out FILE` also saves it). `python3 tools/perf/perf.py selftest` checks it. |
| `standin.rs` | A stand-in for `ArkAscendedServer.exe`: writes the game log (startup lines, then a line every 10 s), answers RCON on `RCONPort=` from its command line, and takes harness commands (`perfjoin n`, `perfleave n`, `perfcrash`). |
| `standin-runner.sh` | Linux test hosts only: a stand-in runner generation at the pinned path, so hubd starts stand-ins through the real game unit, helper and cgroup without Proton. |

## Set up 11 stand-in profiles

```
rustc -O --edition 2021 tools/perf/standin.rs -o <scratch>/standin[.exe]
python3 tools/perf/perf.py installs --root <installs folder> --exe <scratch>/standin --count 11
```

Replace the placeholders with paths, including the `.exe` extension in both Windows commands.
Each install gets the stand-in as its game program, a Steam manifest and a GameUserSettings.ini with console
port 27101 through 27111 and a throwaway admin password.

- **Linux (hubd):** as root, `bash tools/perf/standin-runner.sh /srv/ark-server-hub <service user>`, give the
  installs to the service user, then preview each with `ark-server-hubctl import --kind install --folder <install>`.
  The preview exits with an error until you repeat the command with `--yes`. Enable the test listener,
  create an operator key over the local socket (`ark-server-hubctl key create --sets read,operate --days 1`),
  then start the 11 profiles.
- **Windows (embedded host):** start `ark-server-hub.exe --background --data-root <isolated folder>` once to make
  its settings, stop it, add the 11 installs as servers in `<root>\config.json` with the web listener on, start it
  again, then start the 11 servers through the API.

## Measure

Run each command with `python3 tools/perf/perf.py` in place of `perf.py`. Use the test listener's HTTPS URL.
For 20 clients, configure distinct test source addresses outside loopback. The host counts all loopback
addresses as one client. For example, `--sources 10.99.0.` uses addresses from 10.99.0.2 through 10.99.0.21.

| Budget | Command |
| --- | --- |
| daemon_idle_cpu, daemon_resident_memory | `perf.py idle --pid <host pid> --minutes 30` (mean cores, RSS first/max/last, 5-minute windows) |
| lan_api_server_list_p95 | `perf.py latency --url <url> --requests 1000 --runs 3` |
| supervisor_gap, crash_detection | `perf.py detect --url <url> --server <api id>=127.0.0.1:<rcon port> ...` |
| twenty_clients | `perf.py clients --url <url> --clients 20 --minutes 10 --pid <host pid> --sources <prefix>` |
| idle_remote_desktop_requests | `perf.py relay --listen <port> --to <host:port> --seconds 300`, desktop pointed at the relay |
| idle_remote_desktop_cpu | `perf.py idle --pid <desktop pid> --minutes 5 --every 5` |

`detect` measures the supervisor gap from outside: it has a stand-in write a player join or leave line to its
log and times until the server's `playerCount` changes in the API (the log is read once per supervisor pass, so
the worst of 20 random-phase samples approaches the gap). Crash detection is the time from `perfcrash` (the
stand-in aborts) until the API stops saying `Running`; the harness then starts the server again.

`relay` counts the TLS application-data records the desktop sends. TLS 1.3 sends the client's Finished as one,
so requests are about records minus new connections; the first 40 s (connecting, first read) are left out.

`backup_save_slowdown` needs a real ASA server and the soak is calendar time; neither is scripted here.
