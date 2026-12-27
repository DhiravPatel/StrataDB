"""The studio as its user sees it: the actions that the tests are written in.

Everything waits for what it needs; nothing waits for a length of time.
"""

from __future__ import annotations

import json
import time
from pathlib import Path

from .cdp import MODIFIERS, Browser, BrowserError, Page, WaitError
from .stack import Stack, http

TOOL = ".workspaces > .dock:not([hidden]) .dock-panel:not([hidden]) > .query-tool"
DIALOG = "dialog.dialog[open]"
MENU = ".menu-host .menu-item"


class App:
    """One page with the studio, and the asserts of the test it is in."""

    def __init__(self, browser: Browser, stack: Stack, downloads: Path, ui_dir: Path | None):
        self.browser, self.stack, self.downloads, self.ui_dir = browser, stack, downloads, ui_dir
        self.script = (Path(__file__).parent / "page.js").read_text(encoding="utf-8")
        self.context = browser.new_context(downloads)
        self.pages: list[Page] = []
        # The page asks how far a running query is; it may have ended by then.
        self.allowed: list[tuple[int, str]] = [(404, "/query/")]

    # -- Opening

    def open(self, *, prefs: dict | None = None, storage: dict | None = None, origin: str | None = None, scheme: str = "light", size: tuple[int, int] = (1440, 900), ready: bool = True) -> "App":
        """Opens the studio in a new window; prefs and storage are as a visitor
        before left them (keys without the prefix `strata-studio:`)."""
        kept = {**({"prefs": prefs} if prefs else {}), **(storage or {})}
        before = "" if not kept else "if (!sessionStorage.__seeded) { sessionStorage.__seeded = '1'; for (const [k, v] of Object.entries(%s)) localStorage.setItem('strata-studio:' + k, JSON.stringify(v)); }" % json.dumps(kept)
        self.page = Page(self.browser, self.context, origin or self.stack.main, [self.script, before], self.ui_dir, size, self.stack.secrets())
        self.page.media(scheme)
        self.pages.append(self.page)
        self.page.goto()
        if ready:
            self.ready()
        return self

    def ready(self) -> None:
        self.page.wait("!document.querySelector('#app').hidden && __t.one('#tree .tree-row')", what="the Object Explorer")

    def allow(self, status: int, path: str) -> None:
        """The test causes answers with this error status itself."""
        self.allowed.append((status, path))

    def check_clean(self) -> None:
        """No page reported a problem that its test did not announce, or keeps a
        token or the password where scripts and other tabs can read it."""
        kept = [page.js("new Promise(r => setTimeout(r)).then(() => JSON.stringify([location.href, document.cookie, { ...localStorage }, { ...sessionStorage }, document.documentElement.outerHTML]))")
                for page in self.pages]
        while self.browser.pump():
            pass
        wrong = [p for page in self.pages for p in page.problems]
        wrong += ["a token or the password is in the page, its storage, cookies or address" for text in kept if any(s in text for s in self.stack.secrets())]
        wrong += [f"{method} {path} was answered with {status}" for page in self.pages for status, method, path in page.failed
                  if not any(s == status and p in path for s, p in self.allowed)]
        assert not wrong, "the page reported:\n  " + "\n  ".join(wrong)

    # -- Mouse

    def click(self, css: str, text: str | None = None, *, button: str = "left", count: int = 1, mods: str = "", at: str = "first", timeout: float = 30) -> None:
        """Clicks the visible element with this selector, and name or text, once
        it has stopped moving and nothing covers it."""
        until = time.monotonic() + timeout
        last = None
        while True:
            spot = self.page.js("__t.spot(a, b, c)", css, text, at)
            if spot == last and "x" in spot:
                break
            if time.monotonic() > until:
                raise WaitError(f"cannot click {css}{f' {text!r}' if text else ''}: {spot.get('why', 'it keeps moving')}")
            last = spot
            self.page.js("new Promise(r => requestAnimationFrame(() => r(true)))")
        self.page.click_at(spot["x"], spot["y"], button, count, sum(MODIFIERS[m] for m in mods.split("+") if m))

    def hover(self, css: str, text: str | None = None) -> None:
        self.page.wait("__t.one(a, b)", css, text)
        spot = self.page.js("__t.spot(a, b)", css, text)
        self.page.mouse("mouseMoved", spot["x"], spot["y"])

    # -- Menus, tabs, tree

    def menu(self, *labels: str) -> None:
        """Tools > Export Data…: opens the menu and picks the entry, with the mouse."""
        self.click(".menubar-item", labels[0])
        self.pick(*labels[1:])

    def pick(self, *labels: str) -> None:
        for i, label in enumerate(labels):
            self.page.wait("__t.all(a).find(x => x.querySelector('.menu-label').textContent === b)", MENU, label, what=f"the menu entry {label}")
            index = self.page.js("__t.all(a).findIndex(x => x.querySelector('.menu-label').textContent === b)", MENU, label)
            spot = self.page.js("(() => { const r = __t.all(a)[b].getBoundingClientRect(); return { x: r.left + 20, y: r.top + r.height / 2 }; })()", MENU, index)
            self.page.mouse("mouseMoved", spot["x"], spot["y"])
            if i == len(labels) - 1:
                self.page.click_at(spot["x"], spot["y"])

    def menu_items(self) -> list[dict]:
        return self.page.js("__t.all('.menu-host > .menu > li > .menu-item').map(b => ({ label: b.querySelector('.menu-label').textContent, off: b.getAttribute('aria-disabled') === 'true', tip: b.dataset.tip || '' }))")

    def wait_menu(self) -> list[dict]:
        """The entries of the menu that is open."""
        self.page.wait("__t.one(a)", MENU, what="a menu")
        return self.menu_items()

    def tab(self, title: str) -> None:
        """A tab of the workbench or of a Query Tool, or inside a panel."""
        if self.page.js("__t.one('.dock-tab, .tabs-tab', a)?.getAttribute('aria-selected') === 'true'", title):
            return
        self.click(".dock-tab, .tabs-tab", title)
        self.page.wait("__t.one('.dock-tab, .tabs-tab', a)?.getAttribute('aria-selected') === 'true'", title)

    def tabs(self) -> list[str]:
        return self.page.js("__t.all('.workspaces > .dock > * > * > .dock-bar .dock-tab, .workspaces > .dock > .dock-stack > .dock-bar .dock-tab').map(x => x.querySelector('.dock-title').textContent)")

    ROW = "__t.all('#tree .tree-row').find(r => r.querySelector('.tree-name').textContent === a)"

    def row(self, label: str, **how) -> None:
        """Clicks an object of the Object Explorer."""
        self.page.wait(self.ROW, label, what=f"{label} in the Object Explorer")
        self.click("#tree .tree-row .tree-name", label, **how)

    def expand(self, *labels: str) -> None:
        """Opens these objects one after the other, with the keyboard."""
        for label in labels:
            self.row(label)
            self.page.wait(f"{self.ROW}?.getAttribute('aria-selected') === 'true'", label)
            if self.page.js(f"{self.ROW}.getAttribute('aria-expanded')", label) == "false":
                self.page.key("ArrowRight")
            self.page.wait(f"{self.ROW}?.getAttribute('aria-expanded') === 'true' && !{self.ROW}.querySelector('.spinner')", label, what=f"{label} to open")

    def tree(self) -> list[str]:
        return self.page.js("__t.all('#tree .tree-row').map(r => __t.nameOf(r))")

    def connect(self, name: str = "alpha") -> None:
        self.expand(name)
        self.page.wait("__t.all('#tree .tree-name').some(x => x.textContent === 'Databases')", what=f"the objects of {name}")

    # -- The Query Tool

    def query_tool(self, server: str = "alpha") -> None:
        """Opens a new one for a server with the button above the tree."""
        self.row(server)
        before = len(self.tabs())
        self.click(".toolbar .icon-btn", "Query Tool")
        self.page.wait("__t.one(a)", TOOL, what="the Query Tool")
        self.page.wait("__t.focused()?.matches('.editor textarea')", what="the cursor in the editor")
        assert len(self.tabs()) == before + 1, self.tabs()

    def text(self, sql: str) -> None:
        """Replaces the text of the editor."""
        self.click(f"{TOOL} [role=tab]", "Query")
        self.page.js("(() => { const x = __t.one(a); x.focus(); x.select(); })()", f"{TOOL} .editor textarea")
        self.page.insert(sql)
        self.page.wait("__t.one(a).value === b", f"{TOOL} .editor textarea", sql)

    def idle(self, timeout: float = 60) -> None:
        self.page.wait("(() => { const b = __t.one(`${a} .icon-btn`, 'Execute script'); return b && b.getAttribute('aria-disabled') !== 'true'; })()", TOOL, timeout=timeout, what="the query to end")

    def wait_running(self) -> None:
        """Until the server says that it works on the query of this tool."""
        self.page.wait("import('/assets/js/api.js').then(m => m.server('alpha').queries()).then(r => r.queries.some(q => q.state === 'running'))", what="the query to run on the server")

    def status(self) -> str:
        return self.page.js("__t.one(a).innerText.replace(/\\s+/g, ' ')", f"{TOOL} .statusbar")

    def run(self, sql: str | None = None, key: str = "F5", expect: str = "Query complete", timeout: float = 60) -> str:
        """Runs the text of the editor and waits for how it ends."""
        if sql is not None:
            self.text(sql)
        self.page.js("__t.one(a).querySelector('[role=status]').textContent = ''", f"{TOOL} .statusbar")
        self.page.key(key)
        self.page.wait("/Query (complete|failed|refused|cancelled) \\d/.test(__t.one(a).innerText)", f"{TOOL} .statusbar", timeout=timeout, what="the end of the query")
        self.idle()
        status = self.status()
        if expect not in status:
            raise AssertionError(f"{status}\n{self.messages()}")
        return status

    def messages(self) -> str:
        """What the Messages tab says about the last run."""
        self.tab("Messages")
        return self.page.wait("__t.one(a)?.innerText", f"{TOOL} .messages", what="messages")

    def grid(self) -> dict:
        """What the results grid shows: heads, types, and the cells of the rows on screen."""
        self.tab("Data Output")
        self.page.wait("__t.one(a)", f"{TOOL} .grid-wrap", what="the results grid")
        return self.page.js("""(() => { const g = __t.one(a); return g && {
            heads: [...g.querySelectorAll('.col-name')].map(x => x.textContent), types: [...g.querySelectorAll('.col-type')].map(x => x.textContent),
            numbers: [...g.querySelectorAll('tbody .row-number')].map(x => Number(x.textContent)),
            rows: [...g.querySelectorAll('tbody tr')].map(r => [...r.querySelectorAll('td')].map(c => c.textContent)) }; })()""", f"{TOOL} .grid-wrap")

    def cell(self, row: int, column: int, **how) -> None:
        self.click(f"{TOOL} .grid tbody tr:nth-child({row + 1}) td:nth-child({column + 2})", **how)

    def range_text(self) -> str:
        return self.page.js("`${__t.one(`${a} .output-rows`).textContent} | ${__t.one(`${a} .output-pages input`).value} ${__t.one(`${a} .output-pages`).innerText.replace(/\\s+/g, ' ').trim()}`", TOOL)

    # -- Dialogs and notifications

    def dialog(self, title: str | None = None) -> None:
        self.page.wait("(() => { const d = __t.all(a).pop(); return d && (!b || d.querySelector('.dialog-title').textContent === b); })()", DIALOG, title, what=f"the dialog {title or ''}")

    def no_dialog(self) -> None:
        self.page.wait("!__t.one(a)", DIALOG, what="the dialog to close")

    def dialog_text(self) -> str:
        return self.page.js("__t.all(a).pop().innerText.replace(/[ \\t]+/g, ' ')", DIALOG)

    def dialog_button(self, label: str) -> None:
        self.click(f"{DIALOG} .dialog-footer .btn", label, at="last")

    def tab_to(self, name: str) -> None:
        """Presses Tab until the element with this name has the focus."""
        for _ in range(100):
            self.page.key("Tab")
            if self.page.js("__t.focused() && __t.nameOf(__t.focused()) === a", name):
                return
        raise AssertionError(f"Tab does not reach {name}; the focus is on {self.focused()}")

    def field(self, label: str, value: str) -> None:
        """Fills in the field with this label."""
        find = "[...document.querySelectorAll('label')].filter(l => __t.visible(l) && l.textContent.replace(' (required)', '') === a).map(l => l.control).find(Boolean)"
        self.page.wait(find, label, what=f"the field {label}")
        self.page.js(f"(() => {{ const x = {find}; x.focus(); if (x.select) x.select(); }})()", label)
        self.page.insert(value)
        self.page.wait(f"{find}.value === b", label, value)

    def toast(self, text: str, timeout: float = 30) -> None:
        """Waits for a notification that contains the text, also one that is gone again."""
        self.page.wait("__t.toasts.some(x => x.includes(a))", text, timeout=timeout, what=f"the notification {text!r}, seen {self.page.js('__t.toasts')}")

    def download(self, act) -> tuple[str, bytes]:
        """The name and the content of the file that `act` makes the browser save."""
        before = set(self.browser.downloads)
        act()
        until = time.monotonic() + 60
        while True:
            for guid, d in list(self.browser.downloads.items()):
                if guid not in before and d.get("state") == "completed":
                    return d["suggestedFilename"], (self.downloads / guid).read_bytes()
            if time.monotonic() > until:
                raise WaitError("no file was saved")
            self.browser.pump(0.1)

    def describe(self, node: int) -> str | None:
        """What a node of the accessibility tree is in the page; None when it is hidden."""
        try:
            o = self.page.call("DOM.resolveNode", {"backendNodeId": node})["object"]["objectId"]
            return self.page.call("Runtime.callFunctionOn", {"objectId": o, "returnByValue": True, "functionDeclaration": "function () { return this.nodeType === 1 && __t.visible(this) ? __t.what(this) + ' in ' + __t.what(this.parentElement).slice(0, 80) : null; }"})["result"].get("value")
        except BrowserError:
            return None

    def stack_schema(self) -> str:
        return http(f"{self.stack.url}/api/v1/schema", headers=self.stack.headers("alpha")).decode()

    # -- Focus

    def focused(self) -> str | None:
        return self.page.js("__t.focused() && __t.what(__t.focused())")

    def focus_kept(self, after: str) -> str:
        """The focus is on something that can be seen."""
        self.page.wait("__t.focused() && __t.visible(__t.focused())", timeout=5, what=f"the focus after {after}")
        return self.focused()


__all__ = ["App", "BrowserError", "DIALOG", "MENU", "TOOL", "WaitError"]
