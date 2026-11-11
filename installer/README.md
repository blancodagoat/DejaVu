# DejaVu setup

DejaVu 2.0 ships only as a per-user setup, `DejaVu-Setup-<version>.exe`, built with
[Inno Setup 6](https://jrsoftware.org/isinfo.php) from `installer/dejavu.iss`. It needs no admin
rights and never shows a UAC prompt. It installs to `%LOCALAPPDATA%\Programs\DejaVu`.

## Build

Install Inno Setup 6 per-user (no admin): download `innosetup-6.x.exe` from
<https://jrsoftware.org/isdl.php> and run it with
`/CURRENTUSER /VERYSILENT /SUPPRESSMSGBOXES /NORESTART`. It lands in
`%LOCALAPPDATA%\Programs\Inno Setup 6`.

```
cargo build --release --locked -p dejavu
powershell -NoProfile -ExecutionPolicy Bypass -File tools\installer\build.ps1 -Exe target\release\DejaVu.exe
```

`build.ps1` options: `-Version <v>` (default: `[workspace.package] version` in `Cargo.toml`),
`-CargoToml <path>`, `-OutDir <dir>` (default `target\installer`), `-Iscc <path>`, and `-Test <id>`
(test builds only). It prints the setup's path. Exit 2 means `ISCC.exe` was not found.

The setup's version resource: `ProductName` `DejaVu`, `ProductVersion` the version string,
`FileVersion` the four-part `version::file_version` (`2.0.0` gives `2.0.0.0`, `2.0.0-beta.N` gives
`1.99.N.0`). Prereleases other than `2.0.0-*` are refused. Inno pads these strings with trailing
spaces, so trim them before comparing.

## Building the shipped exe

The exe that goes into a release is built so it names no folder of the build PC:

```
. tools/release/release-flags.ps1
cargo build --release --locked -p dejavu
tools/release/check-binary.ps1 -Path target/release/DejaVu.exe
```

`release-flags.ps1` sets `RUSTFLAGS` (path remaps for the checkout, the cargo home and the toolchain,
and `/PDBALTPATH` so the debug directory names only the PDB file) and `CFLAGS` (`/d1trimfile` for the
SVT-AV1 C sources) for the current shell only. The profile setting `trim-paths` is not used because it
is still nightly-only. `check-binary.ps1` fails on the user name, `Users\`, `dejavu-dev`, an absolute
`.cargo\registry` path and an absolute `.pdb` path. Run it on `DejaVu.exe`, not on the setup, which is
LZMA-compressed. Panic locations in `log.txt` read `/dejavu/crates/...` in such a build.

## What setup does

- **A running DejaVu (1.x or 2.0)** is found by its single-instance mutex. Setup asks before closing
  it: 2.0 saves its buffer as an `_emergency` clip when it closes, 1.x clears its buffer. Closing sets
  the quit event `Local\DejaVu.Quit` and waits up to 15 s. If DejaVu runs as administrator, or does not
  quit in time, setup stops with "Quit DejaVu from its tray icon, then run setup again." and changes
  nothing. It never kills a process.
- **Autostart:** if the HKCU Run value `DejaVu` exists, it is pointed at the new exe (the old data is in
  the setup log). If it does not exist, it is not created. If a scheduled task `DejaVu` exists (an
  autostart set up by a copy running as administrator), the finished page says to open the new DejaVu
  and use Restart as administrator once; setup cannot change the task without admin.
- **The old 1.x copy:** when the Run value named a 1.x `DejaVu*.exe` outside the install folder, the
  finished page offers to delete it (ticked), with a `DejaVu-self-contained.exe` or `DejaVu (N).exe`
  beside it that is also 1.x. The version resource decides what counts as 1.x.
- **User data is never touched:** `%APPDATA%\DejaVu` (config, log, library), the buffer under
  `%LOCALAPPDATA%\DejaVu` and the clip folder stay as they are. 2.0 reads the shared `config.json` on
  its first run.
- **Uninstall** closes DejaVu the same way, removes the install folder and the Start Menu shortcut,
  deletes the Run value only when it points at the installed exe, and leaves all user data.

## Command-line switches

| Switch | Effect |
|---|---|
| `/VERYSILENT /SUPPRESSMSGBOXES /NORESTART` | standard Inno silent install |
| `/CLOSEDEJAVU` | a silent run closes a running DejaVu (without it, a silent run stops when DejaVu runs) |
| `/REMOVEOLD` | a silent run deletes the old 1.x copy (without it, the old copy stays) |

## Tests

- `cargo test -p dejavu-core --test installer_script`: text checks on `dejavu.iss` (per-user only, no
  machine-wide paths or keys, no user-data paths, the shared names, the fixed `AppId`, the output name).
- `tools\installer\test-installer.ps1` (also `cargo test -p dejavu-core --test installer_script -- --ignored`):
  builds two test setups from a fake exe and runs install, upgrade, running-instance and uninstall cases
  silently. Test builds (`build.ps1 -Test <id>`) have their own `AppId`, a sandbox Run key under
  `HKCU\Software\DejaVuInstallerTest-<id>`, their own mutex and quit event, and install under a temp
  folder, so the real Run value, mutex and user data are never touched. A real setup is never run by
  the tests.
