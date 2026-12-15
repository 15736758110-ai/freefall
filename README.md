# freefall

[![CI](https://github.com/colonelpanic8/freefall/actions/workflows/ci.yml/badge.svg)](https://github.com/colonelpanic8/freefall/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/rust-edition%202024-orange.svg)](Cargo.toml)
[![Linux Wayland](https://img.shields.io/badge/platform-Linux%20Wayland-informational.svg)](#enable-computer-control)

freefall is a native Rust client that connects a Linux desktop directly to **OpenAI Skydive's actual WebRTC wire protocol (`/realtime/sd`)**, rather than wrapping a public screenshot API. It streams H.264 video and Opus audio over WebRTC, receives commands on the pre-negotiated SCTP data channel, and renders annotations on a click-through Wayland layer-shell overlay that does not take keyboard focus. Ask a question by voice and it can write an answer, draw a box around a control, or erase a mark. You can separately give the session permission to type, click, drag and launch apps.

This is an unofficial client for an undocumented service. You need a signed-in Codex account with Skydive access. A live session sends screen video to the service and consumes account usage, including when keyboard and mouse input are disabled.

[Watch two spoken requests](https://drive.google.com/file/d/11KsSPFSgt5A0PW3ROkW3tcYDNkO2HjT8/view) · [See the browser, editor and drawing demos](https://drive.google.com/drive/folders/1OHyPtXl04xBm7VXD9hBJHuG6OQ30b1xZ)

## Try the overlay without an account

Test the transparent, click-through Wayland annotation layer locally without signing in or opening a network connection:

```sh
nix run . -- --mode linux --demo
```

Or launch the native floating Rust desktop control bar (no Chrome tab needed; press `Esc` twice to stop and clear):

```sh
nix run . -- --mode linux --bar
```

The bar floats on tiling compositors and uses a light theme. Pass `--bar-theme dark` for the dark one.

## Ask by voice and get an overlay

Run from the checkout on a Wayland desktop with Nix flakes enabled, or use `target/release/freefall` after following [Build without Nix](#build-without-nix). freefall uses the default PulseAudio or PipeWire-Pulse microphone. Close sensitive windows before connecting.

```sh
nix run . -- --mode linux --mic --interactive --timeout 300
```

Wait for `[READY]`, switch to the app you want to talk about, and ask “What am I looking at?” or “Show me where to click.” The terminal also accepts typed requests. Use `/clear` to erase ink and `/quit`, EOF or Ctrl+C to disconnect. The example stops after five minutes. The default terminal limit is 35 seconds.

Live tests used a synthetic voice routed into a private microphone. The service answered with text ink and drawing commands. We observed no incoming speech packets. Local eSpeak NG readback is available with `--speak-labels` and off by default.

## Build without Nix

freefall builds with a standard stable Rust toolchain (1.85+ for Rust edition 2024), `curl`, `tar`, `patch`, and the native headers for OpenH264, Opus and Linux Wayland/X11. Ink and sandbox rendering are pure Rust (`tiny-skia` + `cosmic-text`) and do not require Cairo or Pango.

Install system build packages for your distribution:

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

### Build on Windows

Install Rust (`x86_64-pc-windows-msvc`), Visual Studio C++ Build Tools, CMake, NASM, and Git for Windows, then prepare the patched `webrtc-sctp` crate and build `freefall.exe` and `freefall-rtc.exe`:

```powershell
pwsh -File scripts\prepare-deps.ps1
$env:CMAKE_POLICY_VERSION_MINIMUM = "3.5"
cargo build --release --locked --bin freefall --bin freefall-rtc
```

Keep `freefall-rtc.exe` next to `freefall.exe`. Test the click-through Win32 layered overlay without an account using `target\release\freefall.exe --mode windows --demo`, launch the floating control bar with `--mode windows --bar`, or connect with WASAPI audio (`--mode windows --mic --play-audio --interactive`). Add `--live-input` to enable Windows pointer/keyboard input (`enigo`).

Prepare the patched `webrtc-sctp` crate in `.deps/webrtc-sctp` (applying [`reserve-stream-zero.patch`](reserve-stream-zero.patch)) and compile all three Rust binaries:

```sh
./scripts/prepare-deps.sh && cargo build --release --locked --bins
```

This produces `target/release/freefall`, `target/release/freefall-rtc`, and `target/release/freefall-wayland`. Keep the two worker binaries next to `freefall` when moving or installing them, then run `target/release/freefall` with any of the flags shown below (for example `target/release/freefall --mode linux --mic --interactive --timeout 300`).

For Linux Wayland sessions, install the runtime tools you need on `PATH`: `grim` for screen capture, `pacat` (from `pulseaudio-utils` / `pipewire-pulse`) for `--mic` and audio playback, `wtype` / `ydotool` (with `ydotoold`) / `fuzzel` for `--live-input` on Hyprland, and `espeak-ng` for optional `--speak-labels`.

## Use the controls in Chrome

```sh
nix run . -- --mode linux --ui --timeout 300
```

Open the printed loopback URL in Chrome or Chromium. **Test Overlay** and **Clear Overlay** work before you connect. Check the target and microphone, press **Connect**, then ask by voice or type a message. The Linux preview starts hidden to avoid capturing the preview inside itself. **Show Preview** reveals it. Replies also appear above the message field and in the log.

**Disconnect** stops the current peer and its media tracks. The control page stays available for reconnection. The optional time limit applies to each connection. Without it, a manual UI session stays open until disconnected. Stop the local server with Ctrl+C.

## Enable computer control

```sh
nix run . -- --mode linux --live-input --mic --interactive --timeout 300
```

Only add `--live-input` when you want Skydive to take actions on that desktop. It can interact with other windows and signed-in apps. Commands can arrive while you are still speaking. In one sandbox test the model clicked a button while hearing a request to label it. **Leave live input off for overlay-only guidance.** Linux and Android enforce that setting locally.

The same flag works with `--ui`. To draw inside a paint app with the annotation layer disabled, add `--no-overlay`.

- **Linux** supports Wayland and X11:
  - **Hyprland & Sway** use `grim` for capture and draw directly on a `wlr-layer-shell` surface. Hyprland targets the focused output at startup and uses `hyprctl`, `wtype`, `ydotool` (with `ydotoold`), and DMS or `fuzzel`. The compositor-scoped `freefall-wayland` helper handles Sway input and Hyprland Super shortcuts. Skydive's `cmd` means Super on Linux. Ctrl remains the application shortcut modifier.
  - **KDE Plasma (Wayland)**: captures via a persistent XDG Desktop Portal `ScreenCast` PipeWire stream (with saved `restore_token`), injects input via a combined `RemoteDesktop` + `libei` (EIS) session (with D-Bus fallback) when `--live-input` is enabled, uses KRunner and KWin for launcher/workspace hotkeys, and renders click-through ink directly via `wlr-layer-shell` (with `xdg-output` monitor matching and fractional scaling).
  - **GNOME (Wayland)**: uses the same XDG Desktop Portal `ScreenCast` + PipeWire capture and combined `RemoteDesktop` + `libei` (EIS) input pipeline, plus GNOME Overview search and workspace shortcuts. Because GNOME Mutter does not implement `wlr-layer-shell`, run `freefall --install-gnome-extension` (and enable `freefall-overlay@freefall.local`) for click-through ink overlays; without the extension, freefall runs cleanly in capture/voice/input mode.
  - **X11**: captures the primary monitor via `xcap` and injects input via XTest (`enigo`) when `--live-input` is enabled.
- **Sandbox** is the default mode. `nix run .` starts a real service session against a generated two-button task without sharing the desktop. With `--ui`, `--mic` or `--interactive`, the sandbox starts without task instructions and waits for your request. Disconnecting resets its buttons, text and ink.
- **Android** uses ADB for capture, taps, swipes, printable ASCII text and basic navigation keys. It has no overlay. Live tests on a fresh Android 16 emulator verified Settings search, scrolling and a drag gesture. Physical devices remain untested.

For Android, run `adb devices` and set `ANDROID_SERIAL` to the intended authorized device before starting freefall. For example, on a disposable emulator named `emulator-5554`, run

```sh
ANDROID_SERIAL=emulator-5554 nix run . -- --mode android --interactive --live-input --timeout 60
```

The client scales captures to a 540×1200 portrait stream and maps gestures back to the device resolution. It sends a drag as one straight swipe on release. Disconnecting cancels a pending swipe.

## Teach Skydive your shortcuts

Launch the bar with shortcut discovery, enable **Live input** and connect. Ask to switch workspaces or open your terminal by name.

```sh
nix run . -- --mode linux --bar --hyprland-bindings
```

With live Linux input on Hyprland, this reads `hyprctl -j binds` on each connection. Freefall sends up to 16 KiB of Super shortcuts and their descriptions to Skydive, preferring simpler combinations. Descriptions can reveal which apps you use. It leaves out command arguments, Lua callbacks, submaps, mouse bindings and shortcuts without descriptions. Set descriptions on your bindings to help the model choose the right one.

To review the instructions locally, add `--print-context`. This command exits before authentication, screen streaming or keyboard input.

```sh
nix run . -- --mode linux --live-input --hyprland-bindings --print-context
```

`--context 'Keep answers brief.'` adds instructions to the session. Use `--prompt` for the first user request. To reuse settings, save JSON in `$XDG_CONFIG_HOME/freefall/session.json` (default `~/.config/freefall/session.json`) or pass `--session-config FILE`. An explicit `--context` overrides the file. Live input still requires the flag or the bar toggle.

```json
{
  "hyprland_bindings": true,
  "context": "Use my terminal binding for a new terminal. Ask before closing windows."
}
```

## Let Skydive run named local actions

On Linux with a working Wayland overlay, you can give Skydive a short menu of commands. Review [the Hyprland example](examples/hyprland.json), then preview the instructions and start the bar.

```sh
nix run . -- --mode linux --live-input --session-config examples/hyprland.json --print-context
nix run . -- --mode linux --bar --session-config examples/hyprland.json
```

Leave **Overlay** on and enable **Live input + @ff**. Try “Generate a six-digit ticket and tell me the number” or “Switch to workspace 10.” This example also turns on shortcut discovery. It uses `shuf`, `uname` and a Lua dispatcher in `hyprctl`.

Each entry in `actions` has a name, a short `description` and a fixed `argv` array. For example, when Skydive sends `@ff os` as one typing command, Freefall runs `uname -sm` and shows the result near the top left. It accepts only exact names. The model cannot supply extra arguments. With actions configured, typing requests beginning with the word `@ff` are reserved on Linux.

**Actions run automatically as your user.** Only configure commands you trust to run repeatedly. Skydive receives the names and descriptions in the session context. The command lines stay local, and the shared screen shows up to 512 bytes of standard output. Keep sensitive information out of descriptions and output. Commands time out after three seconds. Omit `actions` to keep ordinary typing and shortcut support alone.

## Diagnostics and authentication

`nix run . -- --probe` (or `--doctor`) checks the installed workers, display session, local tools, Wayland layer-shell support and account endpoints without opening a WebRTC session or capturing the screen. Run `--login` to sign in via Codex and verify credentials. Signaling resolves credentials from `FREEFALL_ACCESS_TOKEN`, `$CODEX_HOME/auth.json` / `~/.codex/auth.json`, or a `codex app-server` fallback. The Rust media worker and the browser never receive the OAuth token.

Add `--trace /path/to/private/session.jsonl` for timestamped events, command results and audio counts. New files use mode 0600. Traces and terminal output can include prompts, labels, typed text and session identifiers. Keep them private. See [protocol notes](docs/protocol.md) for the event formats and native transport.

## Develop and verify

The package ships three Rust executables. `freefall` owns the session, commands, native floating bar and overlay, and embeds the optional Chrome control page. `freefall-rtc` handles native media and `freefall-wayland` handles Sway input and Hyprland Super shortcuts. Keep the workers next to the client when using a local build. Acceptance test drivers live under `examples/`.

Enter the Nix development shell from the checkout root before using Cargo, or run `./scripts/prepare-deps.sh` (also available as `just prepare-deps`) to prepare the pinned SCTP dependency in `.deps/webrtc-sctp` with [`reserve-stream-zero.patch`](reserve-stream-zero.patch). To build the three executables in `target/release` and also verify the packaged Nix build, run

```sh
direnv allow
direnv exec . just check
direnv exec . just build-native
nix build
```

Without direnv use `nix develop --command just check`. Other offline checks run with `just test-headless` for real apps in a private Sway compositor, `just test-ui` for Chrome cancellation and reconnection, and `just test-audio` for WebRTC loopback with a private audio sink. Chrome tests require Chrome or Chromium on PATH.

The following examples **each use a real Skydive session**. Run them inside the development shell. The harness starts a private compositor, temporary app profiles and a separate session bus. The voice cases use virtual audio devices. The harness isolates the display and input devices but shares the host filesystem and network.

```sh
just test-live --web guide --record
just test-live --conversation --record
just test-live --paint lake --record
just test-live --web haiku --record
```

The guide asks about a Wikipedia article by voice, checks the visible text with OCR, then asks for a box and label around the image. The conversation edits a line in Mousepad and computes a result in Galculator. The painting uses KolourPaint's tools. The haiku test combines a real article with a local writing pad. The test runner prints its private artifact directory. `--record` adds a real-time `screen.mp4` and timestamped frames. The guide recording includes the synthetic microphone. Browser pages and model behavior can change, so inspect the saved frames when a live check fails.
