"""Check the reviewed list of platform- or feature-gated Hub tests."""

import argparse
from pathlib import Path
import re
import sys
import tempfile
import tomllib
import unittest


APP = Path(__file__).resolve().parents[1]
LEDGER = Path(__file__).with_name("test-gates.tsv")
# Read Rust tokens without treating braces and attributes in comments or strings as source.
TOKEN = re.compile(r'''//[^\n]*|/\*.*?\*/|(?:b|c)?r(?P<hashes>\#*)".*?"(?P=hashes)
    |(?:b|c)?"(?:\\.|[^"\\])*"|b?'(?:\\.|[^'\\])'|pub\s*\([^)]*\)
    |(?:r\#)?[A-Za-z_]\w*|[^\s]''', re.S | re.X)
CONDITIONAL = re.compile(r",(?:cfg\(|ignore[=,)]|test[,)]|path=)")
PATH = re.compile(r'path="([^"]+)"')
QUALIFIERS = {"pub", "async", "const", "unsafe", "extern"}


def gated(attrs):
    return any((a.startswith("cfg(") and a != "cfg(test)")
               or (a.startswith("cfg_attr(") and CONDITIONAL.search(a)) for a in attrs)


def items(text):
    """Yield module declarations and tests with their enclosing inline module gates."""
    tokens = [m[0] for m in TOKEN.finditer(text) if not m[0].startswith(("//", "/*"))]
    i = depth = 0
    modules = [((), False, 0)]
    attrs = []
    while i < len(tokens):
        token = tokens[i]
        names, inherited, module_depth = modules[-1]
        i += 1
        if depth == module_depth:
            following = tokens[i:i + 2]
            if token == "#" and following and following[0] in ("[", "!"):
                inner = following[0] == "!"
                i += 2 if inner else 1
                start = i
                brackets = 1
                while i < len(tokens) and brackets:
                    brackets += (tokens[i] == "[") - (tokens[i] == "]")
                    i += 1
                attr = "".join(tokens[start:i - 1])
                if inner:
                    modules[-1] = (names, inherited or gated((attr,)), module_depth)
                else:
                    attrs.append(attr)
                continue
            if token == "mod" and len(following) == 2 and following[1] in ("{", ";"):
                module = (*names, following[0])
                if following[1] == "{":
                    modules.append((module, inherited or gated(attrs), depth + 1))
                    depth += 1
                else:
                    yield "mod", module, attrs, inherited
                i += 2
            if token == "fn" and following and any(a == "test" or (
                    a.startswith("cfg_attr(") and re.search(r",test[,)]", a)) for a in attrs):
                yield "test", (*names, following[0]), attrs, inherited
            if token not in QUALIFIERS and not token.startswith(('pub(', '"')):
                attrs = []
        if token == "{":
            depth += 1
        elif token == "}":
            if depth == modules[-1][2] and depth:
                modules.pop()
            depth -= 1


def test_ids(root, source, module_dir, inherited=False):
    for kind, names, attrs, inline in items(source.read_text(encoding="utf-8")):
        guarded = inherited or inline or gated(attrs)
        if kind == "test":
            if guarded:
                yield "::".join((source.relative_to(root).as_posix(), *names))
            continue
        location = module_dir.joinpath(*names)
        explicit = next((PATH.search(a)[1] for a in attrs if a.startswith("path=")), None)
        if explicit:
            base = source.parent if len(names) == 1 else location.parent
            default = (base / explicit).resolve()
        else:
            default = location.with_suffix(".rs")
            if not default.is_file():
                default = location / "mod.rs"
        if default.is_file():
            yield from test_ids(root, default, default.parent if default.name == "mod.rs"
                                else location, guarded)
        for attr in attrs:
            if attr.startswith("cfg_attr(") and (path := PATH.search(attr)):
                base = source.parent if len(names) == 1 else location.parent
                alternate = (base / path[1]).resolve()
                yield from test_ids(root, alternate, alternate.parent, True)


def find_tests(root):
    manifest = tomllib.loads((root / "Cargo.toml").read_text(encoding="utf-8"))
    targets = [(manifest.get("lib", {}).get("path", "src/lib.rs"), False)]
    targets += [(target["path"], bool(target.get("required-features")))
                for target in (*manifest.get("bin", []), *manifest.get("test", []))]
    targets += [(file.relative_to(root).as_posix(), False) for pattern in ("*.rs", "*/main.rs")
                for file in (root / "tests").glob(pattern)]
    return {test for path, guard in targets if (file := root / path).is_file()
            for test in test_ids(root, file, file.parent, guard)}


def discrepancies(found, rows):
    listed = set()
    errors = []
    for row in rows.splitlines():
        if not row.strip() or row.startswith("#"):
            continue
        name, _, reason = row.partition("\t")
        if name in listed or not reason.strip():
            errors.append(f"Invalid or duplicate row: {row}")
        listed.add(name)
    return (errors + [f"Missing review: {name}" for name in sorted(found - listed)]
            + [f"Stale review (test missing or ungated): {name}" for name in sorted(listed - found)])


class SelfTest(unittest.TestCase):
    def test_cfgs_are_inherited_and_added_or_deleted_tests_fail(self):
        root = Path(self.enterContext(tempfile.TemporaryDirectory())).resolve()
        (root / "Cargo.toml").write_text("[package]\nname = 'example'\n", encoding="utf-8")
        (root / "src").mkdir()
        (root / "src/lib.rs").write_text('''
            #[cfg(feature = "desktop")]
            mod desktop;
            #[cfg_attr(not(windows), path = "linux.rs")]
            mod process;
            #[cfg(test)]
            mod tests {
                // #[cfg(windows)] #[test] fn comment() {}
                const EXAMPLE: &str = r#"#[cfg(windows)] #[test] fn string() {}"#;
                #[test] fn portable() {}
                #[cfg(all(test, windows))]
                #[test] fn windows_only() {}
                #[cfg_attr(
                    not(windows), ignore = "Linux has a different adapter"
                )]
                #[test] fn sometimes_ignored() {}
                #[cfg(not(windows))] mod unix {
                    #[test] fn linux_only() {}
                }
            }
        ''', encoding="utf-8")
        for file in ("desktop", "process", "linux"):
            (root / f"src/{file}.rs").write_text("#[test] fn example() {}", encoding="utf-8")
        want = {"src/lib.rs::tests::windows_only", "src/lib.rs::tests::sometimes_ignored",
                "src/lib.rs::tests::unix::linux_only", "src/desktop.rs::example",
                "src/process.rs::example", "src/linux.rs::example"}
        found = find_tests(root)
        self.assertEqual(found, want)
        rows = "\n".join(f"{name}\tReviewed" for name in want)
        self.assertEqual(discrepancies(found, rows), [])
        self.assertEqual(len(discrepancies(found | {"new"}, rows)), 1)
        self.assertEqual(len(discrepancies(found - {"src/desktop.rs::example"}, rows)), 1)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--self-test", action="store_true")
    if parser.parse_args().self_test:
        return not unittest.TextTestRunner().run(unittest.defaultTestLoader.loadTestsFromTestCase(SelfTest)).wasSuccessful()
    found = find_tests(APP)
    errors = discrepancies(found, LEDGER.read_text(encoding="utf-8"))
    for error in errors:
        print(error, file=sys.stderr)
    if not errors:
        print(f"Reviewed platform or feature gates for {len(found)} tests")
    return bool(errors)


if __name__ == "__main__":
    sys.exit(main())
