"""Checks that LINUX_RELEASE_PLAN.md agrees with itself and with the files beside it.

    python -I tools/check_linux_plan.py [--also OTHER_CHECKOUT] [plan.md]
    python -I tools/check_linux_plan.py --self-test

Paths are looked up beside the plan, and in any --also checkout, for a plan that names files of a newer branch.
"""
import argparse
from pathlib import Path
import re
import sys
import tempfile

# Files the plan says to create. Drop a name once it exists.
PROPOSED = {"src/lib.rs"}
# Written like a case ID, but not one.
NOT_CASES = {"AES", "CVE", "ISO", "RFC", "SHA", "UTF"}
# The support table must name every advertised release.
SUPPORTED = "Supported configurations to qualify"
RELEASES = ("Ubuntu 24.04", "Ubuntu 26.04")
CASE = re.compile(r"\b([A-Z]{2,6})-\d+\b")


def cells(line):
    return len(re.split(r"(?<!\\)\|", line.strip().strip("|")))


def check(text, roots):
    """(failures, notes), each a list of (line number, message)."""
    failures, notes = [], []
    headings, anchors, cases, prs, columns, fenced = {}, set(), {}, {}, None, False
    lines = text.splitlines()
    heading_lines = []

    def path(number, name, kind):
        name = name.split("#")[0].rstrip("/")
        if name.startswith("target/"):
            found = any((root / name).exists() for root in roots)
            notes.append((number, f"working evidence, not archived: {name}" + ("" if found else " (not on this machine)")))
        elif name in PROPOSED and not any((root / name).exists() for root in roots):
            notes.append((number, f"proposed file: {name}"))
        elif not any((root / name).exists() for root in roots):
            failures.append((number, f"{kind} {name} does not exist"))

    def command(number, words):
        for word in words.split()[1:]:
            if re.fullmatch(r"[\w./-]+\.(py|mjs|toml|rs|ps1|sh)|(src|tools|target)/[\w./-]+", word):
                path(number, word, "command file")

    for number, line in enumerate(lines, 1):
        if "—" in line:
            failures.append((number, "em dash"))
        if line.lstrip().startswith("```"):
            fenced = not fenced
            continue
        if fenced:
            if re.match(r"\s*(cargo|python3?|node)\s", line):
                command(number, line)
            continue
        if heading := re.match(r"#{1,6}\s+(.*?)\s*$", line):
            title = heading[1]
            heading_lines.append(number)
            if title in headings:
                failures.append((number, f"heading repeats line {headings[title]}: {title}"))
            headings.setdefault(title, number)
            anchors.add(re.sub(r"[^\w\- ]", "", title.lower()).replace(" ", "-"))
        if line.lstrip().startswith("|"):
            columns = columns or cells(line)
            if cells(line) != columns:
                failures.append((number, f"table row has {cells(line)} columns, its header has {columns}"))
        else:
            columns = None
        if case := re.match(r"\|\s*\*\*([A-Z]{2,6}-\d+)\b", line):
            if case[1] in cases:
                failures.append((number, f"case {case[1]} repeats line {cases[case[1]]}"))
            cases.setdefault(case[1], number)
        if pr := re.match(r"\|\s*\*\*(\d+)\.\s", line):
            if pr[1] in prs:
                failures.append((number, f"PR {pr[1]} repeats line {prs[pr[1]]}"))
            prs.setdefault(pr[1], number)
        for target in re.findall(r"\]\(([^)\s]+)\)", line):
            if not re.match(r"[a-z]+:|#", target):
                path(number, target, "link target")
        for code in re.findall(r"`([^`]+)`", line):
            if re.match(r"(cargo|python3?|node)\s", code):
                command(number, code)
            elif re.fullmatch(r"(src|tools|target)/[\w./-]+", code):
                path(number, code, "path")
    if fenced:
        failures.append((len(lines), "a code block is never closed"))
    if start := headings.get(SUPPORTED):
        end = next((number for number in heading_lines if number > start), len(lines) + 1)
        section = "\n".join(lines[start:end - 1])
        missing = [release for release in RELEASES if release not in section]
        if missing:
            failures.append((start, f"supported configurations missing {', '.join(missing)}"))
    else:
        failures.append((1, f"no heading {SUPPORTED}"))
    for number, line in enumerate(lines, 1):
        for match in CASE.finditer(line):
            if match[1] not in NOT_CASES and match[0] not in cases:
                failures.append((number, f"case {match[0]} is not defined"))
        for group in re.findall(r"\bPRs?\s+(\d+(?:(?:,? and|,|,? or| to)\s+\d+)*)", line):
            failures.extend((number, f"PR {n} is not defined") for n in re.findall(r"\d+", group) if n not in prs)
        for target in re.findall(r"\]\(#([^)\s]+)\)", line):
            if target not in anchors:
                failures.append((number, f"link target #{target} does not exist"))
    return sorted(failures), sorted(notes)


