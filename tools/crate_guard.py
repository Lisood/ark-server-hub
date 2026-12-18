"""Check which crates each Linux role links, from the lockfile: python -I tools/crate_guard.py [--target TRIPLE]

Spec: "Cargo and package contracts" in LINUX_RELEASE_PLAN.md. `cargo tree -i` exits 0 whether a crate is
there or not, so this reads the whole list and also fails when a crate every role needs is missing,
which an empty or broken list would be.
"""
import argparse
import subprocess
import sys

TLS = {"wgpu", "openssl-sys", "native-tls", "aws-lc-rs"}
ROLES = {
    "desktop": ((), TLS),
    "headless": (("--no-default-features", "--features", "headless"), TLS | {"eframe", "egui", "rfd", "winit"}),
}
REQUIRED = {"rustls", "ring", "tungstenite"}


def crates(listing):
    """The crate names in `cargo tree --prefix none` output."""
    return {line.split()[0] for line in listing.splitlines() if line.strip()}


def problems(role, names):
    banned = sorted(names & ROLES[role][1])
    missing = sorted(REQUIRED - names)
    return [f"{role}: links {', '.join(banned)}"] * bool(banned) + [f"{role}: missing {', '.join(missing)}"] * bool(missing)


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--target", default="x86_64-unknown-linux-gnu")
    target = parser.parse_args().target
    found = []
    for role, (flags, _) in ROLES.items():
        command = ["cargo", "tree", "--locked", "--target", target, "-e", "normal,build", "--prefix", "none", *flags]
        done = subprocess.run(command, capture_output=True, text=True, encoding="utf-8")
        if done.returncode:
            found.append(f"{role}: {subprocess.list2cmdline(command)} failed: {done.stderr.strip()[-400:]}")
            continue
        names = crates(done.stdout)
        print(f"{role} on {target}: {len(names)} crates")
        found += problems(role, names)
    for problem in found:
        print(problem, file=sys.stderr)
    return 1 if found else 0


if __name__ == "__main__":
    sys.exit(main())
