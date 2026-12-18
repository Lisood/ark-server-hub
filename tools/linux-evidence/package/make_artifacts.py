"""Turn build.sh's lanes into the folders the install group's release-* cases read, signed with a test key
(fixture-only: a release is signed offline with minisign). Usage:

    python3 -I tools/linux-evidence/package/make_artifacts.py BUILT OUT SECRET_KEY CHECKOUT
    python3 -I tools/test_linux_platform.py 'release-*' --artifacts OUT

BUILT/base and BUILT/new hold each lane's tar.gz, SHA256SUMS-linux-*.txt and REVISION. SECRET_KEY is an unencrypted
minisign secret key (tools/minisign_lite.py keygen) whose public key the new build's ark-server-hubctl embeds. OUT gets:
  base/, new/        the archives, SHA256SUMS.txt and its signature (trusted comment names version and revision)
  bad/               new's headless archive one patch higher, with a daemon that exits 67, re-packed and signed
  refused/<kind>/    truncated, corrupt, unsigned, wrong-key, stale, wrong-arch: each a download that must fail
  release-key.pub    the test public key, for the preceding build's archive, which predates release-key.pub
"""
import gzip
import hashlib
import io
import json
import pathlib
import shutil
import sys
import tarfile

built, out, secret_path, worktree = map(pathlib.Path, sys.argv[1:5])
sys.path.insert(0, str(worktree / "tools"))
import minisign_lite as ms  # noqa: E402

secret = secret_path.read_text()
COMMENT = "ark-server-hub-release version:{v} revision:{r}"


def version_of(name):
    return name.removeprefix("ark-server-hub-").split("-linux-")[0]


def sums(folder, names):
    text = "".join(f"{hashlib.sha256((folder / n).read_bytes()).hexdigest()}  {n}\n" for n in sorted(names))
    (folder / "SHA256SUMS.txt").write_text(text)


def sign(folder, version, revision, key=None):
    data = (folder / "SHA256SUMS.txt").read_bytes()
    (folder / "SHA256SUMS.txt.minisig").write_text(ms.signature_text(key or secret, data, COMMENT.format(v=version, r=revision)))


def lane(which):
    folder = out / which
    folder.mkdir(parents=True)
    names = []
    for path in sorted((built / which).glob("*.tar.gz")):
        shutil.copy2(path, folder / path.name)
        names.append(path.name)
    revision = (built / which / "REVISION").read_text().strip()
    sums(folder, names)
    sign(folder, version_of(names[0]), revision)
    return folder, names, revision


def repack(source, name, change):
    """The archive at SOURCE as NAME (its top folder renamed), with change(files) applied and FILES.sha256 redone."""
    files = {}
    with tarfile.open(source) as tar:
        for member in tar.getmembers():
            files[member.name.split("/", 1)[1]] = (tar.extractfile(member).read(), member.mode, member.mtime)
    change(files)
    files.pop("FILES.sha256")
    listed = "".join(f"{hashlib.sha256(d).hexdigest()}  {n}\n" for n, (d, _, _) in sorted(files.items()))
    mtime = next(iter(files.values()))[2]
    files["FILES.sha256"] = (listed.encode(), 0o644, mtime)
    top = name.removesuffix(".tar.gz")
    raw = io.BytesIO()
    with gzip.GzipFile(filename="", mode="wb", fileobj=raw, mtime=0) as packed, tarfile.open(fileobj=packed, mode="w", format=tarfile.USTAR_FORMAT) as tar:
        for member, (data, mode, mtime) in sorted(files.items()):
            info = tarfile.TarInfo(f"{top}/{member}")
            info.size, info.mode, info.mtime, info.uname, info.gname = len(data), mode, mtime, "root", "root"
            tar.addfile(info, io.BytesIO(data))
    return raw.getvalue()


out.mkdir(parents=True)
shutil.copy2(worktree / "packaging/release-keys/ark-server-hub-TEST-ONLY.pub", out / "release-key.pub")
base, base_names, _ = lane("base")
new, new_names, new_revision = lane("new")
headless = next(n for n in new_names if n.endswith("-headless.tar.gz"))
version = version_of(headless)

# A build whose daemon refuses to start, as one that can't migrate the settings would.
major, minor, patch = version.split(".")
bad_version = f"{major}.{minor}.{int(patch) + 1}"
bad_name = headless.replace(version, bad_version)
(out / "bad").mkdir()


def refuse_to_start(files):
    files["ark-server-hubd"] = (b"#!/bin/sh\necho 'Ark Server Hub daemon: the settings need a migration this build refuses' >&2\nexit 67\n", 0o755, files["VERSION"][2])
    files["VERSION"] = (f"{bad_version}\n".encode(), 0o644, files["VERSION"][2])
    manifest = json.loads(files["MANIFEST.json"][0])
    manifest.update(version=bad_version, package=bad_name)
    files["MANIFEST.json"] = ((json.dumps(manifest, indent=2) + "\n").encode(), 0o644, files["VERSION"][2])


(out / "bad" / bad_name).write_bytes(repack(new / headless, bad_name, refuse_to_start))
sums(out / "bad", [bad_name])
sign(out / "bad", bad_version, new_revision)

# Downloads that must be refused, each in a folder of its own as a download would be.
data = (new / headless).read_bytes()
other_key, _ = ms.keygen()
arch = headless.split("-linux-")[1].split("-")[0]
wrong_arch = headless.replace(f"-linux-{arch}-", "-linux-x86_64-" if arch != "x86_64" else "-linux-aarch64-")
cases = {
    "truncated": (headless, data[: len(data) // 2], "listed-good"),
    "corrupt": (headless, data[:4096] + bytes([data[4096] ^ 1]) + data[4097:], "listed-good"),
    "unsigned": (headless, data, "no-signature"),
    "wrong-key": (headless, data, "other-key"),
    "stale": (headless, data, "older-version"),
    "wrong-arch": (wrong_arch, data, "listed-self"),
}
for kind, (name, body, how) in cases.items():
    folder = out / "refused" / kind
    folder.mkdir(parents=True)
    (folder / name).write_bytes(body)
    if how == "listed-good":
        (folder / "SHA256SUMS.txt").write_text(f"{hashlib.sha256(data).hexdigest()}  {name}\n")
    else:
        sums(folder, [name])
    if how != "no-signature":
        sign(folder, version_of(base_names[0]) if how == "older-version" else version, new_revision, other_key if how == "other-key" else None)
print("\n".join(sorted(str(p.relative_to(out)) for p in out.rglob("*") if p.is_file())))
