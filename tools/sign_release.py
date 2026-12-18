"""Prepare signed GitHub releases on the publisher's Windows account. No private key leaves DPAPI on disk."""
import argparse
import base64
import json
import os
from pathlib import Path
import secrets
import subprocess
import sys
import zipfile

from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey
import pywintypes
import win32crypt

sys.path.insert(0, str(Path(__file__).resolve().parent))
import package
import release_docs

PUBLIC = package.APP / "packaging" / "release-keys"
PRIVATE = Path(os.environ["LOCALAPPDATA"]) / "ArkServerHubSigning"
ROLES = ("release", "backup")
REPO = "Lisood/ark-server-hub"


def public_path(role):
    return PUBLIC / f"ark-server-hub-{role}.pub"


def private_path(role):
    return PRIVATE / f"ark-server-hub-{role}.dpapi"


def public_text(key_id, key):
    data = b"Ed" + key_id + key.public_key().public_bytes_raw()
    return f"untrusted comment: minisign public key {key_id[::-1].hex().upper()}\n{base64.b64encode(data).decode()}\n"


def load(role):
    # CRYPTPROTECT_UI_FORBIDDEN, with DPAPI's default current-user scope.
    _, data = win32crypt.CryptUnprotectData(private_path(role).read_bytes(), None, None, None, 1)
    key_id, key = data[:8], Ed25519PrivateKey.from_private_bytes(data[8:])
    if public_text(key_id, key) != public_path(role).read_text("ascii"):
        raise SystemExit(f"The protected {role} key doesn't match {public_path(role)}")
    return key_id, key


def initialize():
    if PRIVATE.resolve().is_relative_to(package.APP.resolve()):
        raise SystemExit("The signing folder must be outside the checkout")
    for role in ROLES:
        for path in (private_path(role), public_path(role)):
            if path.exists():
                raise SystemExit(f"Refusing to replace {path}")
    PRIVATE.mkdir(parents=True, exist_ok=True)
    for role in ROLES:
        key_id, key = secrets.token_bytes(8), Ed25519PrivateKey.generate()
        protected = win32crypt.CryptProtectData(key_id + key.private_bytes_raw(), f"Ark Server Hub {role}", None, None, None, 1)
        with private_path(role).open("xb") as f:
            f.write(protected)
        with public_path(role).open("x", encoding="ascii", newline="\n") as f:
            f.write(public_text(key_id, key))
        load(role)
        print(f"Created {public_path(role)} and {private_path(role)}")


def signature(role, sums, comment):
    # The legacy minisign format consumed by the Hub. All signing uses OpenSSL's Ed25519 implementation.
    key_id, key = load(role)
    signed = key.sign(sums)
    blob = base64.b64encode(b"Ed" + key_id + signed).decode()
    binding = base64.b64encode(key.sign(signed + comment.encode())).decode()
    return f"untrusted comment: Ark Server Hub {role}\n{blob}\ntrusted comment: {comment}\n{binding}\n".encode()


def check_keys():
    import minisign_lite
    for role in ROLES:
        challenge = secrets.token_bytes(32)
        test = signature(role, challenge, "local key check")
        minisign_lite.verify_text(public_path(role).read_text("ascii"), challenge, test.decode())
        print(f"Verified {role} key {load(role)[0][::-1].hex().upper()}")


def archive_notes(archive, version):
    return release_docs.check(lambda name: archive.read("ark-server-hub-source/" + name), version)


def prepare(folder, lanes, role):
    # Only sign what the normal packager has assembled, including its revision and archive checks.
    package.release(folder, lanes)
    manifest = json.loads((folder / package.RELEASE_MANIFEST).read_bytes())
    version, revision = manifest["version"], manifest["revision"]
    if revision != package.git(package.APP, "rev-parse", "HEAD").decode().strip():
        raise SystemExit("The release isn't from this checkout's HEAD. Rebuild it first.")
    program, source = package.archive_names(version)
    if not (folder / program).is_file() or not (folder / source).is_file():
        raise SystemExit("Include both Windows archives for a GitHub release")
    with zipfile.ZipFile(folder / source) as archive:
        archive_notes(archive, version)
        for name in ROLES:
            path = public_path(name)
            member = "ark-server-hub-source/packaging/release-keys/" + path.name
            if member not in archive.namelist() or archive.read(member).decode().splitlines() != path.read_text("ascii").splitlines():
                raise SystemExit(f"Rebuild with the correct {name} public key before signing")
    comment = package.TRUSTED_COMMENT.format(version=version, revision=revision)
    signed = signature(role, package.read_asset(folder / package.SUMS), comment)
    # Keep a signature off disk if the final asset set would fail publication checks.
    assets = {p.name: package.read_asset(p) for p in folder.iterdir() if p.name != ".package.lock"}
    assets[package.SIGNATURE] = signed
    package.check_release_assets("v" + version, assets, False, public_path(role).read_text("ascii"))
    del assets
    with (folder / package.SIGNATURE).open("xb") as f:
        f.write(signed)
    print(f"Verified v{version} in {folder}. Review the files before creating a draft.")


def draft(folder, role):
    version = package.check_assets_folder(folder, key=public_path(role))
    manifest = json.loads((folder / package.RELEASE_MANIFEST).read_bytes())
    tag = "v" + version
    # Refuse to put an existing tag's name on another commit's binaries.
    refs = subprocess.check_output(["git", "ls-remote", f"https://github.com/{REPO}.git", f"refs/tags/{tag}", f"refs/tags/{tag}^{{}}"], text=True)
    targets = {ref: sha for sha, ref in (line.split() for line in refs.splitlines())}
    ref = f"refs/tags/{tag}"
    if targets.get(ref + "^{}", targets.get(ref)) != manifest["revision"]:
        raise SystemExit(f"Push {tag} at the signed revision before creating its draft")
    names = [*manifest["archives"], package.RELEASE_MANIFEST, package.SUMS, package.SIGNATURE]
    with zipfile.ZipFile(folder / package.archive_names(version)[1]) as archive:
        notes = archive_notes(archive, version)
    notes += f"\n\n[Install or upgrade on Windows](https://github.com/{REPO}/blob/{tag}/README.md#install-or-upgrade-on-windows)\n"
    command = ["gh", "release", "create", tag, "--repo", REPO, "--verify-tag", "--draft", "--notes-file", "-",
               "--title", f"Ark Server Hub {tag}"]
    if "-" in version.partition("+")[0]:
        command.append("--prerelease")
    subprocess.run([*command, *(str((folder / name).resolve()) for name in names)], input=notes.encode("utf-8"), check=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(required=True, dest="action")
    commands.add_parser("init", help="Generate a new pair of signing keys once")
    commands.add_parser("check-keys", help="Test both protected keys without signing a release")
    for action in ("prepare", "draft"):
        cmd = commands.add_parser(action)
        cmd.add_argument("folder", type=Path)
        cmd.add_argument("--key", choices=ROLES, default="release")
        if action == "prepare":
            cmd.add_argument("--lane", type=Path, action="append", help="Repeat for other platforms. Defaults to dist.")
    args = parser.parse_args()
    if args.action == "init":
        initialize()
    elif args.action == "check-keys":
        check_keys()
    elif args.action == "prepare":
        prepare(args.folder, args.lane or [package.APP / "dist"], args.key)
    else:
        draft(args.folder, args.key)


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, subprocess.CalledProcessError, pywintypes.error) as error:
        raise SystemExit(f"Release operation failed: {error}") from error
