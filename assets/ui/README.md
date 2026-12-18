# Desktop icons and illustrations

These are original ChatGPT ImageGen assets. The app embeds only the transparent,
indexed PNGs in this folder. Labels and actions work if decoding fails. The
shared desktop glyphs are documented in [the font inventory](../fonts/README.md).

| Asset | Pixels | Logical points | Bytes | Limit | Where it appears |
| --- | ---: | ---: | ---: | ---: | --- |
| `actions.png` | 128 × 128 | 16 per icon | 1,977 | 2 KiB | Send, Broadcast, Make a key, Open in my editor |
| `first-server.png` | 192 × 192 | 96 | 10,262 | 24 KiB | Empty local dashboard |
| `remote-host.png` | 192 × 192 | 96 or 72 | 11,301 | 24 KiB | Empty connected host and first host setup |
| `world-backup.png` | 144 × 144 | 72 | 7,523 | 16 KiB | Confirmed empty world backup list on this PC or a host |
| `server-mods.png` | 160 × 160 | 80 | 9,267 | 18 KiB | Empty installed mods list |

The app loads each texture on first use and drops it at the end of the first
frame that no longer uses it. The action sheet costs 64 KiB decoded before mipmaps. It has
four 64 px cells in reading order, with two transparent pixels around each
shape to prevent bleeding between neighbours. The UI tints the white masks
and supplies the accessible name from the button text.

Keep masters and screenshots outside the app. Scale each illustration to
fit its square and export at most 256 colours with alpha. For action icons,
trim each source quadrant to its silhouette, export its alpha mask in a
60 px square with the aspect ratio preserved, then centre it in its cell.
Check against enabled and disabled controls in the app. Asset dimensions,
size limits, transparency and gutters are tested in
[`illustrations.rs`](../../src/ui/illustrations.rs).
