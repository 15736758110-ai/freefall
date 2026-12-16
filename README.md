# <picture><source media="(prefers-color-scheme: dark)" srcset="src/brand/wordmark-dark.svg"><img src="src/brand/wordmark.svg" width="234" alt="Freefall"></picture>

[![CI](https://github.com/colonelpanic8/freefall/actions/workflows/ci.yml/badge.svg)](https://github.com/colonelpanic8/freefall/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/rust-edition%202024-orange.svg)](Cargo.toml)
[![Platforms](https://img.shields.io/badge/platform-Linux%20%7C%20Windows%20%7C%20Android-informational.svg)](#supported-environments)

**freefall** is a native Rust client that connects a Linux, Windows, or Android device directly to **OpenAI Skydive's WebRTC wire protocol (`/realtime/sd`)**, rather than wrapping a screenshot API. It streams H.264 video and Opus audio over WebRTC, receives commands on the pre-negotiated SCTP data channel, renders transparent click-through ink annotations on your desktop without stealing keyboard focus, and executes keyboard, pointer, and launcher actions. Ask a question by voice or text and it can highlight a control, draw an explanation on screen, or operate apps directly.

> **Disclaimer:** This is an unofficial client for an undocumented service. You need a signed-in Codex account with Skydive access. Live sessions stream screen video to the service, can interact with windows and signed-in apps, and consume account usage. Close sensitive windows before connecting.

[Watch the Android demo](https://drive.google.com/file/d/1I0YKMxVEWUll_I3lxqzXhACfKHETfMcG/view) · [Watch two spoken requests (desktop)](https://drive.google.com/file/d/11KsSPFSgt5A0PW3ROkW3tcYDNkO2HjT8/view) · [See all demos](https://drive.google.com/drive/folders/1OHyPtXl04xBm7VXD9hBJHuG6OQ30b1xZ)

[**Download Freefall for Linux or Windows**](https://github.com/colonelpanic8/freefall/releases/latest)

---

## Supported environments

| Environment | Screen capture | Click-through ink overlay | Input & hotkeys | Audio (`--mic` / playback) |
|---|---|---|---|---|
| **Linux — Hyprland** *(Wayland)* | `grim` (focused output) | `wlr-layer-shell` + fractional scaling | `hyprctl`, `freefall-wayland`, `wtype`/`ydotool`, launcher (`dms`/`fuzzel`/`rofi`/`wofi`), auto Super shortcut discovery | PulseAudio / PipeWire-Pulse (`pacat`) |
| **Linux — Sway** *(Wayland)* | `grim` | `wlr-layer-shell` + fractional scaling | Compositor-scoped `freefall-wayland` + `wtype` | PulseAudio / PipeWire-Pulse (`pacat`) |
| **Linux — Niri** *(Wayland)* | `grim` (focused output) | `wlr-layer-shell` + fractional scaling | Output-scoped pointer via `freefall-wayland`, virtual keyboard, `wtype`, `niri msg` workspace hotkeys | PulseAudio / PipeWire-Pulse (`pacat`) |
| **Linux — KDE Plasma** *(Wayland)* | XDG Desktop Portal `ScreenCast` + PipeWire (`restore_token`) | `wlr-layer-shell` (`xdg-output` monitor matching + fractional scaling) | Combined `RemoteDesktop` + `libei` (EIS) with D-Bus fallback; KRunner & KWin hotkeys | PulseAudio / PipeWire-Pulse (`pacat`) |
| **Linux — GNOME** *(Wayland)* | XDG Desktop Portal `ScreenCast` + PipeWire (`restore_token`) | Optional GNOME Shell 45–51 extension (`freefall --install-gnome-extension`) | Combined `RemoteDesktop` + `libei` (EIS) with D-Bus fallback; GNOME Overview & workspace hotkeys | PulseAudio / PipeWire-Pulse (`pacat`) |
| **Linux — X11** | `xcap` (primary monitor) | X SHAPE 1.1 with a transparent, input-free window | XTest (`enigo`) | PulseAudio / PipeWire-Pulse (`pacat`) |
| **Windows** *(x86_64)* | `xcap` (primary monitor) | Native Win32 layered window (`WS_EX_LAYERED \| WS_EX_TRANSPARENT`) | `enigo` (SendInput) | Native WASAPI (`cpal`) |
| **Android** *(on-device app, [`android/`](android/))* | Shizuku `UserService` (~100 ms) or Portal fallback (~400 ms) | Two-window native overlay: click-through ink, leader callouts & tap ripples + draggable HUD pill & controls card | Shizuku `UiAutomation` / Portal touch, swipe, typing & nav keys | Native Android WebRTC (`microphone` FGS) + dictation |
| **Android** *(PC via ADB)* | `adb exec-out screencap` (540×1200 portrait) | Not available | `adb shell input` (taps, swipes, ASCII text, nav keys) | — |
| **Sandbox** *(default)* | Built-in synthetic two-button desktop (pure Rust) | Rendered directly into the sandbox stream | Virtual pointer, keyboard, and buttons | Optional |

### Platform notes

- **Niri** requires `WAYLAND_DISPLAY`, a live `NIRI_SOCKET` served by the same process, and the `niri` CLI on `PATH`. Check these with `freefall --doctor`. Capture, ink and pointer input target the output focused at startup, including rotated and flipped outputs. If the focused output is absent or disabled, Freefall selects the first enabled output by name. IPC errors stop setup. Multiple outputs require virtual pointer protocol v2. After each configured `@ff` action Freefall checks the focused output again. For example, map `monitor next` to `["niri", "msg", "action", "focus-monitor-next"]` to switch capture, pointer and ink together. Switching clears ink and keeps the original video dimensions. Mouse focus alone leaves the capture unchanged.
- On **Niri**, the virtual keyboard sends keys to the focused app. Use `Ctrl` for app shortcuts, `hotkey spotlight` for the launcher and configured local actions for workspace changes. Virtual Super chords do not trigger Niri bindings.
- **GNOME Wayland overlay:** GNOME Mutter does not implement `wlr-layer-shell`. Run `freefall --install-gnome-extension` to install or update the click-through ink overlay. The installer reports whether GNOME Shell activated it. If Shell has not discovered it yet, log out and back in, then run `gnome-extensions enable freefall-overlay@freefall.local`. An active extension keeps its old code until the next login. Without the extension, freefall runs cleanly with capture, voice, and input.
- **KDE Plasma & GNOME permissions:** Portal sessions save a single-use `restore_token` under `$XDG_STATE_HOME/freefall/` (mode `0600`) so subsequent connections skip repeating the share dialog.
- **KDE Plasma & GNOME input transport:** Input prefers `libei` (EIS). Because `ConnectToEIS` makes a portal session EIS-only, freefall reopens the session for RemoteDesktop D-Bus input when EIS cannot provide the granted devices. Freefall only uses pointer and keyboard capabilities you grant. A view-only session can still show ink. Denied input never falls back to `ydotool`, `wtype`, or desktop shortcuts. Pass `--portal-input dbus`, set `portal_input = "dbus"` in `config.toml` (or **Settings → General → Portal input** in `--bar`; legacy `session.json` also works) to skip EIS, or `--portal-input eis` to fail instead of falling back.
- **Linux modifiers:** Skydive's `cmd` maps to `Super` on Linux, while `Ctrl` remains the application shortcut modifier.
- **Android (on-device app):** A standalone Kotlin/Compose Android app lives under [`android/`](android/) (`io.github.colonelpanic8.freefall`), published to the self-hosted F-Droid repository at `https://colonelpanic8.github.io/freefall/fdroid/repo` and attached to GitHub Releases as `freefall.apk`. Build and test locally with `just android-check`, or install via `just android-install`. Sign in with ChatGPT device-code login, allow Shizuku (or configure local Portal), and grant "Display over other apps" for the click-through ink overlay and draggable Freefall HUD pill (long-press the bead or pill for live controls).
- **Android (PC via ADB):** Verified on a fresh Android 16 emulator (Settings search, scrolling, drag gestures); physical devices remain untested. Set `ANDROID_SERIAL` to the intended device from `adb devices` before running:
  ```sh
  ANDROID_SERIAL=emulator-5554 freefall --mode android --interactive --timeout 60
  ```
- **Sandbox (default mode):** Running `freefall` with no flags starts a real Skydive session against a synthetic two-button task without sharing your desktop. With `--ui`, `--mic`, or `--interactive`, the sandbox waits for your request instead. Outside planner mode, the microphone is on by default for native desktop sessions when capture is available (`pacat` on Linux); pass `--no-mic` or set `mic = false` in `config.toml` to turn it off.

---

## Quick start

### 1. Try the click-through overlay offline (no account needed)

```sh
# Linux (Nix flake, or replace `nix run . --` with `freefall`)
nix run . -- --mode linux --demo

# Windows
freefall.exe --mode windows --demo
```

This draws sample strokes, labels, and eraser passes over your desktop without reading credentials, opening a network connection, or injecting input. Add `--typewriter` to preview animated replies on Wayland layer-shell desktops.

### 2. Launch the native floating control bar (`--bar`)

```sh
nix run . -- --mode linux --bar
# or on Windows:
freefall.exe --mode windows --bar
```

- Opens as a compact prompt with **Connect**; the prompt widens while focused or holding text, and the chevron expands the toggles, overlay tests, status, **Log**, and **Settings**.
- **Settings** lets you manage your account (**Settings → Account**) and configure theme, reasoning effort, FPS, timeout, session defaults, context, audio defaults, wake-word options, and `@ff` local actions — changes apply live and save automatically to `$XDG_CONFIG_HOME/freefall/config.toml` (`%APPDATA%\freefall\config.toml` on Windows).
- **In-bar Sign-in:** If no account is signed in yet, the bar offers a **Sign in** button directly (browser PKCE OAuth with automatic device-code fallback) without needing a terminal or the `codex` CLI. Manage or sign out from **Settings → Account**.
- The window is transparent around a rounded panel. On Hyprland, add a rule such as `float`, `decorate = false`, `no_shadow`, `no_blur` for class `freefall-bar` so the compositor does not frame it.
- **Test overlay** works offline before connecting.
- **Connect** starts a live session; the button turns into **Cancel** while connecting and **Stop** once connected.
- The mic button next to **Connect** is always visible and on by default outside planner mode. Before a session it picks whether the next session uses the microphone; during a session that started with the microphone it mutes and unmutes it live. A session started without the microphone picks it up on the next **Connect**.
- **System audio** (Linux and Windows) shares everything playing on the default output, including notifications, calls and local speech playback. It is off by default. For desktop sound alone, turn the mic off and use **Connect**. **Wake** sessions always start with the microphone and also share the desktop output if **System audio** is on. Stop the session before changing **System audio**.
- **Wake** toggles offline hands-free voice triggering on or off (off by default): say **“hey freefall”** to start a voice session and **“stop freefall”** to immediately stop it locally, release held input, and clear the overlay.
- Pressing `Esc` twice while the bar is focused immediately stops the session, releases any held input, and clears the overlay.
- Uses a light theme by default; pass `--bar-theme dark` for dark mode.

### 3. Run from the terminal with voice and text (`--mic --interactive`)

```sh
nix run . -- --mode linux --mic --interactive --timeout 300
```

On Linux and Windows, add `--system-audio` to include playback from the default output (PulseAudio or PipeWire-Pulse monitor through `pacat` on Linux, WASAPI loopback on Windows). Freefall leaves the system default devices unchanged. To prevent feedback, avoid playing Skydive responses through the captured output.

With both inputs enabled, Freefall offers a separate Opus track for each source. If the server accepts just one, local speech detection switches that track to your microphone while you speak. Playback resumes after a short pause. Audio skipped during speech is discarded. The log shows which mode the server negotiated.

Wait for `[READY]`, switch to the window you want help with, and speak (“What am I looking at?”, “Show me where to click”) or type in the terminal. On desktop overlays (Wayland layer-shell, X11, GNOME extension, and Windows), `/overlay off` hides the ink locally and `/overlay on` brings it back, including drawings received while hidden (sandbox and `--no-overlay` modes report that toggling is unavailable). Use `/clear` to erase ink and `/quit`, `EOF`, or `Ctrl+C` to disconnect. The default terminal time limit is 35 seconds (unlimited in `--bar` and `--ui`). Add `--no-overlay` if you want Skydive to draw directly inside a paint app without the annotation layer.

The native Rust transport prints `[SKYDIVE TEXT]` for replies, `[SKYDIVE CLEAR]` to cancel speech when a reply is erased, cleared, or the session resets, and a single `[DISCONNECTED]` line when the data channel or remote session closes. Wrappers can read these lines from stdout. Chrome sessions omit them.

Live tests used a synthetic voice routed into a private microphone and received text ink and drawing commands (no incoming speech audio packets were observed). Optional local label readback is available with `--speak-labels` (eSpeak NG on Linux, Windows Speech API on Windows).

### 4. Optional Chrome control page (`--ui`)

```sh
nix run . -- --mode linux --ui --timeout 300
```

Open the printed loopback URL in Chrome or Chromium. **Test Overlay** and **Clear Overlay** work offline. The desktop preview starts hidden to avoid infinite mirror capture (**Show Preview** reveals it). Use **Cancel** / **Stop** to end a session while keeping the control page open for reconnection.

---

## Install

Download the package for your `x86_64` system from the [latest GitHub Release](https://github.com/colonelpanic8/freefall/releases/latest).

### Prebuilt Linux packages

- **Ubuntu / Debian (`.deb`)**:
  ```sh
  sudo apt install ./freefall_*_amd64.deb
  ```
- **Fedora / RHEL / openSUSE (`.rpm`)**:
  ```sh
  sudo dnf install ./freefall-*.x86_64.rpm
  ```
- **Single-file AppImage**:
  ```sh
  chmod +x Freefall-*-x86_64.AppImage
  ./Freefall-*-x86_64.AppImage
  ```
- **Arch Linux (AUR [`freefall-bin`](https://aur.archlinux.org/packages/freefall-bin))**:
  ```sh
  yay -S freefall-bin
  # or: paru -S freefall-bin
  ```
- **Nix Flake**:
  ```sh
  nix run github:colonelpanic8/freefall -- --mode linux --bar
  ```

### Prebuilt Windows installer & packages

Windows releases statically link the Microsoft Visual C++ runtime (`+crt-static`), so no separate Visual C++ Redistributable (`VCRUNTIME140.dll`) installation is required.

- **Windows installer (recommended, `Freefall-*-x86_64-setup.exe`)**: Double-click to install for your user (no administrator prompt required) or choose all-users installation. Bundles `freefall.exe` and `freefall-rtc.exe`, creates a Start Menu shortcut, registers `App Paths`, and optionally adds `freefall` to `PATH`. Silent installs support `/VERYSILENT /CURRENTUSER` or `/VERYSILENT /ALLUSERS`.
- **Scoop**:
  ```powershell
  scoop install https://github.com/colonelpanic8/freefall/releases/latest/download/freefall.json
  ```
  Installs the portable archive, shims `freefall.exe` onto `PATH` (keeping `freefall-rtc.exe` alongside it), and creates a Start Menu shortcut.
- **WinGet manifests (`freefall-*-winget.zip`)**: Each release attaches ready-to-validate multi-file WinGet manifests (`colonelpanic8.Freefall`) targeting both per-user and per-machine scopes of the Inno Setup installer.
- **Portable `.zip` (`freefall-*-windows-x86_64.zip`)**: Extract and double-click `freefall.exe` to open the control bar (keep `freefall-rtc.exe` in the same folder). Or launch from PowerShell:
  ```powershell
  .\freefall.exe --mode windows --bar
  ```

Verify any downloaded release artifact against the attached `SHA256SUMS` file (`sha256sum -c SHA256SUMS` on Linux or `Get-FileHash` on Windows).

The [release workflow](.github/workflows/release.yml) publishes automatically when a push to `main` contains a new version in `Cargo.toml`. It creates the version tag and uploads the packages and `SHA256SUMS` to GitHub Releases.

### Build from source

freefall builds with a standard stable Rust toolchain (1.85+ for Rust edition 2024), `curl`, `tar`, `patch`, and the native headers for OpenH264 and Opus. Ink and sandbox rendering are pure Rust (`tiny-skia` + `cosmic-text`) and do **not** require Cairo or Pango.

#### Linux

Install system build dependencies:

- **Ubuntu / Debian**:
  ```sh
  sudo apt-get update && sudo apt-get install -y \
    build-essential nasm pkg-config libclang-dev \
    libopus-dev libpipewire-0.3-dev \
    libwayland-dev libxkbcommon-dev libxcb1-dev libegl-dev libgbm-dev libdrm-dev \
    libgl-dev libx11-dev libxcursor-dev libxi-dev libxrandr-dev
  ```
- **Arch Linux**:
  ```sh
  sudo pacman -S --needed base-devel nasm pkgconf clang \
    opus libpipewire wayland libxkbcommon libxcb libglvnd mesa libdrm \
    libx11 libxcursor libxi libxrandr
  ```
- **Fedora**:
  ```sh
  sudo dnf install -y \
    gcc gcc-c++ nasm pkgconf-pkg-config clang-devel \
    opus-devel pipewire-devel \
    wayland-devel libxkbcommon-devel libxcb-devel libglvnd-devel mesa-libgbm-devel libdrm-devel \
    libX11-devel libXcursor-devel libXi-devel libXrandr-devel
  ```

Prepare the patched `webrtc-sctp` crate in `.deps/webrtc-sctp` (applying [`reserve-stream-zero.patch`](reserve-stream-zero.patch)) and compile all three binaries:

```sh
./scripts/prepare-deps.sh && cargo build --release --locked --bins
```

This produces `target/release/freefall`, `target/release/freefall-rtc`, and `target/release/freefall-wayland`. Keep the two helper binaries next to `freefall` when moving or installing them.

On Hyprland, Freefall uses `hyprctl` to position the cursor and prefers the bundled `freefall-wayland` helper for clicks, scrolling and shortcuts. If the helper cannot initialize, clicks and scrolling fall back to `ydotool`, which requires a running `ydotoold`. Super shortcuts still require the helper. Install `wtype` for text entry.

Optional runtime tools on `PATH`: `pacat` (`pulseaudio-utils` / `pipewire-pulse`) for `--mic` and audio playback; `espeak-ng` for `--speak-labels`; `grim`, `wtype`, and a launcher (`fuzzel`, `rofi`, or `wofi`) for Hyprland, Sway, and Niri. Hyprland also supports `dms`. GNOME and KDE Plasma Wayland use XDG Desktop Portals and PipeWire directly.

#### Windows

Install Rust (`x86_64-pc-windows-msvc`), Visual Studio C++ Build Tools, CMake, NASM, and Git for Windows:

```powershell
pwsh -File scripts\prepare-deps.ps1
$env:CMAKE_POLICY_VERSION_MINIMUM = "3.5"
cargo build --release --locked --target x86_64-pc-windows-msvc --bin freefall --bin freefall-rtc
```

[`.cargo/config.toml`](.cargo/config.toml) enables static MSVC CRT linking (`+crt-static`) for `x86_64-pc-windows-msvc` so the resulting binaries do not require the Visual C++ Redistributable. Keep `freefall-rtc.exe` next to `freefall.exe`.

---

## Configuration: shortcuts, custom context, and `@ff` actions

### Config file (`config.toml` with `session.json` fallback) & Hyprland shortcuts

Freefall reads persistent defaults from `$XDG_CONFIG_HOME/freefall/config.toml` (default `~/.config/freefall/config.toml`, or `%APPDATA%\freefall\config.toml` on Windows), falling back to `session.json` in the same directory if `config.toml` does not exist. You can pass `--config FILE` (or `--session-config FILE`) to load and save a specific `.toml` or `.json` file.

You can edit `config.toml` directly or use the **Settings** panel in `--bar`, which validates changes, applies non-overridden defaults live, and writes `config.toml` automatically. **Settings** always edits the persistent config file independently of one-shot CLI flags (such as `--context`, `--mic`, `--no-overlay`, `--portal-input`, or `--no-wake-word`): explicit CLI flags are never saved into `config.toml` and keep precedence for the current run across saves and reloads.

On Hyprland, freefall reads `hyprctl -j binds` automatically on each connection and shares up to 16 KiB of described `Super` shortcuts with Skydive, preferring simpler chords. It omits command arguments, Lua callbacks, submaps, mouse bindings, and shortcuts without descriptions.

Disable shortcut discovery with `--no-hyprland-bindings`, the **Shortcuts** toggle in `--bar`, or `hyprland_bindings = false` in `config.toml` (CLI flags always override config file defaults).

By default freefall shares the focused Hyprland monitor on Linux or the primary monitor on Windows. Pass `--monitors all`, set `monitors = "all"` in `config.toml`, or pick **all** in the `--bar` Settings menu (or quick **Monitor** chip on Windows) to share every active monitor as one image in its physical layout, including monitors at negative coordinates and mixed-DPI Windows displays. Skydive is told where each display sits in the image, and ink is drawn on a dedicated overlay window/layer on every monitor. The image stays 720 pixels tall, so each display gets fewer pixels than it would when shared alone. You can also target a specific monitor by 1-based index, device/output name, or Windows friendly name (for example `--monitors 2`, `--monitors DISPLAY2`, `--monitors DP-2`, or `monitors = "DISPLAY2"` in `config.toml`; run `freefall --probe` on Windows to list connected monitors).

Pass `--context 'Keep answers brief.'` for extra instructions, `--prompt '...'` for the initial request, or save defaults in `$XDG_CONFIG_HOME/freefall/config.toml`:

```toml
bar_theme = "dark"
reasoning_effort = "low"
fps = 10.0
mic = true
overlay = true
typewriter = false
hyprland_bindings = true
monitors = "focused"
auto_connect = false
context = "Use my terminal binding for a new terminal. Ask before closing windows."

[wake_word]
enabled = false
start_phrases = ["hey freefall"]
stop_phrases = ["stop freefall"]
threshold = 0.25
chimes = true
```

Reply text appears immediately by default. To reveal it progressively on Wayland layer-shell desktops, turn on **Settings → General → Typewriter animation** in the bar, set `typewriter = true`, or pass `--typewriter`. The toggle applies to the current overlay and future sessions. Turning it off finishes the current reply. Use `--no-typewriter` for instant replies. On X11, the GNOME Shell extension, Windows and the sandbox, replies always appear immediately. The setting leaves speech and local action results unchanged.

### Advanced · parent-directed sessions (`--planner`)

Open **Planner** beside **Context** in the expanded bar and turn on **Direct Skydive** before connecting, or use `--planner` for one run. Type a goal in the bar, `--interactive` terminal, `--ui` page or `--prompt`. A parent Codex model decides what to do next and checks the result. Skydive waits for a directive, chooses individual actions and reports back. Each parent turn uses **additional Codex quota**.

```sh
freefall --mode linux --interactive --timeout 1800 --planner \
  --prompt 'Review the open queue and identify the three most urgent items.' \
  --planner-instructions 'Keep the queue read-only. Verify each item before summarizing.'
```

The **Planner** pane in the bar and Chrome shows the goal, latest correction, active directive, follow-up message and four most recent reports. Reports carry their directive number. **Received** means Skydive acknowledged delivery. Look for a report or the parent's final summary to see what happened. Collapse the pane to keep just the summary and pause control.

Type corrections or answer the parent in the same box. A correction puts Skydive on hold until the parent sets a new directive. **Pause** suspends work and queues typed updates for the parent. **Resume** asks it to reassess the screen. You can also type `/planner pause`, `/planner resume` or `/planner status`. Disconnect to end streaming.

Change **Review every** in the pane while connected. Clicking the interval beside **Pause** also opens the pane in the bar. Choose a preset or enter 5–3600 seconds. Both interfaces save your preference. The default is 15 seconds. Skydive reports can bring a review forward to five seconds after the last review started. Turn off earlier reviews to keep a fixed interval.

For a temporary change, type `/planner interval 30` and `/planner reports off` during a session. Use `/planner reports on` to restore earlier reviews. Typed corrections always request an immediate review.

<details>
<summary><strong>Planner configuration and data sharing</strong></summary>

Save the parent's standing instructions in **Settings → Planner → Persistent meta prompt** or in `config.toml`. Freefall includes them in every parent turn. Task memory lasts for one goal.

```toml
[planner]
enabled = true
model = "gpt-6.3-astra"
interval_seconds = 15
review_on_report = true
use_audio_settings = false
instructions = "Keep track of milestones. Check the screen before declaring success."
```

- To start with a fixed 30-second interval, pass `--planner-interval 30 --planner-review-on-report false`. Command-line overrides apply at the start of each connection. Use `--planner-model`, `--planner-instructions` (alias `--planner-meta-prompt`) or `--no-planner` to override other defaults.
- Microphone, system audio and wake-word defaults are off in this mode. Opt in with the pre-connection controls, explicit native audio flags, or `use_audio_settings = true` to inherit ordinary settings. Audio goes to Skydive only. Type any changes the parent should act on.
- The parent receives a shared frame, your goal, recent updates, context and session notes, plus Skydive reports, recent labels and ink replies, and a summary of command types and outcomes. Screenshots can contain sensitive information. The planner gets no raw keystrokes or audio.
- Reviews stop while paused or waiting for your answer. A review error pauses work for retry. A blocked safety check or denied confirmation ends the goal.
- See the [protocol notes](docs/protocol.md#parent-directed-sessions) for the tools, acknowledgment and feedback details.

</details>

### Hands-free wake word (`--wake-word` and **Wake** toggle)

Freefall includes an optional pure-Rust offline keyword spotter (streaming Zipformer KWS via `tract-onnx`, no external C++ runtime) so you can start and stop live voice sessions completely hands-free:

- **Default state:** Off by default. Enable live from the **Wake** toggle on `--bar`, configure it permanently in **Settings**, pass `--wake-word` on the CLI, or enable it in `$XDG_CONFIG_HOME/freefall/config.toml` (`%APPDATA%\freefall\config.toml` on Windows; legacy `session.json` is also supported):
  ```toml
  wake_word = true
  ```
  Or customize the phrases, threshold, chimes, or offline model path:
  ```toml
  [wake_word]
  enabled = true
  start_phrases = ["hey freefall"]
  stop_phrases = ["stop freefall"]
  threshold = 0.25
  chimes = true
  ```
- **Standby vs. live:** In standby, microphone audio is processed strictly locally (no video capture or network session). Saying **“hey freefall”** plays a wake chime and connects a live `--mic` session (followed by a ready chime on `session.created`). Saying **“stop freefall”** at any time immediately stops the session locally (same emergency teardown as `Esc Esc`), plays a stop chime, and returns to standby. You can also ask Skydive to hang up (`computer.hangup`).
- **Headless standby mode:** Run `freefall --mode linux --wake-word` (or `--no-wake-word` to override `config.toml` / `session.json`). Override phrases on the CLI with `--wake-phrase`, `--stop-phrase`, `--wake-threshold`, `--no-wake-chimes`, or `--wake-model-dir`.
- **Offline model cache:** The first time wake-word mode is enabled, freefall downloads and SHA-256 verifies the ~17 MB `sherpa-onnx-kws-zipformer-gigaspeech-3.3M-2024-01-01` model into `$XDG_DATA_HOME/freefall/models/` (`%LOCALAPPDATA%\freefall\models\` on Windows). Pass `--wake-model-dir` or `FREEFALL_WAKE_MODEL_DIR` for pre-staged offline installs.

Inspect the exact generated instructions locally without authenticating or streaming:

```sh
freefall --mode linux --print-context
```

### Named local actions (`@ff`)

On Linux or Windows with an active overlay, you can expose a fixed allowlist of local commands in `config.toml` (under `[actions.<name>]`, manageable from **Settings → Actions** in `--bar`) or legacy `session.json` (see [examples/hyprland.json](examples/hyprland.json)):

```sh
freefall --mode linux --config examples/hyprland.json --print-context
freefall --mode linux --bar --config examples/hyprland.json
```

Each action maps an exact name and short description to a fixed `argv` array. When Skydive sends `@ff os` as a single typing command, freefall runs that exact command (never accepting extra arguments), logs the action name locally, and composites up to 512 bytes of stdout or an error only into the video sent to Skydive. The desktop overlay stays unchanged. Commands time out after 3 seconds, and `@ff` actions stay disabled under `--no-overlay`.

> **Security note:** Configured actions run automatically as your user and their stdout is sent to Skydive in outbound video even though it does not appear on your desktop. Only add commands you trust to run repeatedly, and keep sensitive information out of descriptions and command output.

---

## Diagnostics, authentication, and tracing

- **Diagnostics (`--probe` / `--doctor`):** Checks installed helper binaries, display session, `wlr-layer-shell`, XDG Desktop Portal `ScreenCast` / `RemoteDesktop` (`ConnectToEIS`), GNOME overlay extension status, local tools, and Codex/Skydive account endpoints without starting a WebRTC session or capturing the screen:
  ```sh
  freefall --probe
  ```
- **Authentication (`--login` & in-bar Sign in):** Sign in natively with ChatGPT OAuth (browser PKCE with automatic device-code fallback) directly from `--bar` (**Sign in** / **Settings → Account**) or `freefall --login` without requiring the `codex` CLI. Tokens are saved privately in `$XDG_STATE_HOME/freefall/auth.json` (mode `0600` on Linux/Unix) or `%LOCALAPPDATA%\freefall\auth.json` on Windows and refresh automatically. Signaling resolves credentials in order from `FREEFALL_ACCESS_TOKEN`, Freefall's stored sign-in, `$CODEX_HOME/auth.json` / `~/.codex/auth.json`, or a `codex app-server` fallback. Neither `freefall-rtc` nor the Chrome UI ever receives the OAuth token.
- **Session traces (`--trace`):** Appends timestamped events, command results, and audio stats to a mode-`0600` JSONL file. Traces can contain prompts, labels, typed text, and session IDs—keep them private. See [docs/protocol.md](docs/protocol.md) for wire protocol and transport details.

---

## Develop and verify

The package builds three binaries on Linux (`freefall`, `freefall-rtc`, `freefall-wayland`) and two on Windows (`freefall.exe`, `freefall-rtc.exe`). Acceptance drivers live under `examples/`.

Enter the Nix dev shell at the checkout root (or run `./scripts/prepare-deps.sh` / `just prepare-deps` outside Nix), then run:

```sh
direnv allow
direnv exec . just check
direnv exec . just build-native
nix build
```

Without direnv, use `nix develop --command just check`. Additional offline verification targets:

- `just test-headless` — exercises real apps, typing, click-through ink, and overlay cleanup inside an isolated headless Sway compositor.
- `just test-ui` — exercises Chrome control-page cancellation and reconnection (requires Chrome or Chromium on `PATH`).
- `just test-audio` — verifies Opus WebRTC loopback against a private audio sink.

The following examples **start live metered Skydive sessions** inside an isolated compositor, temporary app profiles, and virtual audio devices (sharing the host filesystem and network):

```sh
just test-live --web guide --record
just test-live --conversation --record
just test-live --paint lake --record
just test-live --web haiku --record
```
