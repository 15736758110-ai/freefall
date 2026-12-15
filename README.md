# skydive-linux

Unofficial proof-of-concept Linux and Android WebRTC client for OpenAI **Skydive** (the continuous real-time video + voice computer-use loop introduced in the macOS ChatGPT desktop app).

See [docs/protocol.md](docs/protocol.md) for the reverse-engineered wire protocol (`POST https://chatgpt.com/realtime/sd`, WebRTC SDP/H.264/Opus/SCTP `dcid=0`, and `SkydiveEvents/1` data-channel messages).

## Current status

- **Proven live:** Codex OAuth auth (`~/.codex/auth.json`), SDP signaling, continuous multi-step H.264 video -> `computer.commands` -> live screen update -> `computer.command.results` loop, mid-session `input.text.append` steering (`input.accepted`), and Wayland `grim` screen capture (dry-run).
- **Still PoC / incomplete:** Live microphone/speaker testing in `--ui`, full Wayland/X11 input commands (`drag`, `scroll`, `hotkey`, `press` on Wayland, multi-monitor output selection), Android live testing, ink overlay rendering, and replacing the local Chrome `libwebrtc` bridge with a standalone native WebRTC client (e.g. Rust).

## Usage

Requires a ChatGPT account with Skydive access signed into Codex (`~/.codex/auth.json`) and Chrome/Chromium in `PATH`.

```bash
# Offline checks
just check

# Safe 2-step headless sandbox PoC
just run-sandbox

# Interactive UI with live mic/speaker + Wayland capture (dry-run; open printed URL in Chrome)
just run-linux-ui

# Live input injection (use with care)
PYTHONPATH=src python3 -m skydive_linux.cli --mode linux --ui --live-input --port 8765
PYTHONPATH=src python3 -m skydive_linux.cli --mode android --ui --live-input --port 8765
```
