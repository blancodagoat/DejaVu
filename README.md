<div align="center">

<img src="assets/logo.png" width="96" alt="">

# DejaVu

### Your last few minutes, always recorded. One key saves them.

**Like ShadowPlay, except it does not turn itself off, survives crashes,<br>and keeps each app's audio where you want it.**

`any GPU` · `no account` · `no uploads` · `no telemetry`

<a href="https://blancodagoat.dev/video/dejavu-2.mp4"><img src="assets/trailer.jpg" width="760" alt="Play the DejaVu 2.0 video (42 seconds)"></a>

</div>

---

## How it works

1. **A tray icon** shows that your screen is being buffered. It starts with Windows and stays on.
2. **Something worth keeping happens.**
3. **Press <kbd>Alt</kbd>+<kbd>F10</kbd>** and `eldenring_2026-08-11_224513.mp4` lands in `Videos\DejaVu`. A short chime plays and a balloon confirms it; clicking the balloon opens the file. Windows hides balloons while a game is fullscreen, so the chime is the confirmation you get mid-match.

You do not have to wait for the buffer to fill: press the key ninety seconds after launch and you get a ninety-second clip.

Press <kbd>Alt</kbd>+<kbd>F11</kbd> for a screenshot instead: the current frame lands next to your clips as `eldenring_2026-08-11_224513.png`, with the same chime and balloon. It shows in the window next to your clips; open it to view, copy, star or delete it.

Open the window from the tray to browse your clips. It has four pages: Clips, Starred, Games and Settings.

<img src="assets/screenshot.png" width="760" alt="The Clips home: a grid of saved clips with game names, lengths and thumbnails">

