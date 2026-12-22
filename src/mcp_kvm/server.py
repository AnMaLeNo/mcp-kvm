"""MCP server: lets an agent see and operate a computer through its HDMI
output and a USB keyboard and pointer, like a person sitting in front of it."""
from __future__ import annotations

import asyncio
import functools
import inspect
import io
import json
import os
from typing import Annotated

from mcp.server.mcpserver import Image, MCPServer
from mcp.server.mcpserver.exceptions import ToolError
from pydantic import Field
from starlette.requests import Request
from starlette.responses import JSONResponse

from . import machines
from .capture import CaptureError
from .config import build_kvm
from .keymap import LAYOUTS
from .kvm import TARGET_OSES, WAKE_CHECKS, Kvm
from .link import LinkError
from .pointer import PointerError

NAME = machines.own_name()
PEERS = machines.parse_peers(os.environ.get("KVM_PEERS", ""), NAME)

mcp = MCPServer(
    "kvm",
    instructions=(
        "Controls a physical computer: the screen comes from its HDMI output, input goes through "
        "a USB keyboard and pointer. Start with `screenshot`. All coordinates are pixels of the "
        "screenshot, origin at the top left. Actions return a new screenshot taken once the "
        "screen has settled; use `zoom` to read small text. The same tools work before an "
        "operating system is running (firmware setup, boot menu); a text-only screen has no "
        "mouse, use the keyboard there. Pointer tools report which mouse they used: the "
        "absolute pointer, or the relative mouse where only that one is accepted (it is slower "
        "and has no wheel). If the cursor does not land on the point, call `recalibrate_pointer`. "
        "A boot loader such as GRUB may draw the result of a key several seconds late: take "
        "another screenshot before acting on what the screen shows, and press a key early to "
        "stop its countdown. Keys are sent for the keyboard layout set on the target: "
        "`status` shows it, `set_keyboard_layout` changes it."
        + (" Several machines carry a KVM: `status` lists them and says which have their "
           "hardware plugged in. Each tool takes `machine`, the one whose KVM to use; leave it "
           "out when only one has its hardware. Results start with the name of the machine "
           "used. It is not the computer being controlled, which is whatever its cables lead "
           "to: only the screen tells which one that is." if PEERS else "")
    ),
)

_kvm: Kvm | None = None
_lock = asyncio.Lock()  # one action at a time on the target


def _get() -> Kvm:
    global _kvm
    if _kvm is None:
        _kvm = build_kvm()
    return _kvm


def _explained(action):
    """The action, telling the agent why it failed. The SDK shows the text of a
    ToolError only, and takes anything else for a crash whose details stay in the log."""
    @functools.wraps(action)
    async def run(**arguments):
        try:
            return await action(**arguments)
        except (LinkError, CaptureError, PointerError, ValueError) as e:
            raise ToolError(str(e)) from e
    return run


async def _states() -> dict[str, str]:
    """For each machine, machines.READY or what prevents using its KVM."""
    async def here() -> str:
        return machines.describe(await asyncio.to_thread(_get().missing))
    states = await asyncio.gather(here(), *(machines.state(url) for url in PEERS.values()))
    return dict(zip([NAME, *PEERS], states))


def _routed(action, lists_machines: bool):
    """The action with one more argument, `machine`: runs it here, or has the server
    of that machine run it. The server is shared by agents it cannot tell apart, so the
    machine is chosen call by call: a choice kept from one call to the next would send
    an agent's keys to the computer another agent has chosen."""
    here = _explained(action)
    signature = inspect.signature(action, eval_str=True)

    @functools.wraps(action)
    async def run(machine: str = "", **arguments):
        machine, states = machine.strip(), {}
        if machine == machines.LOCAL:
            return await here(**arguments)
        if machine and machine != NAME and machine not in PEERS:
            raise ToolError(f"unknown machine {machine!r}; known: {', '.join([NAME, *PEERS])}")
        if not machine:
            states = await _states()
            ready = [name for name, state in states.items() if state == machines.READY]
            if len(ready) != 1:
                if lists_machines:
                    return {"machines": states}
                raise ToolError(("several machines have a usable KVM, name one with `machine`"
                                 if ready else "no machine has a usable KVM")
                                + " (" + "; ".join(f"{name}: {state}" for name, state in states.items()) + ")")
            machine = ready[0]
        try:
            if machine == NAME:
                result = await here(**arguments)
            else:
                if not states:
                    await machines.missing(PEERS[machine])  # no answer: fails before anything is sent
                result = await machines.call(PEERS[machine], action.__name__, arguments)
                if signature.return_annotation is dict:
                    result = json.loads(result[0].text)
        except (ToolError, machines.PeerError) as e:
            raise ToolError(f"{machine}: {e}") from e
        if isinstance(result, dict):
            return {"machine": machine, **result, **({"machines": states} if lists_machines and states else {})}
        first, *rest = result
        return [f"[{machine}] {first if isinstance(first, str) else first.text}", *rest]

    run.__signature__ = signature.replace(parameters=[*signature.parameters.values(), inspect.Parameter(
        "machine", inspect.Parameter.KEYWORD_ONLY, default="", annotation=Annotated[str, Field(description=(
            "Machine whose KVM to use, as listed by `status`. Leave out when only one has its hardware plugged in."))])])
    return run


