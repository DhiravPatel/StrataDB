"""A headless Chrome driven over the DevTools protocol, with nothing but the
standard library.

The protocol runs over a pipe (--remote-debugging-pipe), not over a network
port: no other process of the machine can drive the browser, and no WebSocket
client is needed. There are no threads: events are handled while an answer is
awaited, so a page reports its problems in order.
"""

from __future__ import annotations

import base64
import json
import os
import select
import shutil
import signal
import subprocess
import sys
import time
from pathlib import Path
from urllib.parse import unquote, urlsplit

IS_MAC = sys.platform == "darwin"
CALL_TIMEOUT = 60.0
#: How often a condition is asked for while waiting for it.
POLL = 0.03

CANDIDATES = [
    "google-chrome", "google-chrome-stable", "chromium", "chromium-browser", "chrome", "microsoft-edge",
    "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
    "/Applications/Chromium.app/Contents/MacOS/Chromium",
    "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
]

FLAGS = [
    "--headless=new", "--remote-debugging-pipe", "--no-first-run", "--no-default-browser-check",
    "--disable-background-networking", "--disable-component-update", "--disable-default-apps", "--disable-extensions",
    "--disable-sync", "--disable-features=Translate,MediaRouter,OptimizationHints", "--disable-search-engine-choice-screen",
    "--disable-background-timer-throttling", "--disable-renderer-backgrounding", "--disable-backgrounding-occluded-windows",
    "--metrics-recording-only", "--mute-audio", "--force-color-profile=srgb", "--lang=en-US",
    "--password-store=basic", "--use-mock-keychain", "--window-size=1440,900",
]

# Chrome reads commands from descriptor 3 and writes answers to descriptor 4.
EXEC = """
import fcntl, os, sys
r, w = (fcntl.fcntl(int(n), fcntl.F_DUPFD, 10) for n in sys.argv[1:3])
os.dup2(r, 3)
os.dup2(w, 4)
os.closerange(5, 64)
os.execvp(sys.argv[3], sys.argv[3:])
"""


class BrowserError(Exception):
    """The browser or the script in the page failed."""


class WaitError(AssertionError):
    """A condition did not come true in time."""


def find_browser(wanted: str | None = None) -> str | None:
    for name in [wanted] if wanted else [os.environ.get("CHROME"), *CANDIDATES]:
        path = name and (shutil.which(name) or (name if os.access(name, os.X_OK) else None))
        if path:
            return path
    return None


class Browser:
    """One browser process with a profile of its own."""

    def __init__(self, path: str, profile: Path, log: Path, sandbox: bool = True):
        from_us, to_us = os.pipe(), os.pipe()
        self.out, self.inp = from_us[1], to_us[0]
        flags = [*FLAGS, f"--user-data-dir={profile}", *([] if sandbox else ["--no-sandbox"]), "about:blank"]
        with log.open("wb") as errors:
            self.process = subprocess.Popen(
                [sys.executable, "-c", EXEC, str(from_us[0]), str(to_us[1]), path, *flags],
                pass_fds=(from_us[0], to_us[1]), stdin=subprocess.DEVNULL, stdout=errors, stderr=errors, start_new_session=True,
            )
        os.close(from_us[0])
        os.close(to_us[1])
        self.pages: dict[str, Page] = {}
        self.downloads: dict[str, dict] = {}
        self._answers: dict[int, dict] = {}
        self._buffer = b""
        self._next = 0
        self.version = self.call("Browser.getVersion")["product"]

    # -- Protocol

    def send(self, method: str, params: dict | None = None, session: str | None = None) -> int:
        self._next += 1
        message = {"id": self._next, "method": method, "params": params or {}}
        if session:
            message["sessionId"] = session
        data = json.dumps(message).encode() + b"\0"
        while data:
            data = data[os.write(self.out, data):]
        return self._next

    def call(self, method: str, params: dict | None = None, session: str | None = None, timeout: float = CALL_TIMEOUT) -> dict:
        n = self.send(method, params, session)
        until = time.monotonic() + timeout
        while n not in self._answers:
            if not self.pump(until - time.monotonic()):
                raise BrowserError(f"{method} was not answered within {timeout:.0f} s")
        answer = self._answers.pop(n)
        if "error" in answer:
            raise BrowserError(f"{method}: {answer['error'].get('message')}")
        return answer["result"]

    def pump(self, wait: float = 0.0) -> bool:
        """Handles what the browser sent. False when nothing came in time."""
        if not select.select([self.inp], [], [], max(0.0, wait))[0]:
            return False
        chunk = os.read(self.inp, 1 << 20)
        if not chunk:
            raise BrowserError("the browser has ended")
        *messages, self._buffer = (self._buffer + chunk).split(b"\0")
        for raw in messages:
            m = json.loads(raw)
            if "id" in m:
                self._answers[m["id"]] = m
            elif m.get("sessionId") in self.pages:
                self.pages[m["sessionId"]].event(m["method"], m["params"])
            elif m["method"].startswith("Browser.download"):
                self.downloads.setdefault(m["params"]["guid"], {}).update(m["params"])
        # Answers to messages that nobody waits for must not pile up.
        while len(self._answers) > 1000:
            self._answers.pop(next(iter(self._answers)))
        return True

    # -- Pages

    def new_context(self, downloads: Path) -> str:
        """Storage and cookies of its own, as a fresh profile has them."""
        context = self.call("Target.createBrowserContext", {"disposeOnDetach": True})["browserContextId"]
        self.call("Browser.setDownloadBehavior", {"behavior": "allowAndName", "browserContextId": context, "downloadPath": str(downloads), "eventsEnabled": True})
        return context

    def drop_context(self, context: str) -> None:
        for session in [s for s, p in self.pages.items() if p.context == context]:
            del self.pages[session]
        self.call("Target.disposeBrowserContext", {"browserContextId": context})

    def close(self) -> None:
        try:
            self.call("Browser.close", timeout=5)
        except (BrowserError, OSError):
            pass
        try:
            self.process.wait(5)
        except subprocess.TimeoutExpired:
            os.killpg(self.process.pid, signal.SIGKILL)
            self.process.wait()
        for fd in (self.out, self.inp):
            os.close(fd)


