# Desktop fonts

Non-Windows desktop builds embed these fonts. Windows embeds only the icon subset,
used for missing Windows glyphs or when neither Segoe Fluent Icons nor MDL2 Assets is available.
The icon map is in
[`src/fonts.rs`](../../src/fonts.rs). Inter Regular and SemiBold are the unmodified static TTFs
from the release, with all upstream character coverage.

| Release and licence | Original file in the release ZIP | SHA-256 |
| --- | --- | --- |
| [Bootstrap Icons 1.13.1][bootstrap], MIT | `bootstrap-icons-1.13.1/fonts/bootstrap-icons.woff` | `f55513b7b591cb84a3b87ff0e34ea24d4831d6fedc22e54b911ca64b5b544a15` |
| [Inter 4.1][inter], SIL OFL 1.1 | `extras/ttf/Inter-Regular.ttf` | `40d692fce188e4471e2b3cba937be967878f631ad3ebbbdcd587687c7ebe0c82` |
| [Inter 4.1][inter], SIL OFL 1.1 | `extras/ttf/Inter-SemiBold.ttf` | `78a843fade9d4612a5567302fb595b56976eb5fcebf4fea5a5912d638bafcde3` |

The Bootstrap release ZIP has SHA-256
`999021e12fab5c9ede5e4e7072eb176122be798b2f99195acf5dda47aef8fc93`.
Its licence is from the [source ZIP at the same tag][bootstrap-source],
SHA-256 `5306b822b5283a66aa194c48185010ee1905cf593b7b5009f5adef826f41d60f`.
The Inter release ZIP has SHA-256
`9883fdd4a49d4fb66bd8177ba6625ef9a64aa45899767dde3d36aa425756b11e`
and includes its licence.

To regenerate the subset, extract the Bootstrap release ZIP and run this from
the repository root. The script verifies the WOFF checksum, reads both columns
of the icon map and aliases Windows code points to the same outlines.

```sh
uv run --no-project --with fonttools==4.59.2 python tools/subset_icons.py path/to/fonts/bootstrap-icons.woff
```

`bootstrap-icons-subset.ttf` contains 51 icons in 10,164 bytes, SHA-256
`9453fe6b87a91c3c2770b655a46f4576224ac31c84878411c1ab5edd19a5bfde`.

The navigation additions pair [Segoe symbols](https://learn.microsoft.com/en-us/windows/apps/design/iconography/segoe-ui-symbol-font)
with their [Bootstrap counterparts](https://cdn.jsdelivr.net/npm/bootstrap-icons@1.13.1/font/bootstrap-icons.css).
The small [action icon sheet](../ui/README.md) is separate from the font.

[bootstrap]: https://github.com/twbs/icons/releases/download/v1.13.1/bootstrap-icons-1.13.1.zip
[bootstrap-source]: https://github.com/twbs/icons/archive/refs/tags/v1.13.1.zip
[inter]: https://github.com/rsms/inter/releases/download/v4.1/Inter-4.1.zip