def _tool(lists_machines: bool = False, **options):
    """Registers a tool. It takes `machine` only where other machines are declared."""
    def register(action):
        return mcp.tool(**options)(_routed(action, lists_machines) if PEERS else _explained(action))
    return register


@mcp.custom_route("/presence", methods=["GET"])
async def presence(request: Request) -> JSONResponse:
    """What the servers of other machines ask to know if this KVM can be used. Does
    not wait for the action in progress, unlike a tool."""
    return JSONResponse({"missing": await asyncio.to_thread(_get().missing)})


def _jpeg(image) -> Image:
    buffer = io.BytesIO()
    image.save(buffer, format="JPEG", quality=88)
    return Image(data=buffer.getvalue(), format="jpeg")


async def _act(description: str, action, screenshot: bool, pointer: bool = False) -> list:
    """Runs a blocking action off the event loop, then reports the resulting screen.
    For a pointer action, the report says which mouse carried it out."""
    async with _lock:
        kvm = _get()
        await asyncio.to_thread(action, kvm)
        if pointer:
            description += f" Mouse used: {kvm.pointer.describe()}."
        if not screenshot:
            return [description]
        image, settled = await asyncio.to_thread(kvm.screenshot, True)
    note = "" if settled else " The screen was still changing when this was taken."
    return [f"{description}{note}", _jpeg(image)]


@_tool(structured_output=False)
async def screenshot() -> list:
    """Current screen of the target. Coordinates used by every other tool are pixels of this image.
    An all-black screen is taken for a display gone to sleep: Shift is pressed and the screen
    is watched for a few seconds. The result says when that happened, and comes without an
    image if the screen stayed black."""
    async with _lock:
        kvm = _get()
        image, woken = await asyncio.to_thread(kvm.screenshot_awake)
    if image is None:
        return [f"No picture: the screen is all black, and stayed black for {WAKE_CHECKS} s after "
                "Shift was pressed to wake it. The target may be off, in deep sleep, or really "
                "showing a black screen."]
    note = " It was all black: Shift was pressed to wake the display." if woken else ""
    return [f"Screen is {image.width}x{image.height}.{note}", _jpeg(image)]


@_tool(structured_output=False)
async def zoom(x: int, y: int, width: int, height: int) -> list:
    """A region of the screen at full capture resolution, to read small text.
    (x, y) is the region's top-left corner in screenshot pixels."""
    async with _lock:
        kvm = _get()
        image = await asyncio.to_thread(kvm.zoom, x, y, width, height)
    buffer = io.BytesIO()
    image.save(buffer, format="PNG")
    return [f"Region {width}x{height} at ({x}, {y}).", Image(data=buffer.getvalue(), format="png")]


@_tool(structured_output=False)
async def click(x: int, y: int, button: str = "left", count: int = 1, modifiers: str = "",
                screenshot: bool = True) -> list:
    """Click at a point. button: left, right or middle. count: 2 for a double click.
    modifiers: keys held during the click, e.g. "ctrl" or "ctrl+shift"."""
    what = {1: "Clicked", 2: "Double-clicked", 3: "Triple-clicked"}.get(count, "Clicked")
    return await _act(f"{what} {button} at ({x}, {y}).",
                      lambda k: k.click(x, y, button, count, modifiers), screenshot, pointer=True)


@_tool(structured_output=False)
async def move(x: int, y: int, screenshot: bool = True) -> list:
    """Move the pointer to a point without clicking, e.g. to reveal a tooltip or a hover menu."""
    return await _act(f"Moved to ({x}, {y}).", lambda k: k.move(x, y), screenshot, pointer=True)


@_tool(structured_output=False)
async def drag(from_x: int, from_y: int, to_x: int, to_y: int, button: str = "left",
               screenshot: bool = True) -> list:
    """Press at one point, move to another, release."""
    return await _act(f"Dragged from ({from_x}, {from_y}) to ({to_x}, {to_y}).",
                      lambda k: k.drag(from_x, from_y, to_x, to_y, button), screenshot, pointer=True)