**Get it:** `DejaVu-Setup-<version>.exe` from the [latest release](https://github.com/blancodagoat/DejaVu/releases/latest). Setup installs for your user only, needs no administrator rights and puts DejaVu in `%LOCALAPPDATA%\Programs\DejaVu`.

The setup is not code-signed yet, so Windows SmartScreen warns about an unknown publisher. Choose More info, then Run anyway. Uninstalling leaves your clips and settings where they are.

### Upgrading from 1.x

Run the 2.0 setup. It asks before it closes a running DejaVu, and it never kills a process. 2.0 reads the same `%APPDATA%\DejaVu\config.json` that 1.x wrote, so your settings carry over. If the autostart entry pointed at an old 1.x copy, setup offers to delete that copy, and it leaves the clips folder alone. Quit 1.x before you start 2.0 by hand: both use the same single-instance lock.

---

## New in 2.0

- Per-app audio. Every app is Off, Mix or Own, from the tray or from Settings.
- Discord is off by default and never goes into the main mix. Its own track is a switch you turn on.
- Separate tracks, at most six per clip.
- Per-game profiles for frame rate and quality.
- HDR for a game whose profile turns it on.
- The window, the hotkey dialog and the corner indicator are never in a clip.
- A screenshot hotkey (<kbd>Alt</kbd>+<kbd>F11</kbd>, or None to turn it off) saves the current frame as a PNG in the clips folder.
- Shrink for new clips only. Clips you saved before are left as they are.

---

## What it cannot do

- Windows sounds leave track 1 while any app is kept out of it.
- Discord in a browser tab is recorded with the browser, because DejaVu tells apps apart by process.
- Audio played in exclusive mode, or protected audio, is never heard by the recorder, so it is not in the clip.

---

## Compared with other recorders

| The usual pain | DejaVu |
|---|---|
| ShadowPlay turns itself off silently, so you press the key and nothing was recording | Always on. If capture breaks it falls back to the main display, keeps going and tells you |
| OBS makes you remember to start the buffer every session | Buffering starts the moment the app launches, including at boot |
| A crash eats your clip, because RAM buffers lose everything | The buffer lives on disk in crash-safe segments. After a crash, the next launch saves what survived |
| Quitting throws away the last minutes | On an orderly exit with something buffered, DejaVu saves the buffer as an `_emergency` clip. 1.x cleared the buffer on exit |
| Discord pings and voice chat leak into shared clips | Discord is recorded on no track. Recording it on its own track is a switch you turn on |
| One mixed audio track, so you cannot cut the game from the voice chat | Per-app audio: each app is Off, Mix or Own. Own puts it on its own track |
| Clips get names like `Replay_2024_final(3).mp4` | Clips are named after the game that was on screen |

---

## Audio, app by app

The clip's first track is the mix, and it is the one most players play. Per-app audio lets you decide app by app, from the tray (App audio) or from Settings, Apps:

| Setting | What the clip gets |
|---|---|
| Off | The app is kept out of the clip |
| Mix | The app is in the first track, mixed with the rest |
| Own | The app gets a track of its own, so an editor can mute it or keep it |

A clip can carry up to 6 audio tracks, and players that handle separate tracks let you pick between them. An output device you add under "Also record these outputs" can get its own track as well. Discord stays out of every track until you turn on "Record Discord on its own track"; it never goes into the first track.

Sound timing is measured against the video, not assumed:

- With an app kept out of track 1, the first track's onset was off by at most 0.06 ms in 60 runs.
- A sound inside a stream that is already running is held to 3 ms and read 0 ms in 11 runs.
- A sound that opens a stream of its own can start late. The Game track measured 4 to 6 ms in 11 runs and a device track 0 to 11 ms. The tests hold that case to 19 ms.

---

## What you can change

Everything is in the window under Settings, and the tray menu has the actions you use mid-game: Open DejaVu, Save now, Save screenshot, Pause buffering, App audio, Open clips folder and Exit.

| Section | Options |
|---|---|
| Recording | Buffer length, quality, frame rate, capture target (Auto follows your game, any monitor, or one window), and the capture method |
| Audio | System audio, microphone (off by default), Discord on its own track (off by default), captured app audio only, and the per-app list |
| Apps | Which apps are Off, Mix or Own, and which extra outputs to record |
| Saving | The save hotkey, the screenshot hotkey, the save sound, the corner indicator, the replays folder, and shrinking clips while the PC is idle |
| Startup and updates | Start with Windows, notify about new versions (off by default), check for updates |
| Administrator | Restart as administrator, for games whose anti-cheat takes the hotkey away |
| Games | Frame rate, quality and HDR per game |
| About | Version, third-party notices, "Built with [Slint](https://slint.dev)" |

> **Yellow border on Windows 10?** Windows draws it around anything that is being captured, and
> it has no setting for it. Switch *Capture method* to Desktop Duplication in Settings, Recording.
> It records whole displays rather than single windows and draws no border.

> **Numpad keys:** a hotkey can use the numpad (NumPad0 to NumPad9, Multiply, Add, Subtract,
> Decimal, Divide). With NumLock off, the numpad sends Home, End, the arrows and the other
> navigation keys instead, so a NumPad hotkey only fires with NumLock on.

> **Admin games:** if the hotkey stops working while a game with anti-cheat has focus, use
> *Restart as administrator* once. That is a Windows rule: a normal process does not
> receive hotkeys while an elevated window has focus.

---

## Shrinking saved clips

While the PC is idle, DejaVu can re-encode a saved clip to AV1 and keep the result when it is smaller. Otherwise it keeps the original. It applies to new clips only. On real game footage at High, 1080p60, the re-encode saved 51, 80, 91 and 86 percent of the file size. At Medium, at Low and at 1440p some clips came out no smaller, and those kept the original. Turn it off in Settings, Saving.

---

## What it costs

Measured on the release build of `2.0.0-beta.1`, on an idle desktop:

| | Measured |
|---|---|
| Installed exe | 27.5 MB |
| Setup, `DejaVu-Setup-2.0.0-beta.1.exe` | 10.2 MB |
| Working set while buffering | 150 MB (median of 60 one-second samples) |
| Private bytes while buffering | 229 MB (median of the same samples) |
| CPU while buffering | 6.2 % of one core (mean over 59 s) |
| Codec | AV1, 1920x1080 at 60 fps, on an RTX 4070 SUPER |

The PC was an idle desktop on a 2560x1440, 144 Hz display with nothing moving on screen, so the working set and CPU are for that case. Games and busy screens raise them, and an in-game figure has not been measured yet. The 60-second clip that run saved on exit held 12 video frames, because the screen did not change.

There is no overlay and no background service. On GPUs with hardware AV1 (RTX 40, RX 7000, Arc) it records AV1. Everywhere else it uses H.264, and it switches to H.264 on its own mid-session if the encoder's AV1 output cannot be read back.

---

<details>
<summary><b>How it works under the hood</b></summary>

<br>

- The capture engine is DejaVu's own. Frames go to a hardware encoder through Media Foundation, AV1 where the GPU can and H.264 otherwise. Two sources feed it: Windows.Graphics.Capture by default, and DXGI Desktop Duplication for displays where the Windows 10 border has to go.
- The encoder rotates between one-minute fragmented-MP4 segment files and deletes old ones, which keeps disk use flat. Killing the power mid-write still leaves playable files.
- Saving stitches the segments covering your window into one standard MP4. It is a lossless remux with no re-encode.
- Segments on disk at launch mean the last session died. They are stitched into a `recovered_*.mp4` clip automatically and you get a balloon. A recovered clip that does not decode is discarded rather than handed to you.
- If a capture source delivers zero frames, the buffer drops to the main display and says so. A sleeping or locked screen idles until you are back.
- Audio is encoded to AAC live and muxed per segment. The route each session took is written to the log.
- Everything the app does gets a line in `%APPDATA%\DejaVu\log.txt`.
- The window is built with [Slint](https://slint.dev). The AV1 encoder is SVT-AV1. `THIRD-PARTY-NOTICES.txt` lists everything the exe includes.

</details>

<details>
<summary><b>Privacy</b></summary>

<br>

- The buffer lives in `%LOCALAPPDATA%\DejaVu\buffer`. After a crash it becomes your recovered clip. On a clean exit DejaVu saves it as an `_emergency` clip.
- Nothing leaves your machine: no uploads, no account, no telemetry. The one network call is opt-in. With "Notify about new versions" on, DejaVu asks github.com for the latest release about two minutes after launch and every 6 hours after that, and that server sees your IP. "Check for updates" asks once, when you click it.
- Failure balloons offer "click to report". The click copies a short report (the log tail, usernames scrubbed) to your clipboard for you to paste or close. The app itself sends nothing.
- Pause buffering from the tray at any time. The microphone is off unless you turn it on.

</details>

<details>
<summary><b>Files and config</b></summary>

<br>

| Where | What |
|---|---|
| `Videos\DejaVu` | your saved clips |
| `%APPDATA%\DejaVu\config.json` | settings, shared with 1.x. Missing keys fill themselves in |
| `%APPDATA%\DejaVu\apps.json` | the per-app audio choices (Off, Mix or Own) |
| `%APPDATA%\DejaVu\window.json` | the window's size and position |
| `%APPDATA%\DejaVu\log.txt` | the log |
| `%LOCALAPPDATA%\DejaVu\buffer` | the rolling buffer |

To run DejaVu against other folders, for a test, set `DEJAVU_DATA_DIR` and `DEJAVU_BUFFER_DIR`.

</details>

<details>
<summary><b>Building and tests</b></summary>

<br>

```
cargo build --release --locked -p dejavu   # target/release/DejaVu.exe
cargo test --workspace --locked            # pure tests, no desktop or GPU needed
```

The capture, encode and audio suites need a desktop and a GPU and are ignored by default. [`CONTRIBUTING.md`](CONTRIBUTING.md) lists every suite, how to run it, and the Rust, MSVC, NASM and CMake setup. The 1.x C# code stays in `src/` as the behavioral reference.

</details>

<details>
<summary><b>Icons and brand files</b></summary>

<br>

Every icon and brand file is generated from the geometry in one stdlib-only script:

```
python tools/make-icons.py              # writes into assets/
python tools/make-icons.py --out DIR    # or anywhere else, to compare
```

It writes `assets/app.ico`, the tray icons for light and dark taskbars and their recording twins, `assets/logo.png`, and the SVG masters in `assets/brand/`. Sizes up to 64 are hand-tuned pixel cuts (the `TRAY` and `TILE` tables), not downscales. Change the mark there, never by editing the generated files. Usage rules are in [`assets/brand/guidelines.md`](assets/brand/guidelines.md).

</details>

---

<div align="center">

**[MIT license](LICENSE)**

</div>
