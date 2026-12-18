# ArkAPI startup recovery and release plan

Implemented for local Windows hosts. Baseline reviewed on 13 December 2026 at `45a32e8`. Existing profiles keep their API preference and default to no automatic bypass. A copied profile keeps the API preference and requires its own opt-in.

## Operator decision

A server that depends on permission, economy, protection or cluster plugins can be unsafe to play on without them. Only an administrator who accepts that risk should allow a bypass.

| Need | Action on Server plugins | Lifetime |
| --- | --- | --- |
| Keep plugins required | Leave **Use ArkAPI on normal starts** on and automatic bypass off | Default for existing API users |
| Disable the API for the outage | Stop the profile, confirm its game and loader exited, clear **Use ArkAPI on normal starts**, then start | Stays off until restored |
| Try a single direct start | Stop the profile, select **Start once without ArkAPI**, then confirm its name | One launch, no saved preference change |
| Recover unattended | Enable **Automatically retry once without ArkAPI** | Per profile, off by default |

Direct launch applies to the EXE loader. A local `Win64/Version.dll` can also load the API on direct startup. Both bypass actions require that file to be absent. Neither action renames or removes DLLs, plugins, settings or caches. Never substitute offsets from a different build. Ordinary game mods and launch options still apply.

## What the evidence establishes

