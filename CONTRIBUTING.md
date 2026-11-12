# Contributing

Thanks for wanting to help. Keep it small and simple: that is the point of this tool.

DejaVu 2.0 is a Rust cargo workspace at the repo root. The 1.x C# code under `src/` is the
behavioral reference for it and is not changed.

## Setup

```
cargo test --workspace --locked            # pure tests, no desktop or GPU needed
cargo build --release --locked -p dejavu   # target/release/DejaVu.exe
```

You need:

- Rust stable with the `x86_64-pc-windows-msvc` toolchain (`rustup default stable-msvc`).
- Visual Studio Build Tools with the **Desktop development with C++** workload (MSVC and a
  Windows SDK). On a PC where the Build Tools are not registered with `vswhere`, cargo links with
  whatever `link.exe` is first on `PATH` (Git's) and fails with "link: extra operand". Run cargo
  inside `vcvars64` instead:

  ```
  cmd /c '"C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools\VC\Auxiliary\Build\vcvars64.bat" >nul && cargo test --workspace --locked'
  ```

  The `'vswhere.exe' is not recognized` line it prints is harmless.
- NASM and CMake on `PATH`, for the SVT-AV1 encoder that `crates/svt-av1-sys` builds from the
  `third_party/SVT-AV1` submodule (`git submodule update --init`).
- [Inno Setup 6](https://jrsoftware.org/isinfo.php), installed per user, only if you build or test
  the installer.

## Tests

`cargo test --workspace --locked` runs the pure tests. Pull requests must keep it green.

The capture, encode and media tests need a real desktop and a GPU, so they are ignored by
default. Run them one suite at a time:

```
cargo test -p <crate> --test <suite> -- --ignored --test-threads=1
```

The suites, named after the files in `crates/*/tests/`:

| Crate | Suites |
|---|---|
| `dejavu-win` | `apps`, `audio`, `buffer`, `duplication`, `encode`, `engine`, `foundation`, `frames`, `gameinfo`, `hdr`, `idle`, `imaging`, `media`, `mp4`, `native`, `paths_env`, `player`, `policy`, `recovery`, `remux`, `shellops`, `swap`, `thumbs`, `tracks`, `transcode`, `trim`, `verify`, `vmaf`, `worker` |
| `dejavu` | `exe` (plus the window tests inside the binary: `--bin DejaVu`) |
| `svt-av1-sys` | `cache`, `svt` |
| `dejavu-core` | `release_docs` (pure) |

To run every gated suite in one pass with per-resource limits, use the nextest profile in
`.config/nextest.toml` (cargo-nextest is optional; CI does not use it):

```
cargo nextest run --workspace --locked --profile gated --run-ignored only
```

Some gated suites (`apps`, `audio`, `buffer`, `engine`, `tracks` and the exe tests) play test tones
through the default output, so run them only when sound is fine.

A test that prints `SKIP:` did not exercise its path (no hardware AV1, no second GPU, no
microphone). A SKIP did not exercise its path, so do not count it as covered.

`paths_env` plays nothing and needs no desktop, but it sets process environment variables, so it
is ignored by default and runs alone, in the release profile:
`cargo test -p dejavu-win --release --locked --test paths_env -- --ignored --test-threads=1`.

The app crate's whole-exe tests run the debug `DejaVu.exe` against temp data dirs with a
pre-written config, so they never touch your real config or autostart:

```
cargo test -p dejavu --bin DejaVu --locked -- --ignored --test-threads=1
cargo test -p dejavu --test exe --locked -- --ignored --test-threads=1
```

Release-mode test runs (the timing checks, the shrink and VMAF suites, release exe tests) use the
`test-release` profile: release without LTO, so it links much faster. `--release` is for the
shipped exe only:

```
cargo build -p dejavu-win --profile test-release --locked --bin dejavu-probe
cargo test -p dejavu --profile test-release --features test-hooks --test exe --locked -- --ignored --test-threads=1
```

The exe suite includes a soak (`SOAK_MINUTES`, default 10) that saves every 70 s, so it shows a
balloon per save. It is silent and never takes the foreground. Every exe test SKIPs while a real
DejaVu is running, because they share its single-instance mutex. The `DEJAVU_TEST_*` hooks exist
only in debug builds.

The installer has its own sandboxed test. It installs into a throwaway profile path and a scratch
`HKCU` key, never your real ones:

```
pwsh tools/installer/test-installer.ps1
```

### Dev builds share state with an installed 1.x

A dev build reads and writes the same `%APPDATA%\DejaVu\config.json` and `log.txt`, the same
`%LOCALAPPDATA%\DejaVu\buffer`, the same single-instance mutex (`Local\DejaVu.SingleInstance`) and
the same `HKCU\...\Run\DejaVu` autostart value (or, for an elevated install, its scheduled task).
Quit 1.x before running a dev build, back up `config.json` first, and afterwards check that no
`DejaVu.exe` is left running and the Run value is back to what it was. Some gated tests write to
the real log too.

For an isolated run, set `DEJAVU_DATA_DIR` (config, log and caches) and `DEJAVU_BUFFER_DIR` (the
segment buffer) to empty folders. The exe tests do this.

### The window (Slint)

The window is [Slint](https://slint.dev) markup in `crates/dejavu/ui/`, compiled by
`crates/dejavu/build.rs` (`slint-build`); there is nothing extra to install. Colors, type, spacing
and radii live in `ui/theme.slint`, the only `.slint` file with hex values. The widgets are built
on Slint primitives, not the std-widgets kit. At run time the window uses femtovg when OpenGL works
and falls back to Slint's software renderer.

The UI tests render the window with the software renderer and write PNGs to
`target/ui-snapshots/`. `cargo test -p dejavu` regenerates them. Look at them after any UI change.
They are build output: never commit anything from `target/`.

## Versions and releases

Releases live on GitLab at <https://gitlab.com/blancodadev/DejaVu/-/releases>. 2.0 ships as a
per-user installer, `DejaVu-Setup-X.Y.Z.exe`; there is no portable exe.

A release is made by hand, from a checkout of the public branch, with `GITLAB_TOKEN` set in that
shell only: `tools/release/release.ps1 -Tag <tag> -Target <sha of that branch's tip>`. GitLab
has no Forgejo runner, so no workflow publishes it. The script uploads the setup, its checksum
and the notices as a generic package, checks each file's size and SHA-256, and only then creates
the release that links to them. `-Forge forgejo` makes the same release on the Forgejo repo
instead, for the update check of shipped 1.5.x builds, which reads that repo's releases list.

- The tag, the `version` in the workspace `Cargo.toml` and the version inside the setup must be
  the same. Bump `Cargo.toml` first.
- A beta `2.0.0-beta.N` is tagged `v2.0.0-beta.N`. GitLab has no prerelease flag, so the update
  check skips a beta by its tag. Its file version is `1.99.N.0`, so 1.x's stale-copy tidy never
  deletes it and a newer beta always compares higher.
- A final `vX.Y.Z` has file version `X.Y.Z.0`. It needs release notes in
  `docs/release-notes/vX.Y.Z.md`.
- Prereleases are `v2.0.0-*` only. The file-version mapping cannot order any other prerelease
  name, so `release.ps1` refuses them.
- Keep fewer than 10 releases newer than the newest final. Clients read
  `/releases?per_page=10`, and a longer run of newer betas would push the final out of view.
- `tools/release/release.ps1 -Tag <tag> -DryRun` prints what a release would do (checks, assets,
  notes) without touching the server. Run it before every release.
- Regenerate `THIRD-PARTY-NOTICES.txt` after any `Cargo.lock` change and commit it:

  ```
  pwsh tools/release/third-party-notices.ps1
  ```

  It reads `cargo metadata --locked --offline --filter-platform x86_64-pc-windows-msvc`, so only
  the crates the Windows exe is built from are listed, and the last section names the crates left
  out. Run `cargo fetch --locked` first on a clean machine. A second run must leave `git status` unchanged.

### The shipped exe and signing

The exe that goes into a release is built so it names no folder of the build PC. Dot-source
`tools/release/release-flags.ps1` in the shell, build with `cargo build --release --locked -p dejavu`,
then run `tools/release/check-binary.ps1 -Path target/release/DejaVu.exe`. It must print `clean`.
`installer/README.md` has the details.

The setup ships unsigned, and signing is off by default. To add a certificate later, pass `-Sign`
and a `-SignCommand` template (or set `DEJAVU_SIGN_COMMAND`) to `tools/installer/build.ps1`. The
same README describes it. `tools/sign.ps1` is only for local self-signed builds.

scoop and winget are paused until GitHub is back; see `packaging/scoop/README.md`.

## Ground rules

- `dejavu-core` has no `windows` dependency. Pure logic goes there, with unit tests; every
  Windows API goes in `dejavu-win`; `dejavu` is the shell (tray, hotkey thread, window).
- A new crate needs a stated reason in the pull request and a license that allows redistributing
  the binary with a notice (MIT, Apache-2.0, BSD, ISC, Zlib and similar).
- `src/` (the C# 1.x code) is the behavioral reference. If 2.0 and 1.x disagree, read the C# and
  say so in the pull request. Do not change `src/`.
- The pure tests make no sound and show no window. Anything that needs a desktop or GPU is `#[ignore]`d
  and prints `SKIP:` when its hardware is missing.
- Every Mutex and RwLock is taken with poison recovery (`com::lock`), no lock is held while
  calling a callback, and worker threads that touch COM run under `panic::contained`. A panic
  must never take down the always-on process.

## Merge requests

- One change per merge request, on GitLab.
- `cargo test --workspace --locked` passes and
  `cargo clippy --workspace --all-targets --locked -- -D warnings` is clean.
- For behavior changes, say what you did and why; a before/after screenshot helps for anything
  visual.

Not sure whether something fits? Open an issue first and ask.

## Legacy 1.x (C#)

The 1.x line is C# on .NET 10. It is in maintenance and builds with:

```
dotnet build src/DejaVu
dotnet run --project tests/DejaVu.Tests
```
