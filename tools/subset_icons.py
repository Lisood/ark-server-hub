"""Rebuild the desktop glyphs from the verified Bootstrap Icons 1.13.1 WOFF."""
import hashlib
import re
import sys
from pathlib import Path

from fontTools import subset
from fontTools.ttLib import TTFont

root = Path(__file__).resolve().parents[1]
source = Path(sys.argv[1])
if hashlib.sha256(source.read_bytes()).hexdigest() != "f55513b7b591cb84a3b87ff0e34ea24d4831d6fedc22e54b911ca64b5b544a15":
    raise SystemExit("Expected the Bootstrap Icons 1.13.1 WOFF")

pairs = re.findall(r'\\u\{([0-9A-F]+)\}", "\\u\{([0-9A-F]+)\}";', (root / "src/fonts.rs").read_text("utf-8"))
aliases = {int(win, 16): int(linux, 16) for win, linux in pairs}
if not pairs or len(aliases) != len(pairs):
    raise SystemExit("Missing or duplicate Windows glyphs")
font = TTFont(source, recalcTimestamp=False)
font.flavor = None
options = subset.Options()
options.hinting = options.layout_closure = False
# The UI addresses every icon by code point. It never uses ligatures.
options.drop_tables += ["GSUB"]
subsetter = subset.Subsetter(options=options)
subsetter.populate(unicodes=aliases.values())
subsetter.subset(font)
for table in font["cmap"].tables:
    if table.isUnicode():
        table.cmap.update({win: table.cmap[linux] for win, linux in aliases.items()})
dest = root / "assets/fonts/bootstrap-icons-subset.ttf"
font.save(dest)
print(len(pairs), "icons,", dest.stat().st_size, "bytes,", hashlib.sha256(dest.read_bytes()).hexdigest())
