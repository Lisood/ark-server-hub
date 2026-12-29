"""Prints where our maps and game settings differ from the community wiki. Run it by hand before a release.

    python -I tools/compare_wiki.py                read the page from the wiki
    python -I tools/compare_wiki.py --page FILE    read a saved copy (the page's address with ?action=raw)
    python -I tools/compare_wiki.py --self-test    offline check of this script

It only reports. The wiki lags behind the game and has mistakes, so check each line before changing anything.
"""
import argparse
import csv
import http.client
import io
from pathlib import Path
import re
import sys
import urllib.error
import urllib.request

PAGE = "https://ark.wiki.gg/wiki/Server_configuration?action=raw"
MOST = 8 * 1024 * 1024  # The page is well under 1 MB.
MODE = "/script/shootergame.shootergamemode"


def fetch(opener=urllib.request.urlopen):
    """The page as text, or a plain message when it can't be had. `opener` is for the self-test."""
    request = urllib.request.Request(PAGE, headers={"User-Agent": "ark-settings-check/1.0"})
    try:
        with opener(request, timeout=30) as answer:
            page = answer.read(MOST + 1)
    except (OSError, http.client.HTTPException) as error:
        raise SystemExit(f"The wiki couldn't be read: {error}. Nothing was compared. "
                         "Try again later, or save the page and pass it with --page.") from None
    if len(page) > MOST:
        raise SystemExit("The wiki's answer is far larger than the settings page. Nothing was compared.")
    return page.decode("utf-8", "replace")


def wiki_settings(text):
    """{(section, key): (supported, default)} in lower case. Launch options, which start with - or ?, are left out."""
    found, section = {}, ""
    for block in re.split(r"(?m)^(?==+[^=].*=+\s*$|\{\{Server config variable)", text):
        heading = re.match(r"=+\s*(.*?)\s*=+\s*$", block, re.M)
        if heading:
            name = heading[1]
            if name.startswith("["):
                section = name.strip("[]").lower()
            elif name == "Game.ini":
                section = MODE
            elif heading[0].startswith("==") and not heading[0].startswith("==="):
                section = ""
            continue
        # Names can end in an index or a list type, such as Stat[<integer>].
        key = re.search(r"(?m)^\|\s*name\s*=\s*([A-Za-z]\w*)", block)
        if not section or not key:
            continue
        field = lambda name: (re.search(rf"(?m)^\|\s*{name}\s*=[ \t]*(.*)$", block) or ["", ""])[1].strip()
        default = field("default")
        found[section, key[1].lower()] = (key[1], field("inASA"), "" if default in ("N/A", "Unknown") else default)
    return found


def wiki_maps(text):
    """Level names with _WP, which only Ascended maps have."""
    table = text.partition("=== Maps ===")[2].partition("\n==")[0]
    return set(re.findall(r"<code>(\w+_WP)</code>", table))


def same(a, b):
    try:
        return float(a) == float(b)
    except ValueError:
        return a.lower() == b.lower()


def report(text, rows, maps, source):
    """The report's lines. `source` is our code, to tell a setting used elsewhere from one we don't have."""
    theirs = wiki_settings(text)
    level_names = wiki_maps(text)
    if len(theirs) < 10 or not level_names:
        raise SystemExit("The page has changed its layout, or this isn't the settings page. Nothing was compared.")
    ours = {(row["section"].lower(), row["key"].split("[")[0].lower()): row for row in rows}
    out = [f"New map on the wiki: {name}" for name in sorted(level_names - maps)]
    out += [f"Map not on the wiki: {name}" for name in sorted(maps - level_names)]
    for at, row in ours.items():
        key, mine = row["key"], row["default"] or ""
        if at not in theirs:
            elsewhere = [section for section, name in theirs if name == at[1]]
            if elsewhere:
                out.append(f"Different section: {key} is in [{elsewhere[0]}] on the wiki, [{row['section']}] here")
            continue
        _, asa, default = theirs[at]
        if asa.lower() == "no":
            out.append(f"Not in Ascended, says the wiki: {key}")
        if default and not mine:
            out.append(f"Default we don't have: {key} is {default} on the wiki")
        elif default and not same(default, mine):
            out.append(f"Different default: {key} is {default} on the wiki, {mine} here (Ascended: {asa})")
    used = set(re.findall(r"\w+", source.lower()))
    for at, (key, asa, default) in theirs.items():
        if asa.lower() == "yes" and at not in ours:
            where = "used elsewhere in the app" if at[1] in used else "nowhere in the app"
            out.append(f"Not a guided setting, {where}: {key} [{at[0]}] default {default[:40] or 'not given'}")
    return sorted(out)


