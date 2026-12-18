"""Verify the downloaded Windows release against its tag and audit the shipped lockfile."""

import argparse
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import zipfile

sys.path.insert(0, str(Path(__file__).resolve().parent))
import package


KEYS = package.APP / "packaging/release-keys"


def verify(folder, tag):
    for role in ("release", "backup"):
        try:
            version = package.check_assets_folder(folder, tag, key=KEYS / f"ark-server-hub-{role}.pub")
            break
        except SystemExit:
            if role == "backup":
                raise

    manifest = json.loads((folder / package.RELEASE_MANIFEST).read_bytes())
    revision = package.git(package.APP, "rev-parse", "--verify", f"refs/tags/{tag}^{{commit}}").decode().strip()
    if manifest["revision"] != revision:
        raise SystemExit("The signed revision differs from the release tag")

    for name, record in manifest["archives"].items():
        if package.archive_record(name, (folder / name).read_bytes()) != (version, revision, record["binaries"]):
            raise SystemExit(f"{name} differs from the signed manifest")
    _, source = package.archive_names(version)
    with zipfile.ZipFile(folder / source) as archive:
        lock = archive.read("ark-server-hub-source/Cargo.lock")
    if lock != package.git(package.APP, "show", f"{revision}:Cargo.lock"):
        raise SystemExit("The shipped Cargo.lock differs from the signed revision")
    print(f"Verified {tag} at {revision} with the {role} key", flush=True)
    return lock


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("folder", type=Path)
    parser.add_argument("tag")
    args = parser.parse_args()
    lock = verify(args.folder, args.tag)
    with tempfile.TemporaryDirectory() as temp:
        path = Path(temp) / "Cargo.lock"
        path.write_bytes(lock)
        sys.exit(subprocess.call(["cargo", "audit", "--deny", "unsound", "--file", str(path)]))