- [AsaApi 2.11](https://github.com/ArkServerApi/AsaApi/releases/tag/2.11) [checks the executable hash and both cache files](https://github.com/ArkServerApi/AsaApi/blob/2.11/AsaApi/Core/Private/Ark/ArkBaseApi.cpp#L148-L177). [Cache acquisition](https://github.com/ArkServerApi/AsaApi/blob/2.11/AsaApi/Core/Private/Ark/ArkBaseApi.cpp#L265-L521) permits a verified local cache after three failed refresh rounds. Without a usable cache it can wait indefinitely, sleeping 30–60 seconds between rounds. Disabling downloads still waits when the cache is missing. An unavailable or invalid archive does not identify the cause or prove a global outage.
- The [EXE loader](https://github.com/ArkServerApi/AsaApiLoader/blob/main/AsaApiLoader/AsaApiLoader.cpp#L55-L75) creates a suspended game before API initialization. A visible game process cannot establish readiness. The [alternative loader](https://github.com/ArkServerApi/AsaApiLoader/releases/tag/v1.0) explains the DLL exception. [API logs](https://github.com/ArkServerApi/AsaApi/blob/2.11/AsaApi/Core/Private/Logger.cpp#L23-L41) normally identify the game PID but can use a static path.
- A running game process alone cannot establish readiness. Normal adoption can mark an existing game running with an empty log or RCON disabled. An adopted run cannot arm recovery.
- A GitHub release lookup can retain a version alongside an error. This previously allowed a scheduled shutdown before the manager had the ZIP. A normal API launch does not require that GitHub download.

## Implementation and rollout

### 1. Protect running servers

[Release preparation](src/steam.rs) rejects stale metadata, limits download size, checks the published digest when supplied and validates archive paths, CRCs, size and required files. [The API updater](src/engine/api.rs) prepares a ZIP before requesting a countdown. It binds that ZIP to one shutdown request. It requires the current profile, folder, run generation, known loader mode, update settings, version and availability of the shared install. It rechecks the prepared digest before shutdown and installation, and rechecks consent and cancellation after hashing. Installation uses the existing exclusive hold, rollback and repair protection. There is no second download after shutdown.

### 2. Offer a deliberate manual override

[The local screen](src/ui/launch_options.rs) asks for confirmation tied to the profile, folder and run. The action requires a stopped server. [The start path](src/engine/start.rs) preserves preparation, interrupted API install recovery, identity, file claims, port checks, cancellation and normal game arguments. The executable changes only on a launch copy. Conflicting queued work and pending automatic game updates block the action. Finish that work first, then confirm again.

[The sealed launch record](src/launch.rs) stores the selected mode across loader handoff. Older records still supply arguments. Unknown modes and direct starts cannot authorize an automatic API update shutdown. The UI shows the bypass while starting and running. Ordinary start, remote, CLI and bulk requests retain their saved selection. No remote override or restart-in-place action was added.

### 3. Detect an attributable failure

[The detector](src/engine/api_recovery.rs) reads up to 256 KiB from one new default game-PID log in a directory with at most 512 entries. It checks file creation time and continuity, the 2.11 header, structured API records and the same 64-digit executable hash. Static paths, ambiguous, rotated, unsupported or untraceable logs require manual investigation.

Each round needs a fresh check, a missing verified local cache, a download attempt and the matching archive retry warning. The detector requires at least three completed rounds and a new retry at least five minutes after the first observed failure. It polls at five-second intervals and parses changed log contents outside the UI locks. After an unreadable log or a gap over 15 seconds it needs another observation and a fresh retry. It rejects progress, incomplete attempts, usable caches and core success. The normal startup timeout remains independent and can retry a normal launch first. The detector never uses a CDN probe as evidence.

### Separate download diagnostics

[ArkAPI CDN health](src/engine/api_health.rs) checks the installed Windows executable and its ArkAPI 2.11 cache. It reads the configured mirror order, skips unrecognized hosts, forbids redirects and validates the two serialized maps. A background check samples ZIP headers. A manual check, a first check without a local cache or a recovery check also verifies a full archive, with bounded sizes, CRCs and no extraction. Results are shared by executable digest and mirror list. The Hub retries outages after one minute and healthy checks after five minutes. Notification and display are the only consumers. An older executable cannot establish readiness for a newer Steam build.

### 4. Allow a single unattended attempt

A direct retry needs explicit consent, a Hub-owned starting run, the exact game process and its live parent loader, no game progress, no conflicting work, no shared install and no armed one-use game flags. The supervisor claims the attempt with an atomic file next to the launch record before requesting a stop. It checks the evidence again at the stop and rechecks consent and the captured process under the stop lock. It never terminates by name. A refused stop, changed evidence or uncertain exit prevents a direct launch.

[The stop worker](src/engine/stop.rs) waits for the original game to exit. The loader handle and the install must be clear before a new game starts. If the stop cannot be reserved, the Hub releases its claim. After reservation the claim persists across application restarts, blocking unattended replay on a failed start. A subsequent Hub-owned launch reaching Running clears the claim even if the operator has since disabled recovery. If startup fails, investigate and start manually. A bypassed run never gets an API-triggered recycle or the startup timeout's normal retry. A normal later start follows the saved API setting.

## Release checks

Keep production profiles out of tests. Use controllable clocks, synthetic logs and disposable Windows processes first. Before production rollout run the following acceptance checks with a disposable ASA install using separate ports, saves, settings and no production cluster access.

| Scenario | Required result |
| --- | --- |
| Old configuration, API off, API required, automatic option off | Same executable and arguments as baseline, no unsolicited bypass. Advisory mirror checks for ArkAPI 2.11 run independently of fallback consent. |
| Cold cache then success, valid cache with failed refresh, slow map, single mirror failure, late success at deadline | Zero stops or bypasses by the new detector |
| Repeated matching failure with opt-in, then direct start fails | At most one fallback launch, no loop, one actionable failure notice |
| Stale or rotated log, PID reuse, adopted run, missing evidence, DLL loader, unrelated crash | No automatic stop or bypass |
| Stop or cancellation at each boundary, delayed child, failed termination, shared folder, profile reorder, concurrent bulk or scheduled update | No duplicate game, wrong process termination, lost waiter or launch after cancellation |
| Manager reopens mid-recovery or during direct run, flags already consumed, stale API worker completes | No replay, no updater restart, correct status or explicit unknown state |
| GitHub offline, rate-limited, invalid ZIP, wrong digest, changed asset, lock or partial swap | No shutdown for preparation failure, rollback or repair hold after install failure |
| Successful recovery | Normal next start loads API, plugins and game verified separately, settings unchanged |

Run the [isolated Windows suite](CONTRIBUTING.md#test-a-change) and repository CI on each change. Before enabling automation, reproduce missing and valid cache cases with a controlled unavailable endpoint in a disposable copy, then restore access and verify recovery. Check actual process counts, logs, RCON where enabled, save integrity and plugin behaviour. Test reattachment and cancellation during the stall. Qualify Linux separately before enabling it. Update Help and release notes. Any unexpected stop, duplicate process, changed saved setting or unverified ownership blocks rollout.

Rollback by disabling automatic recovery and cancelling unclaimed work. Keep manual controls independent. Never restart a running bypass as part of rollback. Restore the saved API choice on the next normal start.

## Verification record

The isolated Windows baseline on Rust 1.96.1 passed 2,755 tests with 16 ignored. After the interface review, 2,770 passed, none failed and the same 16 remained ignored. The regression command is `cargo test --locked --config .github/ci.toml --no-fail-fast`. An earlier run exposed a missing update error notice, which was restored. A legacy backup test had a loopback connection reset once and passed on the full rerun without changes to the backup service.

Coverage includes consent defaults and copied profiles, one-time launch selection, refusal when a DLL loader is present, update ownership, changed ZIP contents, stale versions, malformed or delayed retry evidence, late readiness and cancellation. Headless GUI checks exercise a 380-pixel page, confirmation and cancellation, disabled actions, paused recovery, missing files and idle redraws. The Windows process test uses a disposable parent, a loopback ping child and a short-lived replacement program. The log records and elapsed five-minute interval are simulated.

The published [AsaApi 2.11 release](https://github.com/ArkServerApi/AsaApi/releases/tag/2.11) ZIP matched GitHub's SHA-256 and contained both required paths. Seven historical 2.11 logs from 9–10 November 2026 reached core API success. One began without a matching cache. These logs cannot establish the current CDN status. No production servers or profiles were changed. Live ASA startup, plugin behaviour and outage recovery still need the disposable game test above.