# -- Keys ------------------------------------------------------------------------

MODIFIERS = {"Alt": 1, "Ctrl": 2, "Meta": 4, "Shift": 8}
MODIFIER_KEYS = {"Alt": ("Alt", "AltLeft", 18), "Ctrl": ("Control", "ControlLeft", 17), "Meta": ("Meta", "MetaLeft", 91), "Shift": ("Shift", "ShiftLeft", 16)}
NAMED = {
    "Tab": 9, "Enter": 13, "Escape": 27, "PageUp": 33, "PageDown": 34, "End": 35, "Home": 36, "ArrowLeft": 37, "ArrowUp": 38,
    "ArrowRight": 39, "ArrowDown": 40, "Delete": 46, "Backspace": 8, **{f"F{n}": 111 + n for n in range(1, 13)},
}
SIGNS = {"[": ("BracketLeft", 219, "{"), "]": ("BracketRight", 221, "}"), "/": ("Slash", 191, "?"), " ": ("Space", 32, " "), ".": ("Period", 190, ">")}


def key_event(name: str, shift: bool) -> dict:
    """key, code, key code and, when it writes something, the text of one key."""
    if name == "Space":
        name = " "
    if name in NAMED:
        text = {"Enter": "\r"}.get(name)
        return {"key": name, "code": name, "windowsVirtualKeyCode": NAMED[name], **({"text": text} if text else {})}
    if name in SIGNS:
        code, number, shifted = SIGNS[name]
        c = shifted if shift else name
        return {"key": c, "code": code, "windowsVirtualKeyCode": number, "text": c}
    c = name.upper() if shift else name.lower()
    return {"key": c, "code": f"{'Digit' if c.isdigit() else 'Key'}{name.upper()}", "windowsVirtualKeyCode": ord(name.upper()), "text": c}


