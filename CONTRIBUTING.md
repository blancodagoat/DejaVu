# Contributing

Thanks for wanting to help. Keep it small and simple — that's the whole point of this tool.

## Setup

You need the [.NET 10 SDK](https://dotnet.microsoft.com/download) on Windows.

```
dotnet build src/DejaVu            # build
dotnet run --project tests/DejaVu.Tests   # run the test suite (exit code 0 = pass)
```

## Building the Rust version

DejaVu 2.0 is a Rust rewrite on the `v2-rust` branch: a cargo workspace at the repo root (`crates/dejavu-core`, `crates/dejavu-win`, `crates/dejavu`). The C# code under `src/` stays the behavioral reference.

Prerequisites:

- Rust stable with the `x86_64-pc-windows-msvc` toolchain (`rustup default stable-msvc`).
- Visual Studio Build Tools with the **Desktop development with C++** workload (MSVC and a Windows SDK). Without it, cargo links with whatever `link.exe` is first on `PATH` and fails.

```
cargo test --workspace --locked            # pure tests, no desktop or GPU needed (CI runs these)
cargo build --release --locked -p dejavu   # target/release/DejaVu.exe
```

The capture, encode and media tests need a real desktop and GPU, so they are ignored by default. Run them one suite at a time:

```
cargo test -p dejavu-win --test <suite> --locked -- --ignored --test-threads=1
```

where `<suite>` is one of `foundation`, `native`, `media`, `remux`, `encode`, `engine`, `buffer`, `recovery`, `audio`, `duplication`, `mp4`, `trim`, `imaging`, `gameinfo`, `thumbs`, `shellops`, `player`. A test that prints `SKIP:` did not exercise its path (no hardware AV1, no second GPU, no microphone); don't count it as covered.

The app crate has two more gated sets: its own desktop tests and the whole-exe tests, which run the debug `DejaVu.exe` against temp data dirs (`DEJAVU_DATA_DIR`, `DEJAVU_BUFFER_DIR`) with a pre-written config, so they never touch your real config or autostart:

```
cargo test -p dejavu --bin DejaVu --locked -- --ignored --test-threads=1
cargo test -p dejavu --test exe --locked -- --ignored --test-threads=1
```

Release-mode test runs (the timing checks, the shrink and VMAF suites, release exe tests) use the `test-release` profile: release without LTO, so it links much faster. `--release` is for the shipped exe only:

```
cargo build -p dejavu-win --profile test-release --locked --bin dejavu-probe
cargo test -p dejavu --profile test-release --features test-hooks --test exe --locked -- --ignored --test-threads=1
```

The exe suite includes a soak (`SOAK_MINUTES`, default 10) that saves every 70 s, so it shows a balloon per save; it is silent and never takes the foreground. Every exe test SKIPs while a real DejaVu is running, because they share its single-instance mutex. The `DEJAVU_TEST_*` hooks they use exist only in debug builds.

### The window (Slint)

The window is [Slint](https://slint.dev) markup in `crates/dejavu/ui/`, compiled by `crates/dejavu/build.rs` (`slint-build`); there is nothing extra to install. Colors, type, spacing and radii live in `ui/theme.slint`, the only `.slint` file with hex values. The widgets are built on Slint primitives, not the std-widgets kit. At run time the window uses femtovg when OpenGL works and falls back to Slint's software renderer.

**Snapshots.** The UI tests render the window with the software renderer and write PNGs to `target/ui-snapshots/` (`home.png`, `player.png`, `settings.png`, the title bar states and more). `cargo test -p dejavu` regenerates them. Look at them next to the mockup (`.superpowers/brainstorm/908-1793888911/content/layout-v2.html`, also rendered as `mockup-*.png` by the gated comparison test) after any UI change. They are build output: never commit anything from `target/`.

**Dev builds share state with an installed 1.4.** They read and write the same `%APPDATA%\DejaVu\config.json` and `log.txt`, the same `%LOCALAPPDATA%\DejaVu\buffer`, the same single-instance mutex and the same `HKCU\...\Run\DejaVu` autostart value (or, for an elevated install, its scheduled task). Quit 1.4 before running a dev build, back up `config.json` first, and afterwards check that no `DejaVu.exe` is left running and the Run value is back to what it was. Some gated tests write to the real log too.

Betas are tagged `v2.0.0-beta.N`, matching `version = "2.0.0-beta.N"` in the workspace `Cargo.toml` (bump both together). A beta's file version is `1.99.N.0`, so 1.4's stale-copy tidy never deletes it. Pushing a `v2*` tag makes CI publish `DejaVu.exe` as a GitHub release: a prerelease, not marked latest and not sent to winget when the tag contains `-`; a final `v2.x.y` tag becomes the latest release and is submitted to winget.

## Ground rules

- **No dependencies.** The app is stdlib + Win32 only. General Win32 P/Invoke goes in `src/DejaVu/Native.cs`; capture, encode and audio COM interop stays beside the code that owns it.
- **Stay light.** The pitch is ~8 MB of RAM and under 1 MB to download. Anything that moves those numbers needs a very good reason.
- **Tests run headless.** Logic that doesn't need a live desktop goes in a testable file (see `tests/DejaVu.Tests/Tests.cs` for the pattern) with assertions added there.

## Pull requests

- One change per PR.
- `dotnet run --project tests/DejaVu.Tests` must pass — CI runs it on every push.
- For behavior changes, say what you did and why in the description; a before/after screenshot helps for anything visual.

Not sure whether something fits? Open an issue first and ask.
