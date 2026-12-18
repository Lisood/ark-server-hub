# Linux desktop files

`ark-server-hub.desktop` is the launcher entry for the Linux desktop. `StartupWMClass` and `Icon` are the
window's application id, `ark-server-hub` (`APP_ID` in `src/desktop.rs`), so the dock and the window
switcher show the app's own icon. A test in `src/desktop.rs` checks that they still match.

`icons/hicolor/<N>x<N>/apps/ark-server-hub.png` are the same picture as `assets/icon.png` and
`assets/app.ico`, at 16, 32, 48, 64, 128 and 256 pixels: 16, 32, 48, 64 and 256 are the PNGs inside
`app.ico`, and 128 is the 256 scaled down.

The desktop package picks these files up: the `.desktop` file goes to `share/applications/` and the icons
to `share/icons/hicolor/` under the install prefix. Nothing here is read by the program at run time.

`package-files.tsv` lists each of them with where it goes under the install prefix and its mode. It is the
list the packaging step installs for the desktop role: `tools/package.py` puts each row in the desktop archive at
its destination (under `share/`) with its mode, and `install.sh` links each one from `/usr/local/` to the
`current` version folder. A switch to a headless build leaves the links in place, but their targets
exist only in desktop builds. Uninstall removes the Hub's own links. A test in
`src/desktop.rs` keeps the list and the files in this folder in step, so an icon added here without a row, or a
row without its file, fails.