def self_test():
    entry = "{{{{Server config variable\n| name = {}\n| default = {}\n| inASA = {}\n| Text = with an equals sign\n}}}}\n"
    page = (
        "== Command line ==\n=== Maps ===\n<code>One_WP</code> || <code>OldOne</code>\n|-\n<code>Two_WP</code>\n"
        "== Command line options ==\n" + entry.format("Loose", "1", "Yes")
        + "===GameUserSettings.ini===\n==== [ServerSettings] ====\n"
        + "".join(entry.format(f"Same{n}", "1.0", "Yes") for n in range(8))
        + entry.format("Switch", "True", "Yes") + entry.format("Gone", "1", "No") + entry.format("Fresh", "5", "Yes")
        + entry.format("Seen", "", "Yes") + entry.format("Old", "1", "Unknown")
        + "===Game.ini===\n" + entry.format("Stat['''<integer>''']", "", "Yes") + entry.format("Moved", "2", "Yes")
    )
    row = lambda section, key, default: {"section": section, "key": key, "default": default}
    rows = [row("ServerSettings", f"Same{n}", "1") for n in range(8)] + [
        row("ServerSettings", "Switch", "false"), row("ServerSettings", "Gone", "1"),
        row("ServerSettings", "Moved", "2"), row(MODE, "Stat[3]", "1"),
    ]
    assert report(page, rows, {"One_WP", "Three_WP"}, 'x("Seen")') == [
        "Different default: Switch is True on the wiki, false here (Ascended: Yes)",
        "Different section: Moved is in [/script/shootergame.shootergamemode] on the wiki, [ServerSettings] here",
        "Map not on the wiki: Three_WP",
        "New map on the wiki: Two_WP",
        "Not a guided setting, nowhere in the app: Fresh [serversettings] default 5",
        "Not a guided setting, nowhere in the app: Moved [/script/shootergame.shootergamemode] default 2",
        "Not a guided setting, used elsewhere in the app: Seen [serversettings] default not given",
        "Not in Ascended, says the wiki: Gone",
    ]
    try:
        report("<html>Blocked</html>", rows, {"One_WP"}, "")
    except SystemExit:
        pass
    else:
        raise AssertionError("a page that isn't the settings page must not look like a clean report")

    def unreachable(request, timeout):
        raise urllib.error.URLError("no network")

    def cut_off(request, timeout):
        raise TimeoutError("timed out")

    for opener, words in [
        (unreachable, "no network"), (cut_off, "timed out"),
        (lambda request, timeout: io.BytesIO(b"x" * (MOST + 1)), "far larger"),
    ]:
        try:
            fetch(opener)
        except SystemExit as stopped:
            assert words in str(stopped), stopped
        else:
            raise AssertionError(f"must stop with a message: {words}")
    assert fetch(lambda request, timeout: io.BytesIO(b"page")) == "page"
    print("ok")


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--page", type=Path)
    parser.add_argument("--self-test", action="store_true")
    options = parser.parse_args()
    if options.self_test:
        return self_test()
    if options.page:
        text = options.page.read_text("utf-8")
    else:
        text = fetch()
    root = Path(__file__).resolve().parent.parent
    with open(root / "assets/settings.tsv", encoding="utf-8", newline="") as table:
        rows = list(csv.DictReader(table, delimiter="\t"))
    listed = (root / "src/import.rs").read_text("utf-8").partition("pub const MAPS")[2].partition("];")[0]
    source = "\n".join(path.read_text("utf-8") for path in (root / "src").rglob("*.rs"))
    sys.stdout.reconfigure(encoding="utf-8")
    print("\n".join(report(text, rows, set(re.findall(r'"(\w+)"', listed)), source)) or "No differences.")


if __name__ == "__main__":
    main()
