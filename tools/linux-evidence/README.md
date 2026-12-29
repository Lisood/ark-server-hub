# Linux compatibility evidence scripts

These scripts exercise Linux test fixtures. Run them only in disposable environments with synthetic
profiles. Keep raw output outside Git. Review screenshots, logs, JSON and terminal output for hostnames,
addresses, account names, player identifiers, private paths and credentials before sharing any results.

## Historical compatibility scripts

The original scripts came from `app/target/linux-compat/`. The original results in
`wt/linux/evidence/pre-port/` are separate from this repository. The table maps those old paths to this tree.

| Original path | Path here |
| --- | --- |
| `plot_asa_usage.py`, `selftest_be_admin.py` | Same filenames |
| `arm64-check/live_roster.py` | `arm64-check/live_roster.py` |
| `headless-20261124161841/verify-environment.sh` | `headless/verify-environment.sh` |
| `interrupted-steamcmd-1795536510488/interruption.py` | `interrupted-steamcmd/interruption.py` |
| `plugin-qualification/{be_observe,diagnostic,plugin_probe,qualify,stage_be_admin}.py` | Same folder and filenames |
| `steamcmd-20261125-015659/verify_install.py` | `steamcmd/verify_install.py` |
| `plan-review-20261125/proton-draft/` | `plan-review/proton-draft/`, containing `test_proton_runner.py`, `proton-probe/probe.rs`, and the draft scripts below |

The draft's `scripts/` contains `args.py`, `base.sh`, `deb.sh`, `lease.py`, `lib.sh`, `look.sh`, `patch.py`, `patch2.py`, `patch3.py`, `probe.rs`, `run.py`, `setup.sh`, `st.sh`, `t1.sh` through `t3.sh`, `t4.py`, `t5.sh` through `t15.sh`, `t9.py`, `u0.sh` through `u7.sh`, and `ul.sh`. The `plugin-qualification/battleye/` and `plugin-qualification/logs/` directories contained only results.

`arm64-check/live_roster.py` still references `target/linux-compat/validated-server`. The plotting script reads its CSV from its own directory, and `plugin-qualification/qualify.py` writes evidence beside itself. The SteamCMD and plugin scripts assume their original container paths. The Proton drafts assume their original container layout, including paths under `/w`, `/probe`, `/home/steam`, and `/tmp`, and some expect a compiled probe in `scripts/out/`.

## Headless product contract (PR 4)

From the repository root on Linux, set `CARGO_TARGET_DIR` explicitly so Cargo and the script look in the
same directory. Run the reader self-test and the headless contract with the following commands.

```sh
python3 -I tools/linux-evidence/headless/elf_needed.py --self-test
CARGO_TARGET_DIR="$PWD/target/current" bash tools/linux-evidence/headless/contract.sh --release
```

The script builds `ark-server-hubd` and `ark-server-hubctl`, checks that the ELF dependencies are limited to
libc, libm and libgcc_s, and runs both without a desktop environment. It checks `--version`, starts a temporary
daemon, checks `version`, `capabilities`, `status` and `identity` over its socket, then verifies shutdown.

## Desktop fixtures

In a disposable Linux development container with the `dev` account, run
`bash tools/linux-evidence/desktop/capture.sh OUT_DIR` as root for Xvfb and headless Weston.
The companion `desktop/capture-pages.sh` takes a `SHOTS` list of click coordinates for Xvfb and changes
the container's `/etc/hosts` to block public address lookups. Both scripts install system packages.
Keep captures, logs and version records outside the checkout. Only publish reviewed examples made with fictional data.

## Package, upgrade and rollback (PR 7)

Use disposable Linux storage on the target architecture. **The build script deletes the entire `WORK`
directory before cloning.** Give it a dedicated, empty path separate from the repository and both output
folders. It creates local commits in the clones, including a candidate version bump. It assumes the bump
and the copied base packaging files both produce changes. These builds are for installer tests only.

```sh
bash tools/linux-evidence/package/build.sh REPO NEW_COMMIT BASE_COMMIT BUILT WORK
python3 -I tools/linux-evidence/package/make_artifacts.py BUILT OUT TEST_SECRET_KEY CHECKOUT
python3 -I tools/test_linux_platform.py 'release-*' --artifacts OUT
```

Replace each uppercase argument with its value. `CHECKOUT` contains the candidate's tools. `TEST_SECRET_KEY`
is a private file matching the test public key embedded in the CLI. Keep it outside the repository and output
folders. Never supply a production key. The test covers installation, reboot, upgrade, six invalid downloads,
a daemon startup failure, rollback and uninstall. The checked-in service unit already sets
`RestrictSUIDSGID=no`, so the historical `--until-n0` workaround is unnecessary for that unit.
Container results cannot qualify a native release.

The [install workflow](../../.github/workflows/linux-install.yml) runs the same scripts with a throwaway key on
GitHub's Ubuntu 24.04 and 26.04 machines, by hand, weekly and on installer changes. `tools/linux-platform/native.py`
adds `doctor`, the AppArmor sandbox and a check for files left after uninstall. It covers no reboot and no real game.
