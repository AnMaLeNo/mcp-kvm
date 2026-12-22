"""The mcp-kvm servers of other computers, and passing tool calls to them.

Each control computer runs its own server, with its own capture dongle and
board. KVM_PEERS names the servers of the others: a call meant for one of them
is passed to it, and its answer returned as is. A server asks for no
identification, so they reach each other through an SSH tunnel
(deploy/mcp-kvm-tunnel@.service), never over an open network.
"""
from __future__ import annotations

import asyncio
import http.client
import json
import os
import socket
import urllib.error
import urllib.request
from urllib.parse import urljoin

from mcp import Client
from mcp.client.streamable_http import streamable_http_client

READY = "ready"
LOCAL = "local"  # `machine` of a call that was passed on: the server receiving it acts itself
PRESENCE_TIMEOUT_S = 1.5

_opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))


class PeerError(RuntimeError):
    pass


def own_name() -> str:
    return os.environ.get("KVM_NAME", "").strip() or socket.gethostname()


def parse_peers(spec: str, own: str) -> dict[str, str]:
    """KVM_PEERS, "name=http://host:port/mcp" separated by commas, as {name: url}."""
    peers: dict[str, str] = {}
    for item in filter(None, (part.strip() for part in spec.split(","))):
        name, _, url = (part.strip() for part in item.partition("="))
        if not name or not url.startswith(("http://", "https://")):
            raise ValueError(f"KVM_PEERS: expected name=http://host:port/mcp, got {item!r}")
        if name in (own, LOCAL) or name in peers:
            raise ValueError(f"KVM_PEERS: the name {name!r} is already taken")
        peers[name] = url
    return peers


def describe(missing: list[str]) -> str:
    return "not plugged in: " + ", ".join(missing) if missing else READY


def _fetch_missing(url: str) -> list[str]:
    try:
        with _opener.open(urljoin(url, "/presence"), timeout=PRESENCE_TIMEOUT_S) as reply:
            return json.load(reply)["missing"]
    except urllib.error.HTTPError as e:
        raise PeerError(f"its server answered {e.code}: update its mcp-kvm") from e
    except (OSError, http.client.HTTPException, ValueError, KeyError) as e:
        raise PeerError(f"no answer from its mcp-kvm ({getattr(e, 'reason', e)})") from e


async def missing(url: str) -> list[str]:
    """The parts not plugged into that server's computer. Raises PeerError if it does not answer."""
    return await asyncio.to_thread(_fetch_missing, url)


async def state(url: str) -> str:
    """READY, or what prevents using the KVM of that server."""
    try:
        return describe(await missing(url))
    except PeerError as e:
        return f"unreachable: {e}"


async def call(url: str, tool: str, arguments: dict) -> list:
    """Has that server run the tool on its own KVM; returns the content of its answer."""
    try:
        # No size limit: a zoom at full resolution can exceed the default of 1 MiB.
        async with Client(streamable_http_client(url, max_sse_event_size=None)) as client:
            result = await client.call_tool(tool, {**arguments, "machine": LOCAL})
    except Exception as e:
        while getattr(e, "exceptions", None):  # the client's task groups wrap the cause
            e = e.exceptions[0]
        raise PeerError("the connection broke during the call, which may have been carried out: look at "
                        f"the screen before trying again ({type(e).__name__}: {e})") from e
    if result.is_error:
        text = " ".join(block.text for block in result.content if block.type == "text")
        raise PeerError(text.removeprefix(f"Error executing tool {tool}: "))
    return result.content
