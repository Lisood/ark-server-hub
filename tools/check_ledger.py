"""Checks release-ledger.tsv against the source inventory in tools/inventory.py.

    python -I tools/check_ledger.py [--root APP]
    python -I tools/check_ledger.py --self-test

Fails when a Dialog variant, NAV page or any other inventoried entry has no ledger row (no id), a row is
undecided (todo) or malformed, a row names an entry the source no longer has, or the file differs from what
`python -I tools/inventory.py --write` would write. Also checks that budgets.toml gives each budget a measure,
a limit, a unit and a sign-off status.
"""
import argparse
from pathlib import Path
import re
import shutil
import sys
import tempfile
import tomllib

sys.path.insert(0, str(Path(__file__).resolve().parent))
import inventory  # noqa: E402

# Kinds whose DETAIL must start with the side the choice is made on.
SIDED = {"picker"}


def check(root):
    """List of problems; empty when the ledger matches the source."""
    path = Path(root) / inventory.LEDGER
    if not path.exists():
        return [f"{inventory.LEDGER} is missing: run python -I tools/inventory.py --write"]
    text = path.read_bytes().decode("utf-8")  # not read_text: a CRLF copy must differ from what --write writes
    rows, bad = inventory.parse(text)
    problems = [f"line {n}: {why}" for n, why in bad]
    prefix = {kind: p for kind, p, _ in inventory.KINDS}
    found = inventory.inventory(root)
    ids, have = set(), set()
    for r in rows:
        rid, kind, key, _, status, detail, test, result = r
        have.add((kind, key))
        if kind not in prefix:
            problems.append(f"{rid}: unknown kind {kind!r}")
        elif not re.fullmatch(rf"{prefix[kind]}-\d{{3,}}", rid):
            problems.append(f"{rid}: id must look like {prefix[kind]}-001 for {kind}")
        if rid in ids:
            problems.append(f"{rid}: id used twice")
        ids.add(rid)
        if status not in inventory.STATUSES:
            problems.append(f"{rid}: STATUS {status!r} is not one of {', '.join(inventory.STATUSES)}")
        elif status == "todo":
            problems.append(f"{rid} {kind} {key}: undecided; set STATUS to ported, windows-only or replaced")
        elif status in ("windows-only", "replaced") and not detail.strip():
            problems.append(f"{rid}: {status} needs DETAIL ({'the reason' if status == 'windows-only' else 'the Linux action'})")
        if kind in SIDED and not re.match(r"(host|client)\b", detail):
            problems.append(f"{rid}: a {kind}'s DETAIL starts with host or client")
        if result not in inventory.RESULTS:
            problems.append(f"{rid}: RESULT {result!r} is not one of {', '.join(inventory.RESULTS)}")
        elif result != "pending" and not test.strip():
            problems.append(f"{rid}: RESULT {result} needs TEST (the test id or manual steps it came from)")
    for kind, key, source in found:
        if (kind, key) not in have:
            problems.append(f"{kind} {key} ({source}) has no ledger id: run python -I tools/inventory.py --write and decide it")
    current = {(k, key) for k, key, _ in found}
    for r in rows:
        if (r[1], r[2]) not in current:
            problems.append(f"{r[0]} {r[1]} {r[2]}: no longer in the source: run python -I tools/inventory.py --write")
    if not bad and text != inventory.render(inventory.merge(rows, found)):
        problems.append(f"{inventory.LEDGER} is not what python -I tools/inventory.py --write writes (order, SOURCE or layout)")
    return problems + check_budgets(root)


def check_budgets(root):
    """budgets.toml parses, has a sign-off table and gives each budget a measure, limit, unit and status."""
    path = Path(root) / "budgets.toml"
    if not path.exists():
        return ["budgets.toml is missing"]
    try:
        data = tomllib.loads(path.read_text(encoding="utf-8"))
    except tomllib.TOMLDecodeError as error:
        return [f"budgets.toml: {error}"]
    problems = [] if {"status", "performance_owner", "release_owner"} <= data.get("signoff", {}).keys() else ["budgets.toml: [signoff] needs status, performance_owner and release_owner"]
    for name, budget in data.get("budget", {}).items():
        lacking = sorted({"measure", "unit", "status"} - budget.keys())
        if not {"max", "min"} & budget.keys():
            lacking.append("max or min")
        if lacking:
            problems.append(f"budgets.toml: budget.{name} lacks {', '.join(lacking)}")
    return problems if data.get("budget") else problems + ["budgets.toml has no [budget.*] tables"]


