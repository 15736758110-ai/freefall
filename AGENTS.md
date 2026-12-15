# skydive-linux

Unofficial Linux/Android WebRTC proof-of-concept client for OpenAI Skydive (`https://chatgpt.com/realtime/sd`).

## Repository structure

- `src/skydive_linux/cli.py` — local aiohttp/WebSocket server, Codex OAuth loader (`~/.codex/auth.json`), pluggable computer-use backends (`SandboxBackend`, `LinuxDesktopBackend`, `AndroidAdbBackend`), and the Chrome `libwebrtc` host page.
- `docs/protocol.md` — reverse-engineered Skydive signaling, WebRTC, and `SkydiveEvents/1` data-channel reference.
- `tests/test_sandbox_backend.py` — offline unit tests (must never require network access or credentials).
- `flake.nix`, `justfile`, `.envrc` — Nix devShell/package and task recipes.

## Invariants

- Never commit OpenAI proprietary binaries/archives (`ChatGPT-*.zip`, `Skydive.app`), virtualenvs, or OAuth tokens (`~/.codex/auth.json`).
- Keep `transport.dcid = 0` paired with a pre-negotiated SCTP DataChannel (`negotiated: true, id: 0, label: ""`).
- Every client-to-server DataChannel event must include `event_id` and `type`; `computer.command.results[].timestamp` is integer monotonic microseconds.
- `linux` and `android` backends default to `dry_run=True` unless `--live-input` is passed explicitly.

## Running checks

```bash
direnv exec . just check
```

Individual recipes: `just fmt`, `just fmt-check`, `just lint`, `just test`.
