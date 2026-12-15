# OpenAI Skydive Wire Protocol Notes

Reverse-engineered from `ChatGPT-darwin-arm64-26.1212.21740.zip` (`ChatGPT.app/Contents/Resources/Skydive.app`, bundle ID `com.openai.sky.dive`, version `26.1213.1002518`, published 2026-12-14) and verified live against OpenAI's backend.

## Architecture Overview

`Skydive.app` is a native Swift app (macOS 26+) bundled inside the Electron `ChatGPT.app`. It embeds `LiveKitWebRTC.framework` purely as a prebuilt `libwebrtc` binary for direct peer-to-peer WebRTC signaling (not a LiveKit room).

It does **not** link Apple `DeviceCheck.framework` / App Attest. Authentication uses standard ChatGPT/Codex OAuth tokens (`~/.codex/auth.json` or `codex app-server`).

## Endpoints

| Purpose | Method & URL | Key Headers |
| --- | --- | --- |
| WebRTC SDP Offer/Answer | `POST https://chatgpt.com/realtime/sd` | `Authorization: Bearer <token>`, `ChatGPT-Account-ID: <id>`, `Content-Type: application/json`, `User-Agent: Skydive/1.0 (macOS) SkydiveEvents/1`, `OAI-Client-Version: 26.1213.1002518` |
| Primary Dot / Aeon lookup | `GET https://chatgpt.com/backend-api/tbo/primary` | `Authorization`, `ChatGPT-Account-ID`, `X-OpenAI-Product-Sku: aeon`, `Accept: application/json` |
| Usage limits | `GET https://chatgpt.com/backend-api/wham/usage` | `Authorization`, `ChatGPT-Account-ID` |

## SDP Offer / Answer JSON (`POST https://chatgpt.com/realtime/sd`)

Request body:

```json
{
  "session": {
    "type": "skydive",
    "computer": {
      "platform": "macos",
      "reasoning_effort": "low",
      "timing": {
        "sleep_mode": "relative",
        "client_monotonic": true,
        "client_action_freshness": true
      }
    },
    "context": "You are controlling a 1280x720 Linux desktop...",
    "input": [
      {
        "type": "message",
        "role": "user",
        "content": [{ "type": "input_text", "text": "..." }]
      }
    ]
  },
  "transport": {
    "type": "webrtc",
    "dcid": 0,
    "sdp": "<non-trickle SDP offer>"
  }
}
```

Response (`201 Created`):

```json
{
  "session": { "id": "rtc_..." },
  "transport": { "type": "webrtc", "sdp": "<SDP answer>" }
}
```

### WebRTC Media & DataChannel Requirements

1. **Audio transceiver:** `sendrecv`, Opus 48 kHz stereo (`opus/48000/2`). Server sends model voice audio back on this track.
2. **Video transceiver:** `sendonly`, H.264 (`H264/90000`, `packetization-mode=1;level-asymmetry-allowed=1`) + `rtx`.
   - *Implementation note:* `aiortc`'s `libx264` RTP stream triggered a backend `service_unavailable_error` (`internal_error`) ~130ms after the first video frame, whereas Chrome's native `libwebrtc` works reliably. Any native `libwebrtc` binding (Chrome, LiveKit Rust `libwebrtc`, Android `libwebrtc`) should work cleanly.
3. **DataChannel:** Pre-negotiated SCTP DataChannel: `negotiated = true`, `id = 0`, `label = ""`, `ordered = true`, matching `transport.dcid = 0`. Without `transport.dcid: 0`, the server aborts SCTP with RFC 4960 cause 12 (User-Initiated Abort).

## DataChannel Events (`SkydiveEvents/1`)

UTF-8 JSON messages, max 64 KiB each. Every client-to-server event must include `event_id` and `type`.

### Server -> Client

- `session.created` — confirms session ID, keyboard/drawing/timing capabilities.
- `computer.commands` — `batch_seq` + `updates[]` where ready items have `op: "ready"`, `command_id`, `input_video_capture_ntp_ms`, and `command`:
  - `computer.move` (`x: {absolute|relative}`, `y: {absolute|relative}`)
  - `computer.click` (`button: "left"|"right"|"middle"`)
  - `computer.drag`, `computer.scroll`, `computer.press`, `computer.hold`, `computer.release`, `computer.hotkey`
  - `computer.sleep` (`ms`), `computer.wait`, `computer.stop`, `computer.hangup`, `computer.inspect`
  - Drawing/overlay commands (`pen2`–`pen7`, `eraser`, `selection`, `text1`, `rect`, `line`, `circle`, `polyline`, `fill`, `platter`, `annotations.clear`, `canvas`, `canvas.list`)
- `input.accepted` — acknowledges `input.text.append` (`client_event_id`, `delivery: "inference_transport"`).
- `computer.safety.started` / `computer.safety.finished`, `computer.label.updated`, `error`, `session.closed`.

### Client -> Server

- **`computer.command.results`** (acknowledges executed commands; `timestamp` is integer monotonic microseconds):
  ```json
  {
    "event_id": "evt_...",
    "type": "computer.command.results",
    "results": [
      {
        "command_id": "cmd_...",
        "status": "succeeded",
        "timestamp": 2060000
      }
    ],
    "held_modifiers": []
  }
  ```
- **`input.text.append`** (live mid-session text steering):
  ```json
  {
    "event_id": "evt_...",
    "type": "input.text.append",
    "text": "...",
    "source": "typed",
    "submission_id": "<uuid>"
  }
  ```

## Built-in `RemoteDesktop` Module in `Skydive.app`

`Skydive.app` also ships an internal `RemoteDesktop` module (`Skydive RemoteScreen v2`, TLS exporter pairing `EXPORTER-RemoteScreen-pair-v1`, MessagePack input/control messages, fragmented MP4 over TCP/TLS, persisted under `skydive.remotes.v1`). It is gated behind `skydive.showDeveloperSettings` and currently blocked on default production engines (`"No default engines support the selected remote computer. Choose This Mac."`).