def self_test():
    assert inventory.blank('a("{", \'}\', r#"x}"#) // }\n{') == 'a(" ", \' \', r#"  "#)     \n{'
    real = check(inventory.APP)
    with tempfile.TemporaryDirectory() as scratch:
        copy = Path(scratch)
        shutil.copytree(inventory.APP / "src", copy / "src")
        shutil.copy(inventory.APP / inventory.LEDGER, copy / inventory.LEDGER)
        shutil.copy(inventory.APP / "budgets.toml", copy / "budgets.toml")
        shutil.copy(inventory.APP / "Cargo.toml", copy / "Cargo.toml")
        assert check(copy) == real, "a copy of the tree checks like the tree"
        ledger = copy / inventory.LEDGER
        ledger.write_bytes(ledger.read_bytes().replace(b"\n", b"\r\n"))
        assert any("is not what" in p for p in check(copy)), "line ends count"
        shutil.copy(inventory.APP / inventory.LEDGER, ledger)
        (copy / "budgets.toml").write_text('[signoff]\nstatus = "x"\n[budget.a]\nmeasure = "m"\nunit = "u"\nstatus = "s"\n', encoding="utf-8")
        assert check_budgets(copy) == ["budgets.toml: [signoff] needs status, performance_owner and release_owner",
                                       "budgets.toml: budget.a lacks max or min"], check_budgets(copy)
        dialogs = copy / "src" / "ui" / "dialogs.rs"
        text = dialogs.read_text(encoding="utf-8")
        dialog_head = re.search(r"^(?:pub(?:\([^)]*\))?\s+)?enum Dialog \{\n", text, re.M)
        assert dialog_head
        dialogs.write_text(
            text[:dialog_head.end()] + "    LedgerProbe { text: String },\n" + text[dialog_head.end():],
            encoding="utf-8",
        )
        found = check(copy)
        assert any("dialog LedgerProbe" in p and "no ledger id" in p for p in found), found
        # Test code is not inventoried: a cfg(test) block, and a file only a cfg(test) `mod name;` pulls in.
        probe = 'fn probe() {{ let _ = std::env::var("{}"); }}\n'
        with dialogs.open("a", encoding="utf-8") as f:
            f.write("#[cfg(test)]\nmod ledger_probe {\n    " + probe.format("LEDGER_TEST_BLOCK") + "}\n" + probe.format("LEDGER_SHIPPED")
                    + "#[cfg(test)]\n" + probe.format("LEDGER_TEST_FN").replace("fn probe", "fn probe_test"))
        with (copy / "src" / "ui" / "dialogs" / "variant_tests.rs").open("a", encoding="utf-8") as f:
            f.write(probe.format("LEDGER_TEST_FILE"))
        names = {key for kind, key, _ in inventory.inventory(copy) if kind == "env-var"}
        assert "LEDGER_SHIPPED" in names and not names & {"LEDGER_TEST_BLOCK", "LEDGER_TEST_FILE", "LEDGER_TEST_FN"}, names
        with (copy / "src" / "engine.rs").open("a", encoding="utf-8") as f:
            f.write("""
impl Engine {
    pub(crate) fn ledger_engine() {}
    pub(super) fn ledger_hidden() {}
    #[cfg(test)]
    pub fn ledger_test_engine() {}
}
const LEDGER_ENV: &str = "LEDGER_CONSTANT";
fn ledger_workers() {
    std::env::var_os(LEDGER_ENV);
    std::env::vars().filter(|(key, _)| key == "LEDGER_FILTER");
    thread::Builder::new().name("ledger-named".into()).spawn(|| {});
    std::thread::scope(|scope| {
        scope.spawn(|| {});
        scope.spawn(|| {});
    });
    file.share_mode(0);
}
""")
        for rel, old, new in (
            ("bot.rs", 'simple("start",', 'simple("ledger_bot", "Probe"), simple("start",'),
            ("catalogue.rs", 'Read, false, true, "List shared servers and their permanent ids.", &[])',
             'Read, false, true, "List shared servers and their permanent ids.", &[Arg::optional("ledgerFlag", Text, "Probe")])'),
        ):
            path = copy / "src" / rel
            text = path.read_text(encoding="utf-8")
            assert old in text, rel
            path.write_text(text.replace(old, new, 1), encoding="utf-8")
        found = {(kind, key) for kind, key, _ in inventory.inventory(copy)}
        probes = {
            ("engine-op", "ledger_engine"), ("bot-command", "ledger_bot"), ("flag", "ark-server-hubctl --ledger-flag"),
            ("flag", "ark-server-hub --version"), ("flag", "ark-server-hubd --version"),
            ("bin", "ark-server-hub"), ("bin", "ark-server-hubctl"), ("bin", "ark-server-hubd"),
            ("env-var", "LEDGER_CONSTANT"), ("env-var", "LEDGER_FILTER"), ("spawn", "ledger-named"),
            ("spawn", "engine::ledger_workers"), ("spawn", "engine::ledger_workers#2"),
            ("open-file", "engine::ledger_workers"),
        }
        excluded = {("engine-op", "ledger_hidden"), ("engine-op", "ledger_test_engine")}
        assert probes <= found and not excluded & found, (probes - found, excluded & found)
        before = (copy / inventory.LEDGER).read_text(encoding="utf-8")
        sys.argv = ["inventory.py", "--root", str(copy), "--write"]
        inventory.main()
        after = (copy / inventory.LEDGER).read_text(encoding="utf-8")
        added = [line for line in after.splitlines() if "\tLedgerProbe\t" in line]
        assert len(added) == 1 and "\ttodo\t" in added[0], added
        assert set(before.splitlines()) - set(after.splitlines()) == set(), "--write keeps every decided row"
        assert any("LedgerProbe: undecided" in p for p in check(copy))
    print("check_ledger self-test passed")


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--root", type=Path, default=inventory.APP)
    parser.add_argument("--self-test", action="store_true")
    args = parser.parse_args()
    if args.self_test:
        self_test()
        return 0
    problems = check(args.root)
    for p in problems:
        print(p)
    rows, _ = inventory.parse((args.root / inventory.LEDGER).read_text(encoding="utf-8")) if (args.root / inventory.LEDGER).exists() else ([], [])
    tally = {}
    for r in rows:
        tally[r[4]] = tally.get(r[4], 0) + 1
    print(f"{len(rows)} ledger rows {tally}; {len(problems)} problems")
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main())