@_tool(structured_output=False)
async def scroll(x: int, y: int, direction: str, amount: int = 3, screenshot: bool = True) -> list:
    """Turn the wheel with the pointer at a point. direction: up, down, left or right.
    amount: wheel notches."""
    return await _act(f"Scrolled {direction} {amount} at ({x}, {y}).",
                      lambda k: k.scroll(x, y, direction, amount), screenshot, pointer=True)


@_tool(structured_output=False)
async def type_text(text: str, screenshot: bool = True) -> list:
    """Type text at the keyboard focus. A newline presses Enter, a tab presses Tab.
    Keys are sent for the keyboard layout shown by `status`; if the text on screen differs
    from what was typed (letters swapped, wrong symbols), the target reads another layout,
    as a firmware setup or an installer often does with "us": change it with `set_keyboard_layout`."""
    return await _act(f"Typed {len(text)} characters.", lambda k: k.type_text(text), screenshot)


@_tool(structured_output=False)
async def key(keys: str, repeat: int = 1, hold_seconds: float = 0.0, screenshot: bool = True) -> list:
    """Press a key or a combination, e.g. "enter", "ctrl+c", "alt+tab", "win+r", "ctrl+shift+esc", "f5".
    Names: enter, esc, tab, space, backspace, delete, insert, home, end, pageup, pagedown,
    up, down, left, right, f1..f24, capslock, printscreen, menu; modifiers ctrl, shift, alt, win."""
    return await _act(f"Pressed {keys}" + (f" x{repeat}." if repeat > 1 else "."),
                      lambda k: k.key(keys, repeat, hold_seconds), screenshot)


def _keyboard(kvm: Kvm) -> dict:
    return {
        "layout": kvm.layout_name,
        "target_os": kvm.target_os,
        "layouts_available": list(LAYOUTS),
        "target_os_available": list(TARGET_OSES),
    }


@_tool(lists_machines=True)
async def status() -> dict:
    """State of the link to the target: firmware version, USB state, keyboard LEDs, screen size,
    which mouse the target accepts (found automatically on the first pointer action), and the
    keyboard layout and target system that `type_text` and `key` type for."""
    async with _lock:
        kvm = _get()
        info = await asyncio.to_thread(kvm.status)
    leds = info["leds"]
    return {
        "firmware": info["firmware"],
        "usb_mounted": info["usb_mounted"],
        "usb_suspended": info["usb_suspended"],
        "num_lock": bool(leds & 1),
        "caps_lock": bool(leds & 2),
        "screen": {"width": kvm.screen[0], "height": kvm.screen[1]},
        "pointer": kvm.pointer.describe(after_action=False),
        "keyboard": _keyboard(kvm),
    }


@_tool()
async def set_keyboard_layout(layout: str, target_os: str = "") -> dict:
    """Set the keyboard layout the target reads keys with ("us", "fr"…, listed by `status`),
    and optionally the system it runs: "windows" types characters missing from the layout
    as Alt codes and handles the dead keys of its French layout; "linux" and "other"
    (firmware setup, installer, any other system) type only the layout's characters.
    Use it when typed text comes out wrong. It applies to `type_text` and `key`, and to every
    agent using this server: there is one target. Returns the new keyboard settings."""
    async with _lock:
        kvm = _get()
        kvm.set_layout(layout.strip(), target_os.strip() or None)
        return _keyboard(kvm)


@_tool(structured_output=False)
async def recalibrate_pointer(screenshot: bool = True) -> list:
    """Test again, now, which mouse the target accepts and how far it moves the cursor.
    Use it when clicks land beside the point, when the cursor did not follow, or after the
    screen changed kind (firmware setup, boot menu, operating system) without a restart;
    a restart of the target is detected by itself. The test moves the cursor: with the
    relative mouse it visits the top-left corner and a few points, and takes a few seconds.
    It ends where the cursor was last sent, or at the centre of the screen. Nothing is clicked."""
    return await _act("Pointer recalibrated.", lambda k: k.pointer.recalibrate(), screenshot, pointer=True)


def main() -> None:
    """Serves one client on stdio, or, with KVM_LISTEN=host:port, every client
    that connects to http://host:port/mcp.

    The capture dongle gives its picture to one process at a time, and two
    processes writing to the board would mix their replies: where several
    agents share the target, one server must hold both and the agents connect
    to it. Requests carry no session, so a restart of the server does not
    break the clients."""
    listen = os.environ.get("KVM_LISTEN", "").strip()
    if not listen:
        mcp.run()
        return
    host, _, port = listen.rpartition(":")
    # A server stopped in the middle of an action leaves its keys and buttons
    # held on the target, and nothing else would release them.
    try:
        _get().release_all()
    except LinkError:
        pass  # no board for now: the first action will say so
    mcp.run("streamable-http", host=host or "127.0.0.1", port=int(port), stateless_http=True)


if __name__ == "__main__":
    main()
