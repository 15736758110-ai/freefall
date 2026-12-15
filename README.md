# freefall

freefall is a Rust client that connects a Linux desktop to Skydive over WebRTC. Ask a question by voice and it can write an answer, draw a box around a control, or erase a mark. The overlay is transparent to clicks and does not take keyboard focus. You can separately give the session permission to type, click, drag and launch apps.

This is an unofficial client for an undocumented service. You need a signed-in Codex account with Skydive access. A live session sends screen video to the service and consumes account usage, including when keyboard and mouse input are disabled.

[Watch two spoken requests](https://drive.google.com/file/d/11KsSPFSgt5A0PW3ROkW3tcYDNkO2HjT8/view) · [See the browser, editor and drawing demos](https://drive.google.com/drive/folders/1OHyPtXl04xBm7VXD9hBJHuG6OQ30b1xZ)

## Ask by voice and get an overlay

Run from the checkout on a Wayland desktop with Nix flakes enabled. freefall uses the default PulseAudio or PipeWire-Pulse microphone. Close sensitive windows before connecting.

```sh
nix run . -- --mode linux --mic --interactive --timeout 300
```

Wait for `[READY]`, switch to the app you want to talk about, and ask “What am I looking at?” or “Show me where to click.” The terminal also accepts typed requests. Use `/clear` to erase ink and `/quit`, EOF or Ctrl+C to disconnect. The example stops after five minutes. The default terminal limit is 35 seconds.

Live tests used a synthetic voice routed into a private microphone. The service answered with text ink and drawing commands. We observed no incoming speech packets. Local eSpeak NG readback is available with `--speak-labels` and off by default.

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

- **Linux** uses grim for capture and draws directly on a Wayland layer-shell surface. On Hyprland it targets the output focused at startup. Live control uses hyprctl, wtype, ydotool with a running ydotoold, and the DMS launcher or a fallback such as fuzzel. Sway uses a compositor-scoped Rust input helper. The Sway tests use one display.
- **Sandbox** is the default mode. `nix run .` starts a real service session against a generated two-button task without sharing the desktop. With `--ui`, `--mic` or `--interactive`, the sandbox starts without task instructions and waits for your request. Disconnecting resets its buttons, text and ink.
- **Android** uses ADB for capture, taps, swipes, printable ASCII text and basic navigation keys. It has no overlay. Live tests on a fresh Android 16 emulator verified Settings search, scrolling and a drag gesture. Physical devices remain untested.

For Android, run `adb devices` and set `ANDROID_SERIAL` to the intended authorized device before starting freefall. For example, on a disposable emulator named `emulator-5554`, run

```sh
ANDROID_SERIAL=emulator-5554 nix run . -- --mode android --interactive --live-input --timeout 60
```

The client scales captures to a 540×1200 portrait stream and maps gestures back to the device resolution. It sends a drag as one straight swipe on release. Disconnecting cancels a pending swipe.

## Diagnostics

`nix run . -- --probe` checks the installed workers, local tools, Wayland layer-shell support and account endpoints without opening a WebRTC session or capturing the screen. Signaling reads `$CODEX_HOME/auth.json` or `~/.codex/auth.json`. The Rust worker and the browser do not need the OAuth token.

Add `--trace /path/to/private/session.jsonl` for timestamped events, command results and audio counts. New files use mode 0600. Traces and terminal output can include prompts, labels, typed text and session identifiers. Keep them private. See [protocol notes](docs/protocol.md) for the event formats and native transport.

## Develop and verify

The Nix package ships three Rust executables. `freefall` owns the session, commands and overlay. It embeds the optional Chrome control page. `freefall-rtc` handles native media and `freefall-wayland` handles Sway input. Keep the workers next to the client when using a local build. Python is only used by the external test drivers.

Enter the development shell from the checkout root before using Cargo. It prepares the pinned SCTP dependency in `.deps`. To build the three executables in `target/release` and also verify the packaged build, run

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
