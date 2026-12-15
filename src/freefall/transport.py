"""The browser and the native worker share the same frame and event interface."""

import asyncio
import json
from collections.abc import AsyncIterator, Callable
from contextlib import asynccontextmanager
from typing import Any

from aiohttp import web


class BrowserPeer:
    def __init__(self, websocket: web.WebSocketResponse):
        self.ws = websocket

    async def send_bytes(self, frame: bytes) -> None:
        await self.ws.send_bytes(frame)

    async def send_json(self, message: dict[str, Any]) -> None:
        await self.ws.send_json(message)

    async def __aiter__(self) -> AsyncIterator[dict[str, Any]]:
        async for message in self.ws:
            if message.type == web.WSMsgType.TEXT:
                yield json.loads(message.data)


class NativePeer:
    def __init__(self, worker: asyncio.subprocess.Process):
        assert worker.stdin is not None and worker.stdout is not None
        self.reader = worker.stdout
        self.writer = worker.stdin

    async def send_bytes(self, payload: bytes) -> None:
        self.writer.write(len(payload).to_bytes(4, "big") + payload)
        await self.writer.drain()

    async def send_json(self, message: dict[str, Any]) -> None:
        if message["kind"] != "failed":
            await self.send_bytes(json.dumps(message).encode())

    async def __aiter__(self) -> AsyncIterator[dict[str, Any]]:
        async for line in self.reader:
            yield json.loads(line)

    async def offer(self) -> str:
        line = await self.reader.readline()
        if not line:
            raise RuntimeError("freefall-rtc exited before signaling")
        message = json.loads(line)
        if message.get("kind") != "offer":
            raise RuntimeError("Expected a native WebRTC offer")
        return message["sdp"]


@asynccontextmanager
async def native_peer(audio: dict[str, Any], on_stats: Callable[[dict[str, Any]], None]) -> AsyncIterator[NativePeer]:
    proc = await asyncio.create_subprocess_exec(
        "freefall-rtc", stdin=asyncio.subprocess.PIPE, stdout=asyncio.subprocess.PIPE, limit=512 * 1024
    )
    peer = NativePeer(proc)

    async def drain() -> None:
        async for message in peer:
            if message["kind"] == "stats":
                on_stats(message)
        await proc.wait()

    try:
        await peer.send_bytes(json.dumps(audio).encode())
        yield peer
    finally:
        peer.writer.close()
        try:
            await asyncio.wait_for(drain(), 3)
        except TimeoutError:
            if proc.returncode is None:
                proc.kill()
            await proc.wait()
    if proc.returncode:
        raise RuntimeError(f"freefall-rtc exited with status {proc.returncode}")
