"""Refresh the README from reviewed release notes. Without --write, only check."""
import argparse
from pathlib import Path
import re
import tomllib

ROOT = Path(__file__).resolve().parents[1]
START = "<!-- release -->"
END = "<!-- /release -->"


def render(readme, changelog, version):
    sections = re.split(r"^## (.+)$", changelog, flags=re.MULTILINE)
    tag = "v" + version
    if sections[1:2] != [tag] or sections[1::2].count(tag) != 1:
        raise SystemExit(f"Start CHANGELOG.md with exactly one '## {tag}' entry")
    notes = sections[2].strip()
    if not notes or START in notes or END in notes:
        raise SystemExit(f"Write release notes for {tag} in CHANGELOG.md")
    if readme.count(START) != 1 or readme.count(END) != 1 or readme.index(END) < readme.index(START):
        raise SystemExit("Expected one pair of ordered release markers in README.md")
    block = f"{START}\n## Changes in {tag}\n\n{notes}\n{END}"
    return readme.partition(START)[0] + block + readme.partition(END)[2], notes


def check(read, version=None, write=False):
    """Read bytes from the working tree, a Git revision or the source archive."""
    def document(name):
        try:
            return read(name).decode("utf-8").replace("\r\n", "\n")
        except (KeyError, FileNotFoundError):
            raise SystemExit(f"Missing release document: {name}") from None

    cargo = tomllib.loads(document("Cargo.toml"))["package"]["version"]
    if version is not None and version != cargo:
        raise SystemExit("Cargo version differs from release manifest")
    readme = document("README.md")
    document("GUIDE.md")
    updated, notes = render(readme, document("CHANGELOG.md"), cargo)
    if updated != readme:
        if not write:
            raise SystemExit("Stale README.md. Run python -I tools/release_docs.py --write and commit the result.")
        (ROOT / "README.md").write_text(updated, encoding="utf-8", newline="\n")
    return notes


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--write", action="store_true", help="refresh the marked section of README.md")
    args = parser.parse_args()
    check(lambda name: (ROOT / name).read_bytes(), write=args.write)
    print("README and release notes match Cargo.toml.")
