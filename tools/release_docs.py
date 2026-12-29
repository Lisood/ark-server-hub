"""Refresh the README from reviewed release notes. Without --write, only check."""
import argparse
from pathlib import Path
import re
import tomllib
from urllib.parse import unquote, urlsplit

ROOT = Path(__file__).resolve().parents[1]
START = "<!-- release -->"
END = "<!-- /release -->"


def heading_ids(text):
    """GitHub-style anchors for the ATX headings in the release documents."""
    used = set()
    fence = None
    for line in text.splitlines():
        if fence:
            if re.fullmatch(rf" {{0,3}}{fence[0]}{{{len(fence)},}} *", line):
                fence = None
            continue
        if opening := re.match(r"^ {0,3}(\x60{3,}|~{3,})", line):
            fence = opening[1]
            continue
        heading = re.match(r"^ {0,3}#{1,6} +(.+)$", line)
        if not heading:
            continue
        title = heading[1]
        base = re.sub(r"[^\w -]", "", title.strip().lower()).replace(" ", "-")
        slug, n = base, 0
        while slug in used:
            n += 1
            slug = f"{base}-{n}"
        used.add(slug)
    return used


def check_links(notes, document, tag, previous):
    repo = "/Lisood/ark-server-hub/"
    links = re.findall(r"\]\(([^)]*)\)", notes)
    links.extend(re.findall(r"^ {0,3}\[[^]]+\]:\s*<?([^>\s]+)", notes, re.M))
    links.extend(re.findall(r"<(https?://[^>]+)>", notes))
    for link in links:
        try:
            url = urlsplit(link)
        except ValueError:
            raise SystemExit(f"Malformed link in release notes: {link}") from None
        if url.scheme != "https" or not url.hostname or any(c.isspace() for c in link):
            raise SystemExit(f"Use an absolute HTTPS link in release notes: {link}")
        if url.hostname != "github.com" or not url.path.lower().startswith(repo.lower()):
            continue
        path = url.path[len(repo):]
        if path.startswith("compare/"):
            if not previous or path != f"compare/{previous}...{tag}":
                raise SystemExit(f"Compare the previous release with {tag}: {link}")
        elif path.startswith(("blob/", "tree/", "raw/")):
            prefix = f"blob/{tag}/"
            name = path.removeprefix(prefix)
            if not path.startswith(prefix) or not re.fullmatch(r"(?:packaging/)?[\w-]+\.md", name):
                raise SystemExit(f"Pin document links to {tag}: {link}")
            text = document(name)
            if url.fragment and unquote(url.fragment) not in heading_ids(text):
                raise SystemExit(f"Missing release document heading: {link}")


HEADINGS = ["Before you update", "New", "Changed", "Fixed", "Known limits"]
PADDING = re.compile(r"\b(seamless\w*|robust|leverag\w+|streamlin\w+|enhanc\w+|comprehensive|powerful|effortless\w*|"
                     r"intuitive\w*|delv\w+|crucial|pivotal|elevat\w+|empower\w*|game.changing|cutting.edge)\b", re.I)


def check_style(notes):
    """The parts of "Write for the server owner" in packaging/RELEASING.md that a script can measure."""
    problems = []
    headings = re.findall(r"^#+ +(.+)$", notes, re.M)
    if headings != [name for name in HEADINGS if name in headings]:
        problems.append(f"Use only these headings, in this order: {', '.join(HEADINGS)}")
    for line in filter(None, notes.splitlines()):
        text = re.sub(r"\]\([^)]*\)", "]", line)
        if len(text) > 300:
            problems.append(f"Shorten or split this, it has {len(text)} characters and 300 is the most: {text[:80]}")
        if "\u2014" in text:
            problems.append(f"Use a comma or a full stop instead of an em dash: {text[:80]}")
        if word := PADDING.search(text):
            problems.append(f"Say what it does instead of '{word[0]}': {text[:80]}")
    if problems:
        raise SystemExit("\n".join(problems))


def render(readme, changelog, version):
    sections = re.split(r"^## (.+)$", changelog, flags=re.MULTILINE)
    tag = "v" + version
    if sections[1:2] != [tag] or sections[1::2].count(tag) != 1:
        raise SystemExit(f"Start CHANGELOG.md with exactly one '## {tag}' entry")
    if len(sections) > 3 and not re.fullmatch(r"v\d+\.\d+\.\d+(?:[-+][\w.+-]+)?", sections[3]):
        raise SystemExit("Use ### for subheadings within a release entry")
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
    changelog = document("CHANGELOG.md")
    updated, notes = render(readme, changelog, cargo)
    entries = re.findall(r"^## (.+)$", changelog, re.M)
    check_links(notes, document, entries[0], entries[1] if len(entries) > 1 else None)
    if updated != readme:
        if not write:
            raise SystemExit("Stale README.md. Run python -I tools/release_docs.py --write and commit the result.")
        (ROOT / "README.md").write_text(updated, encoding="utf-8", newline="\n")
    return notes


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--write", action="store_true", help="refresh the marked section of README.md")
    args = parser.parse_args()
    check_style(check(lambda name: (ROOT / name).read_bytes(), write=args.write))
    print("README and release notes match Cargo.toml.")