def self_test():
    good = ("# T\n\n[a](tools/a.py) [b](https://x.y/z) [t](#t) `src/lib.rs` `python -I tools/a.py target/x` UTF-8\n\n"
            "| PR | What |\n| --- | --- |\n| **1. One** | a \\| b |\n\n| Case | Do |\n| --- | --- |\n| **NET-1 · n** | PR 1 |\n\nSee NET-1.\n\n```sh\npython tools/a.py\n```\n\n"
            "### Supported configurations to qualify\n\n| Where | What |\n| --- | --- |\n| Ubuntu 24.04 and Ubuntu 26.04 | x |\n")
    bad = [("[a](tools/b.py)", "link target tools/b.py"), ("`src/gone.rs`", "path src/gone.rs"), ("[x](#nope)", "#nope"),
           ("`node --test tools/gone.mjs`", "command file tools/gone.mjs"), ("```sh\ncargo test --manifest-path tools/c/Cargo.toml\n```", "command file tools/c"),
           ("| a | b |\n| --- | --- |\n| c |", "1 columns"), ("| **NET-1 · again** | x |", "case NET-1 repeats"), ("Run RUN-9.", "case RUN-9 is not"),
           ("# T", "heading repeats"), ("PRs 1 and 7", "PR 7 is not"), ("a — b", "em dash"), ("```sh", "never closed")]
    # Changes to the good sample itself, not additions: (old, new, expected failure).
    edits = [(" and Ubuntu 26.04", "", "missing Ubuntu 26.04"), ("### Supported configurations to qualify", "### Other", "no heading Supported")]
    with tempfile.TemporaryDirectory() as folder:
        root = Path(folder)
        (root / "tools").mkdir()
        (root / "tools/a.py").touch()
        failures, notes = check(good, [root])
        assert not failures, failures
        assert [message for _, message in notes] == ["proposed file: src/lib.rs", "working evidence, not archived: target/x (not on this machine)"], notes
        for text, expected in bad:
            failures, _ = check(good + "\n" + text + "\n", [root])
            assert len(failures) == 1 and expected in failures[0][1] and failures[0][0] > good.count("\n"), (text, failures)
        for old, new, expected in edits:
            assert old in good, old
            failures, _ = check(good.replace(old, new), [root])
            assert len(failures) == 1 and expected in failures[0][1], (old, failures)
    print(f"self-test passed: 1 good sample and {len(bad) + len(edits)} bad ones")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("plan", nargs="?", type=Path, default=Path(__file__).resolve().parents[1] / "LINUX_RELEASE_PLAN.md")
    parser.add_argument("--also", type=Path, action="append", default=[])
    parser.add_argument("--self-test", action="store_true")
    args = parser.parse_args()
    if args.self_test:
        self_test()
        sys.exit()
    failures, notes = check(args.plan.read_text(encoding="utf-8"), [args.plan.resolve().parent, *args.also])
    sys.stdout.reconfigure(errors="replace")
    for number, message in notes:
        print(f"note {number}: {message}")
    for number, message in failures:
        print(f"FAIL {number}: {message}")
    print(f"{len(failures)} failures, {len(notes)} notes")
    sys.exit(bool(failures))
