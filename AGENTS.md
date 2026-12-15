# freefall

Unofficial Linux and Android client for Skydive.

## Repository structure

- `src/freefall/cli.py` owns Codex authentication, signaling, dispatch, the local control server and the sandbox, Linux and ADB backends.
- `src/freefall/transport.py` adapts the native process and the browser WebSocket. `src/freefall/ui.html` owns the Chrome peer and controls.
- `native/src/main.rs` and `audio.rs` implement H.264, Opus and the negotiated channel. `native/src/bin/freefall-wayland.rs` provides persistent input devices scoped to the selected compositor.
- `src/freefall/ink.py` renders the shared Cairo and Pango ink surface. `overlay.py` hosts it in a transparent Wayland layer.
- `docs/protocol.md` records observed service behavior. `tests/headless.py` and `tests/ui_lifecycle.py` exercise private Wayland and browser sessions.
- `flake.nix`, `justfile` and `.envrc` provide the Nix development shell, package and test recipes. Enter the shell at the checkout root to prepare the patched SCTP crate before calling Cargo.

## Invariants

- Keep OAuth data, raw traces, recordings, virtual environments and proprietary app archives out of Git.
- Pair `transport.dcid = 0` with an ordered, pre-negotiated SCTP channel with ID 0 and an empty label. The private SCTP patch assumes this channel exists. Retain the early-message regression test on dependency updates.
- Give every client event an `event_id` and `type`. Execute each ready command once. Result timestamps are integer monotonic microseconds.
- Linux and Android default to dry-run input unless `--live-input` is explicit. Linux annotations can still be visible. Keep `computer.text` for typing and `computer.ink` for drawing.
- Keep unit tests offline and credential-free. The private compositor tests must never use the host input daemon or microphone.

## Running checks

```sh
direnv exec . just check
```

Use `just test-headless` for Wayland, `just test-ui` for the control page and `just test-audio` for audio loopback. `just test-live` and UI tests with `--live` start metered sessions.