class Page:
    """A tab. `problems` collects what no page may cause: errors in the console,
    exceptions, answers with an error status, requests to other hosts, and
    addresses that contain one of the `secrets`."""

    def __init__(self, browser: Browser, context: str, origin: str, scripts: list[str], ui_dir: Path | None = None, size: tuple[int, int] = (1440, 900), secrets: list[str] | None = None):
        self.browser, self.context, self.origin, self.ui_dir, self.secrets = browser, context, origin, ui_dir, secrets or []
        self.problems: list[str] = []
        self.failed: list[tuple[int, str, str]] = []  # (status, method, path)
        self.requests: list[tuple[str, str]] = []
        self.asked: list[str] = []  # dialogs of the browser itself ("leave this page?")
        self._methods: dict[str, tuple[str, str]] = {}
        self.target = browser.call("Target.createTarget", {"url": "about:blank", "browserContextId": context, "newWindow": True})["targetId"]
        self.session = browser.call("Target.attachToTarget", {"targetId": self.target, "flatten": True})["sessionId"]
        browser.pages[self.session] = self
        for domain in ("Page", "Runtime", "Log", "Network", "Accessibility"):
            self.call(f"{domain}.enable")
        self.call("Emulation.setFocusEmulationEnabled", {"enabled": True})
        self.call("Emulation.setLocaleOverride", {"locale": "en-US"})
        self.call("Emulation.setTimezoneOverride", {"timezoneId": "UTC"})
        self.resize(*size)
        self.media()
        for source in scripts:
            self.call("Page.addScriptToEvaluateOnNewDocument", {"source": source})
        if ui_dir:
            self.call("Fetch.enable", {"patterns": [{"urlPattern": f"{origin}/assets/*", "requestStage": "Response"}]})

    def call(self, method: str, params: dict | None = None, timeout: float = CALL_TIMEOUT) -> dict:
        return self.browser.call(method, params, self.session, timeout)

    # -- Events

    def event(self, method: str, p: dict) -> None:
        handler = getattr(self, "on_" + method.replace(".", "_"), None)
        if handler:
            handler(p)

    def on_Runtime_exceptionThrown(self, p: dict) -> None:
        d = p["exceptionDetails"]
        self.problems.append(f"exception: {d.get('exception', {}).get('description') or d.get('text')}")

    def on_Runtime_consoleAPICalled(self, p: dict) -> None:
        if p["type"] in ("error", "warning", "assert"):
            self.problems.append(f"console.{p['type']}: " + " ".join(str(a.get("value", a.get("description"))) for a in p["args"]))

    def on_Log_entryAdded(self, p: dict) -> None:
        e = p["entry"]
        # Answers with an error status are kept in `failed`.
        if e["level"] in ("error", "warning") and not (e["source"] == "network" and "responded with a status" in e["text"]):
            self.problems.append(f"{e['source']} {e['level']}: {e['text']} {e.get('url', '')}")

    def on_Network_requestWillBeSent(self, p: dict) -> None:
        url = p["request"]["url"]
        if url.startswith(("data:", "blob:")):
            return
        if not url.startswith(self.origin + "/"):
            self.problems.append(f"request to another host: {url}")
        if any(s in unquote(url) for s in self.secrets):
            self.problems.append(f"a token or password in an address: {urlsplit(url).path}")
        self._methods[p["requestId"]] = (p["request"]["method"], urlsplit(url).path)
        self.requests.append(self._methods[p["requestId"]])

    def on_Network_responseReceived(self, p: dict) -> None:
        status = p["response"]["status"]
        if status >= 400:
            method, path = self._methods.get(p["requestId"], ("?", p["response"]["url"]))
            self.failed.append((status, method, path))

    def on_Page_javascriptDialogOpening(self, p: dict) -> None:
        self.asked.append(p["type"])
        self.browser.send("Page.handleJavaScriptDialog", {"accept": True}, self.session)

    def on_Fetch_requestPaused(self, p: dict) -> None:
        """--ui-dir: the files of the source tree in place of the embedded ones."""
        path = self.ui_dir / urlsplit(p["request"]["url"]).path.removeprefix("/assets/")
        if p.get("responseStatusCode") != 200 or not path.is_file():
            self.browser.send("Fetch.continueRequest", {"requestId": p["requestId"]}, self.session)
            return
        headers = [x for x in p["responseHeaders"] if x["name"].lower() not in ("content-length", "etag")]
        self.browser.send("Fetch.fulfillRequest", {"requestId": p["requestId"], "responseCode": 200, "responseHeaders": headers, "body": base64.b64encode(path.read_bytes()).decode()}, self.session)

    # -- The page

    def goto(self, path: str = "/") -> None:
        self.call("Page.navigate", {"url": self.origin + path})
        self.wait("document.readyState === 'complete' && location.href !== 'about:blank'", what="the page to load")

    def reload(self) -> None:
        self.js("window.__old = true")
        self.call("Page.reload")
        self.wait("!window.__old && document.readyState === 'complete'", what="the page to load again")

    def resize(self, width: int, height: int, scale: float = 1) -> None:
        self.call("Emulation.setDeviceMetricsOverride", {"width": width, "height": height, "deviceScaleFactor": scale, "mobile": False})

    def media(self, scheme: str = "light") -> None:
        self.call("Emulation.setEmulatedMedia", {"features": [{"name": "prefers-color-scheme", "value": scheme}, {"name": "prefers-reduced-motion", "value": "reduce"}]})

    def js(self, expression: str, *args):
        """The value of an expression, True for an element; `args` are its a, b, c and d."""
        source = f"(async (a, b, c, d) => {{ const v = await ({expression}); return v instanceof Node ? true : v; }})({', '.join(json.dumps(x) for x in args)})"
        r = self.call("Runtime.evaluate", {"expression": source, "awaitPromise": True, "returnByValue": True, "userGesture": True})
        if "exceptionDetails" in r:
            d = r["exceptionDetails"]
            raise BrowserError(f"{d.get('exception', {}).get('description') or d.get('text')}\n  in: {expression}")
        return r["result"].get("value")

    def wait(self, expression: str, *args, timeout: float = 30, what: str = ""):
        """Waits until the expression is truthy, and returns its value."""
        until = time.monotonic() + timeout
        while True:
            value, error = None, ""
            try:
                value = self.js(expression, *args)
            except BrowserError as e:  # the page may be loading
                error = str(e)
            if value:
                return value
            if time.monotonic() > until:
                raise WaitError(f"waited {timeout:.0f} s for {what or expression}{' with ' + repr(args) if args else ''}; last: {error or value!r}")
            self.browser.pump(POLL)

    def screenshot(self, path: Path) -> None:
        path.write_bytes(base64.b64decode(self.call("Page.captureScreenshot", timeout=20)["data"]))

    # -- Input. Real events: the page sees what a user's keys and mouse cause.

    def key(self, keys: str, times: int = 1) -> None:
        """'F5', 'Alt+Shift+Q', 'Mod+C': Mod is Cmd on a Mac and Ctrl elsewhere."""
        *mods, name = ["+" if k == "" else k for k in keys.split("+")]
        mods = [("Meta" if IS_MAC else "Ctrl") if m == "Mod" else m for m in mods]
        bits = sum(MODIFIERS[m] for m in mods)
        e = key_event(name, "Shift" in mods)
        if any(m != "Shift" for m in mods):
            e.pop("text", None)
        held = 0
        for m in mods:
            held += MODIFIERS[m]
            self._modifier("rawKeyDown", m, held)
        for _ in range(times):
            self.call("Input.dispatchKeyEvent", {"type": "keyDown" if "text" in e else "rawKeyDown", "modifiers": bits, **e})
            self.call("Input.dispatchKeyEvent", {"type": "keyUp", "modifiers": bits, **{k: v for k, v in e.items() if k != "text"}})
        for m in reversed(mods):
            held -= MODIFIERS[m]
            self._modifier("keyUp", m, held)

    def _modifier(self, kind: str, name: str, held: int) -> None:
        key, code, number = MODIFIER_KEYS[name]
        self.call("Input.dispatchKeyEvent", {"type": kind, "key": key, "code": code, "windowsVirtualKeyCode": number, "modifiers": held})

    def write(self, text: str) -> None:
        """Types into the focused field, letter by letter."""
        for c in text:
            e = {"key": c, "text": c, "unmodifiedText": c}
            self.call("Input.dispatchKeyEvent", {"type": "keyDown", **e})
            self.call("Input.dispatchKeyEvent", {"type": "keyUp", "key": c})

    def insert(self, text: str) -> None:
        """Puts text into the focused field at once, as an input method does."""
        self.call("Input.insertText", {"text": text})

    def mouse(self, kind: str, x: float, y: float, button: str = "none", count: int = 0, modifiers: int = 0) -> None:
        self.call("Input.dispatchMouseEvent", {"type": kind, "x": x, "y": y, "button": button, "clickCount": count, "modifiers": modifiers, "buttons": 1 if button == "left" and kind != "mouseReleased" else 0})

    def click_at(self, x: float, y: float, button: str = "left", count: int = 1, modifiers: int = 0) -> None:
        self.mouse("mouseMoved", x, y, modifiers=modifiers)
        for n in range(1, count + 1):
            self.mouse("mousePressed", x, y, button, n, modifiers)
            self.mouse("mouseReleased", x, y, button, n, modifiers)
