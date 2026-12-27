"""The tests of the studio's interface. Each gets an App with a profile of its
own and opens the pages it needs. Expected values come from the generated data
(stack.py) or from the server's API, never from the page itself."""

from __future__ import annotations

import csv
import io
import json
import re

from .app import DIALOG, TOOL, App
from .stack import ALL_ROWS, EXACT, HOSTILE, NEAR, PASSWORD

TESTS = []


def test(f):
    TESTS.append((f.__name__, f))
    return f


def equal(got, want, what: str = "") -> None:
    assert got == want, f"{what + ': ' if what else ''}got {got!r}, want {want!r}"


#: Several tests read these rows: number, service and event id, oldest first.
def acme(app: App, count: int) -> list[dict]:
    return app.stack.acme[:count]


NUMBERED = "SELECT event_id, service FROM logs WHERE attributes['n'] < {} ORDER BY attributes['n']"
EXACT_SQL = "SELECT " + ", ".join(f"attributes['{k}'] AS {k}" for k in EXACT) + " FROM logs WHERE event_id = 'exact'"


# ---------------------------------------------------------------------------
# Connecting


@test
def login_and_first_server(app: App) -> None:
    """The password, a wrong and a right token, editing and removing a server."""
    app.allow(401, "/api/")
    app.open(origin=app.stack.empty, ready=False)
    p, token = app.page, app.stack.tokens["alpha"]
    p.wait("document.querySelector('#login').open && document.activeElement.id === 'login-password'", what="the login")
    for scheme in ("dark", "light"):
        p.media(scheme)
        for size, scale in [((720, 450), 2), ((1024, 768), 1), ((1440, 900), 1)]:
            p.resize(*size, scale)
            equal([*p.js("__t.contrast()"), *p.js("__t.layout()"), *unnamed(app)], [], f"the login, {scheme}, {size}")
    p.write("not-the-password")
    p.key("Enter")
    p.wait("__t.one('.login-error')?.textContent", what="the refusal of a wrong password")
    p.key("Escape")
    assert p.js("document.querySelector('#login').open"), "Escape closed the login"
    p.js("document.querySelector('#login-password').select()")
    p.write(PASSWORD)
    p.key("Enter")
    app.ready()
    equal(app.tree()[0], "Servers (0)")

    app.click(".quick-link", "Add New Server")
    app.dialog("Register - Server")
    app.field("Name", "first")
    app.click(f"{DIALOG} [role=tab]", "Connection")
    app.field("Host name/address", "127.0.0.1")
    app.field("Port", str(app.stack.server.port))
    app.field("API token", "sdb_wrong")
    app.dialog_button("Test")
    app.dialog("Test Connection")
    assert "did not accept the token" in app.dialog_text(), app.dialog_text()
    p.key("Escape")
    app.dialog("Register - Server")
    app.dialog_button("Save")
    p.wait("__t.one(a)?.innerText.includes('rejected the API token')", f"{DIALOG} .form-error", what="the refusal of the token")
    equal(app.tree()[0], "Servers (0)", "a server that was refused is not saved")

    app.field("API token", token)
    equal(p.js("__t.all('input').filter(x => x.value === a).map(x => x.type)", token), ["password"], "fields that show the token as dots")
    p.key("Enter")  # saves from any text field
    app.no_dialog()
    app.toast("Server first registered.")
    p.wait("__t.all('#tree .tree-name').some(x => x.textContent === 'Databases')", what="the objects of the new server")
    kept = p.js("JSON.stringify([{ ...localStorage }, { ...sessionStorage }, document.documentElement.outerHTML, [...document.querySelectorAll('input, textarea')].map(x => x.value)])")
    assert token[:16] not in kept, "the token is in the browser"

    # Another address needs the token again; the dialog says so before the studio does.
    app.row("first")
    app.menu("Object", "Properties...")
    app.dialog("first")
    app.click(f"{DIALOG} [role=tab]", "Connection")
    app.field("Port", "1")
    p.wait("__t.all('label').some(x => x.textContent.startsWith('API token (enter it again)'))")
    app.dialog_button("Close")
    app.dialog("Warning")
    app.dialog_button("Yes")
    app.no_dialog()

    # A whole address is taken apart when the field is left, and also when Enter
    # saves it: HTTPS then checks the certificate, whatever was stored before.
    app.allow(502, "/api/servers/first/")  # nothing answers at the new address
    p.js("import('/assets/js/api.js').then(m => m.studio.updateConnection('first', { url: a, token: b, tls_verify: false })).then(() => import('/assets/js/shell/servers.js')).then(m => m.servers.reload())", app.stack.url, token)
    app.row("first")
    app.menu("Object", "Properties...")
    app.dialog("first")
    app.click(f"{DIALOG} [role=tab]", "Connection")
    app.field("Port", "1")
    app.field("API token (enter it again)", token)
    app.field("Host name/address", "https://127.0.0.1:1")
    p.key("Enter")
    app.no_dialog()
    saved = p.js("import('/assets/js/api.js').then(m => m.studio.connections()).then(r => r.connections[0])")
    equal((saved["url"], saved["tls_verify"]), ("https://127.0.0.1:1", True))

    app.row("first")
    app.menu("Object", "Remove Server")
    app.dialog("Remove server?")
    app.dialog_button("Yes")
    app.toast("Server first removed.")
    p.wait("__t.one('#tree .tree-row').innerText.includes('(0)')", what="the server to leave the tree")
    app.focus_kept("removing the selected server")


@test
def session_that_ends(app: App) -> None:
    """The login covers the page, and what was open is still there after it."""
    app.allow(401, "/api/")
    app.open(origin=app.stack.empty, ready=False)
    p = app.page
    p.wait("document.querySelector('#login').open")
    p.write(PASSWORD)
    p.key("Enter")
    app.ready()
    app.menu("File", "Preferences")
    p.wait("__t.one('.prefs')")
    p.js("window.__same = true")
    p.call("Network.clearBrowserCookies")
    p.js("import('/assets/js/api.js').then(m => m.studio.connections()).then(() => true, () => true)")
    p.wait("document.querySelector('#login').open", what="the login after the session ended")
    p.write(PASSWORD)
    p.key("Enter")
    p.wait("!document.querySelector('#login').open", what="the end of the login")
    assert p.js("window.__same && Boolean(__t.one('.prefs'))"), "the page was loaded again"


# ---------------------------------------------------------------------------
# Object Explorer


@test
def object_tree(app: App) -> None:
    """Objects by mouse and keyboard, the panels that follow, filter and search."""
    app.open()
    p = app.page
    app.connect("alpha")
    app.expand("Databases")
    p.wait("__t.all('#tree .tree-name').some(x => x.textContent === 'logs')", what="only children to open by themselves")
    app.expand("logs", "Columns", "Attribute Keys")
    tree = app.tree()
    columns = [c for t in json.loads(app.stack_schema())["tables"] if t["name"] == "logs" for c in t["columns"]]
    for c in columns:
        assert f"{c['name']} {c['type']}" in tree, f"{c} is not in {tree}"
    for key in ("region", "status", "n", "big"):
        assert any(x.startswith(f"attributes['{key}']") for x in tree), f"{key} is not in {tree}"

    app.row("logs")
    for title, wanted in [("Properties", "logs"), ("SQL", "SELECT"), ("Statistics", "Rows"), ("Dependencies", "acme"), ("Dependents", "")]:
        app.tab(title)
        p.wait("(() => { const x = __t.one('.workspaces > .dock:not([hidden]) .dock-stack[data-stack=main] .dock-panel:not([hidden])'); return x && !x.querySelector('.spinner') && [x.innerText, ...[...x.querySelectorAll('input, textarea')].map(i => i.value)].join(' ').trim().includes(a); })()", wanted, what=f"the content of {title}")

    # Up and down move, left closes, F10 opens the menu.
    app.row("logs")
    p.key("ArrowLeft")
    p.wait(f"{app.ROW}.getAttribute('aria-expanded') === 'false'", "logs")
    p.key("ArrowDown")
    p.wait(f"{app.ROW}.getAttribute('aria-selected') === 'true'", "system.query_log")
    p.key("ArrowUp")
    p.key("Shift+F10")
    labels = [x["label"] for x in app.wait_menu()]
    for wanted in ("Count Rows", "Scripts", "View/Edit Data", "Query Tool"):
        assert wanted in labels, f"{wanted} is not in {labels}"
    p.key("Escape")
    p.wait("!document.querySelector('.menu-host')")
    assert "logs" in (app.focused() or ""), f"the focus is on {app.focused()}"

    app.row("logs", button="right")
    app.pick("Count Rows")
    app.toast(f"Table rows counted: {ALL_ROWS:,}")

    app.click(".toolbar .icon-btn", "Filter Objects")
    p.write("severity")
    p.key("Enter")
    p.wait("__t.all('#tree .tree-row').every(r => /severity|log|Columns|Tables|default|Databases|alpha|Servers/.test(r.innerText))", what="the filter")
    assert "severity string" in app.tree(), app.tree()
    app.click(".toolbar .icon-btn", "Filter Objects")
    p.wait("__t.focused()?.matches('.explorer-filter input')")
    p.js("__t.focused().select()")
    p.key("Backspace")
    p.key("Enter")
    p.wait("__t.all('#tree .tree-name').some(x => x.textContent === 'beta')", what="all objects again")

    app.row("logs")
    p.key("Alt+Shift+S")
    app.dialog()
    p.insert("trace_id")
    p.key("Enter")
    p.wait("__t.one('.explorer-search-count').textContent === '2 matches found'", what="the result of the search")
    app.click(f"{DIALOG} tbody tr", count=2)
    p.wait(f"{app.ROW}?.getAttribute('aria-selected') === 'true'", "trace_id", what="the found column to be selected")


@test
def view_data(app: App) -> None:
    """View/Edit Data, its filter from a cell, and text that must stay text."""
    app.open()
    p = app.page
    app.connect("alpha")
    app.expand("Databases")
    app.row("logs", button="right")
    app.pick("View/Edit Data", "First 100 Rows")
    p.wait("__t.one(a)?.innerText.includes('Total rows: 100')", f"{TOOL} .statusbar", what="100 rows")
    app.idle()
    grid = app.grid()
    equal(grid["numbers"][:3], [1, 2, 3])
    ids = grid["heads"].index("event_id")
    times = [r["event_time"] for r in app.stack.query("SELECT event_time, event_id FROM logs ORDER BY event_time LIMIT 20")]
    equal([r[grid["heads"].index("event_time")] for r in grid["rows"][:20]], times)
    body = grid["heads"].index("body")
    row = next(i for i, r in enumerate(grid["rows"]) if r[ids] == "hostile")
    equal(grid["rows"][row][body], HOSTILE.replace("\u202e", "[U+202E]"))
    equal(p.js("[document.title, document.querySelectorAll('.grid img').length]"), ["StrataStudio", 0])

    service = grid["heads"].index("service")
    wanted = grid["rows"][5][service]
    app.cell(5, service)
    app.click(f"{TOOL} .icon-btn", "Filter options")
    app.pick("Filter by Selection")
    p.wait("__t.one(a).value.includes(b)", f"{TOOL} .editor textarea", f"service = '{wanted}'")
    app.idle()
    p.wait("(() => { const rows = __t.all(a); return rows.length > 5; })()", f"{TOOL} .grid tbody tr")
    grid = app.grid()
    equal({r[service] for r in grid["rows"]}, {wanted})


# ---------------------------------------------------------------------------
# Query Tool


@test
def running_queries(app: App) -> None:
    """One query, a script, the query at the cursor, and the history of them."""
    app.open(prefs={"query.cursorWarning": False})
    p = app.page
    app.query_tool()
    sql = "SELECT service, count(*) AS n FROM logs GROUP BY service ORDER BY service"
    status = app.run(sql)
    want = app.stack.query(sql)
    grid = app.grid()
    equal(grid["heads"], ["service", "n"])
    equal(grid["rows"], [[r["service"], str(r["n"])] for r in want])
    assert f"Total rows: {len(want)}" in status, status
    assert f"{len(want)} rows affected." in app.messages(), app.messages()

    script = "SELECT 'one' AS a FROM logs LIMIT 1;\nSELECT 'two' AS b FROM logs LIMIT 2;"
    app.run(script)
    equal(app.grid()["heads"], ["b"], "the last statement of a script is on screen")
    assert "Statement 2 of 2:" in app.messages(), app.messages()
    p.js("(() => { const x = __t.one(a); x.focus(); x.setSelectionRange(3, 3); document.dispatchEvent(new Event('selectionchange')); })()", f"{TOOL} .editor textarea")
    app.run(key="Alt+F5")
    equal(app.grid()["heads"], ["a"], "Execute query runs the statement at the cursor")

    app.tab("Query History")
    p.wait("__t.all('.history-entry').length === 4", what="four entries in the history")
    p.key("ArrowDown")
    app.click(".history-entry code", sql, count=2)
    p.wait("__t.one(a)?.value === b", f"{TOOL} .editor textarea", sql, what="the query from the history in the editor")
    app.toast("Successfully run. Total query runtime")


@test
def failing_queries(app: App) -> None:
    """A syntax error, an unknown column and a timeout: message, mark and what follows."""
    app.allow(400, "/query")
    app.allow(408, "/query")
    app.allow(504, "/query")
    app.open()
    p = app.page
    app.query_tool()
    app.run("SELECT service FROM logs WHERE service = = 'web'", expect="Query failed")
    message = app.messages()
    assert "ERROR:" in message and "HTTP status: 400" in message and "Character:" in message, message
    marked = p.wait("__t.all('.mark-error').map(x => x.textContent).join('')", what="the mark below the error")
    assert "=" in marked, marked
    equal(p.js("__t.one('.dock-tab', 'Messages').getAttribute('aria-selected')"), "true")

    app.run("SELECT no_such_column FROM logs", expect="Query failed")
    assert "no_such_column" in app.messages(), app.messages()
    app.run("SELECT service FROM logs LIMIT 3")
    equal(len(app.grid()["rows"]), 3, "the tool works after a failure")
    assert not p.js("__t.all('.mark-error').length"), "the mark of the old error is still there"

    # The timeout is an option of the tool; its smallest value is 1 second.
    app.click(f"{TOOL} .icon-btn", "Execute options")
    app.pick("Query timeout", "10 seconds")
    p.js("import('/assets/js/shell/workspace.js').then(m => { m.workspace.active().view.options.timeout = 1; })")
    app.run(app.stack.slow, expect="Query failed", timeout=90)
    assert re.search(r"time", app.messages(), re.I), app.messages()


@test
def cancelling(app: App) -> None:
    """Cancel query stops it on the server, and the tool can be used again."""
    app.allow(400, "/query")
    app.allow(499, "/query")
    app.open()
    p = app.page
    app.query_tool()
    app.text(app.stack.slow)
    before = app.stack.outcomes()["cancelled"]
    p.key("F5")
    p.wait("__t.one(a, 'Cancel query')?.getAttribute('aria-disabled') !== 'true'", f"{TOOL} .icon-btn", what="the query to run")
    app.wait_running()
    equal(p.js("__t.one(a, 'Execute script').getAttribute('aria-disabled')", f"{TOOL} .icon-btn"), "true")
    app.click(f"{TOOL} .icon-btn", "Cancel query")
    p.wait("/Query cancelled/.test(__t.one(a).innerText)", f"{TOOL} .statusbar", timeout=90, what="the query to be cancelled")
    assert "Cancellation requested." in app.messages(), app.messages()
    equal(app.stack.outcomes()["cancelled"], before + 1, "cancelled queries counted by the server")
    app.run("SELECT service FROM logs LIMIT 2")

    # Closing the tab stops its query, too.
    app.text(app.stack.slow)
    p.key("F5")
    app.wait_running()
    p.key("Ctrl+Shift+W")
    app.dialog()
    app.dialog_button("Don't save")
    p.wait("!__t.one(a)", TOOL)
    p.wait("import('/assets/js/api.js').then(m => m.server('alpha').queries()).then(r => r.queries.length === 0)", timeout=90, what="the query of a closed tab to end on the server")


# ---------------------------------------------------------------------------
# Results


@test
def paging(app: App) -> None:
    """Pages of a result, a range set by hand, and all rows."""
    app.open(prefs={"query.pageSize": 50})
    p = app.page
    app.query_tool()
    app.run(NUMBERED.format(130))
    ids = [e["event_id"] for e in acme(app, 130)]

    def shows(first: int, last: int, page: str) -> None:
        want = f"Showing rows: {first} to {last} | {page}"
        p.wait("`${__t.one(`${a} .output-rows`).textContent} | ${__t.one(`${a} .output-pages input`).value} ${__t.one(`${a} .output-pages`).innerText.replace(/\\s+/g, ' ').trim()}` === b", TOOL, want, what=f"{want}, but it is {app.range_text()}")
        app.idle()
        rows = app.grid()
        equal(rows["numbers"][0], first)
        equal(rows["rows"][0][0], ids[first - 1])

    shows(1, 50, "1 Page No: of 1+")
    assert "Total rows: 50+" in app.status(), app.status()
    app.click(f"{TOOL} .icon-btn", "Next Page")
    shows(51, 100, "2 Page No: of 2+")
    app.click(f"{TOOL} .icon-btn", "Next Page")
    shows(101, 130, "3 Page No: of 3")
    assert "Total rows: 130" in app.status() and "130+" not in app.status(), app.status()
    equal(p.js("__t.one(a, 'Next Page').getAttribute('aria-disabled')", f"{TOOL} .icon-btn"), "true")
    app.click(f"{TOOL} .icon-btn", "First Page")
    shows(1, 50, "1 Page No: of 3")
    app.click(f"{TOOL} .icon-btn", "Last Page")
    shows(101, 130, "3 Page No: of 3")
    app.click(f"{TOOL} .icon-btn", "Previous Page")
    shows(51, 100, "2 Page No: of 3")
    p.js("__t.one(a).focus()", f"{TOOL} .output-pages input")
    p.insert("3")
    p.key("Enter")
    shows(101, 130, "3 Page No: of 3")
    app.click(f"{TOOL} .icon-btn", "Show entire range")
    shows(1, 130, "1 Page No: of 1")

    app.click(f"{TOOL} .icon-btn", "Edit range")
    p.wait("__t.focused()?.getAttribute('aria-label') === 'From row'")
    p.insert("11")
    p.key("Tab")
    p.js("__t.focused().select()")
    p.insert("30")
    p.key("Enter")
    shows(11, 30, "2 Page No: of 7")
    # The last rows are drawn when the grid is scrolled to them.
    app.click(f"{TOOL} .icon-btn", "Last Page")
    shows(111, 130, "7 Page No: of 7")


@test
def sorting_and_copying(app: App) -> None:
    """Sorting a page, selections, and the text that they put on the clipboard."""
    app.open()
    p = app.page
    app.query_tool()
    app.run("SELECT event_id, service, attributes['n'] AS n FROM logs WHERE attributes['n'] < 40 ORDER BY attributes['n']")
    rows = acme(app, 40)

    def ids() -> list[str]:
        return [r[0] for r in app.grid()["rows"]][:20]

    app.click(f"{TOOL} th[data-col='1'] .col-name", button="right")
    app.pick("Sort Descending")
    p.wait("__t.one(a).getAttribute('aria-sort') === 'descending'", f"{TOOL} th[data-col='1']")
    want = sorted(rows, key=lambda e: e["service"], reverse=True)  # stable, as in the page
    equal(ids(), [e["event_id"] for e in want][:20])
    app.click(f"{TOOL} th[data-col='1'] .col-name", button="right")
    app.pick("Original Order")
    p.wait("!__t.one(a).hasAttribute('aria-sort')", f"{TOOL} th[data-col='1']")
    equal(ids(), [e["event_id"] for e in rows][:20])

    def copied(keys: str = "Mod+C") -> str:
        n = p.js("__t.copied.length")
        p.key(keys)
        p.wait("__t.copied.length > a", n, what="something to be copied")
        return p.js("__t.copied[__t.copied.length - 1]")

    app.cell(0, 0)
    equal(copied(), "a-00000", "one cell")
    app.cell(2, 1, mods="Shift")
    equal(copied(), "\n".join(f'"{e["event_id"]}"\t"{e["service"]}"' for e in rows[:3]), "a range")
    p.key("Shift+ArrowRight")
    equal(copied().splitlines()[2], f'"{rows[2]["event_id"]}"\t"{rows[2]["service"]}"\t2', "a range made with the keyboard")
    app.click(f"{TOOL} .icon-btn", "Copy options")
    app.pick("Copy with headers")
    app.click(f"{TOOL} .grid tbody tr:nth-child(2) .row-number")
    p.wait("/Rows selected: 1/.test(__t.one(a).innerText)", f"{TOOL} .statusbar")
    equal(copied(), f'"event_id"\t"service"\t"n"\n"{rows[1]["event_id"]}"\t"{rows[1]["service"]}"\t1', "a row with headers")
    app.cell(1, 1, button="right")
    app.pick("Copy as Markdown")
    p.wait("__t.copied[__t.copied.length - 1].startsWith('| event\\\\_id |')")

    app.cell(1, 1, count=2)
    p.wait("__t.one('.value-viewer textarea')?.value === a", rows[1]["service"], what="the value in full")
    p.key("Escape")
    p.wait("!__t.one('.value-viewer')")
    assert "grid-wrap" in (app.focused() or ""), app.focused()


@test
def exact_numbers(app: App) -> None:
    """Numbers beyond a double keep their digits on screen, copied, sorted and saved."""
    app.open()
    p = app.page
    app.query_tool()
    raw = app.stack.query_text(EXACT_SQL)
    for k, v in EXACT.items():
        assert re.search(rf'"{k}": ?{re.escape(v)}[,}}]', raw), f"the server itself sends {raw}"
    app.run(EXACT_SQL)
    equal(app.grid()["rows"], [list(EXACT.values())])
    app.cell(0, 0)
    app.cell(0, 4, mods="Shift")
    p.key("Mod+C")
    p.wait("__t.copied.length")
    equal(p.js("__t.copied[0]"), "\t".join(EXACT.values()))
    app.cell(0, 1, count=2)
    p.wait("__t.one('.value-viewer textarea')?.value === a", EXACT["neg"])
    p.key("Escape")
    name, data = app.download(lambda: p.key("F8"))
    assert name.endswith(".csv"), name
    equal(data.decode().splitlines()[1], ",".join(EXACT.values()))

    def save_json() -> None:
        app.click(f"{TOOL} .icon-btn", "Save results options")
        app.pick("Save as JSON")

    name, data = app.download(save_json)
    for k, v in EXACT.items():
        assert re.search(rf'"{k}": {re.escape(v)}[,\s}}]', data.decode()), f"{k} is not {v} in {data!r}"
    # Rows whose numbers differ only beyond what a double can tell apart.
    app.run("SELECT attributes['big'] AS big FROM logs WHERE event_id IN ('exact', 'exact-2', 'exact-3') ORDER BY event_id")
    equal(app.grid()["rows"], [[EXACT["big"]], *([n] for n in NEAR)])
    for order, want in [("Ascending", sorted([EXACT["big"], *NEAR])), ("Descending", sorted([EXACT["big"], *NEAR], reverse=True))]:
        app.click(f"{TOOL} th[data-col='0'] .col-name", button="right")
        app.pick(f"Sort {order}")
        p.wait("__t.one(a).getAttribute('aria-sort') === b", f"{TOOL} th[data-col='0']", order.lower())
        equal([r[0] for r in app.grid()["rows"]], want, f"sorted, {order}")


@test
def saving_results(app: App) -> None:
    """Save as CSV and as JSON fetches the missing pages; Export Data... writes a table."""
    app.open(prefs={"query.pageSize": 100})
    p = app.page
    app.query_tool()
    app.run("SELECT event_id, service, attributes['n'] AS n, attributes['none'] AS none FROM logs WHERE attributes['n'] < 250 ORDER BY attributes['n']")
    rows = acme(app, 250)
    want = [[e["event_id"], e["service"], str(e["attributes"]["n"]), ""] for e in rows]
    name, data = app.download(lambda: p.key("F8"))
    table = list(csv.reader(io.StringIO(data.decode(), newline="")))
    assert re.fullmatch(r"strata-alpha-\d{8}-\d{6}\.csv", name), name
    equal(table[0], ["event_id", "service", "n", "none"])
    equal(table[1:], want)
    app.toast("Saved 250 rows.")

    def save_json() -> None:
        app.click(f"{TOOL} .icon-btn", "Save results options")
        app.pick("Save as JSON")

    name, data = app.download(save_json)
    saved = json.loads(data)
    assert name.endswith(".json"), name
    equal(saved["rows"], [{"event_id": e["event_id"], "service": e["service"], "n": e["attributes"]["n"]} for e in rows])

    app.connect("alpha")
    app.expand("Databases")
    app.row("logs")
    app.menu("Tools", "Export Data...")
    app.dialog()
    app.field("Filter", "service = 'web' AND attributes['n'] < 100")
    name, data = app.download(lambda: app.dialog_button("OK"))
    table = list(csv.DictReader(io.StringIO(data.decode(), newline="")))
    equal(sorted(r["event_id"] for r in table), sorted(e["event_id"] for e in acme(app, 100) if e["service"] == "web"))
    app.no_dialog()


@test
def explaining(app: App) -> None:
    """The plan as a diagram, a table, statistics and text; no invented numbers."""
    app.open()
    p = app.page
    app.query_tool()
    sql = "SELECT service, count(*) AS n FROM logs WHERE severity = 'ERROR' GROUP BY service ORDER BY n DESC"
    app.run(sql, key="F7")
    p.wait("__t.all('.dock-tab', 'Explain').length")
    p.wait("__t.all('.explain svg').length > 0", what="the diagram")

    def text() -> str:
        return p.js("__t.one('.explain').innerText")

    app.run(key="Shift+F7")
    for title in ("Analysis", "Statistics", "Text", "Graphical"):
        app.click(f"{TOOL} .explain [role=tab]", title)
        shown = text()
        assert len(shown) > 40 and not re.search(r"undefined|NaN|\[object", shown), f"{title}: {shown}"
        if title == "Text":
            assert "Scan" in shown or "scan" in shown, shown
        if title == "Statistics":
            assert "Execute" in shown and " ms" in shown, shown
    # A plan is not a result: the rows of the last query stay, and nothing can be saved.
    app.run(sql)
    equal(len(app.grid()["rows"]), 7)
    app.allow(400, "/query")
    app.run("SELEC nonsense", key="F7", expect="Query failed")
    assert "ERROR:" in app.messages(), app.messages()


# ---------------------------------------------------------------------------
# Dashboard


@test
def dashboard(app: App) -> None:
    """The graphs draw samples; their Errors are what the server counts as such."""
    app.open(prefs={f"dashboard.rate.{k}": 1 for k in ("sessions", "queries", "events", "rows", "io", "latency", "cpu", "memory", "threads", "threadCpu")})
    p = app.page
    app.connect("alpha")
    app.tab("Dashboard")
    p.wait("__t.all('.chart-card').length === 7", what="seven graphs")
    # The graphs of latencies have lines only while something is written and read.
    app.stack.ingest("scratch", [{"event_id": "s", "event_time": app.stack.acme[0]["event_time"], "service": "web", "severity": "INFO", "body": "x"}])
    app.stack.query("SELECT count(*) AS n FROM logs")
    p.wait("__t.all('.chart-card').every(c => c.querySelector('path.series'))", what="lines in all graphs")
    chart = "__t.all('.chart-card').find(c => c.getAttribute('aria-label') === 'Queries per second')"
    equal(p.js(f"[...{chart}.querySelectorAll('.dash-card-head .legend-item')].map(x => x.textContent)"), ["Queries", "Errors", "Refused", "Cancelled"])
    about = p.js(f"{chart}.querySelector('.chart-plot').getAttribute('aria-description')")
    errors = "Invalid queries, timeouts, and queries that a failure or an overload of the server stopped."
    assert f"Errors: {errors}" in about, about
    app.hover(".chart-card[aria-label='Queries per second'] .legend-item:nth-child(2)")
    p.wait("__t.one('.tooltip')?.textContent === a", errors, what="the tooltip of the legend")

    # An invalid query, sent past the page, raises the line of the errors.
    before = app.stack.outcomes()
    for _ in range(5):
        try:
            app.stack.query("SELECT nope FROM logs")
        except Exception:  # the refusal is the point
            pass
    equal(app.stack.outcomes()["invalid"], before["invalid"] + 5)
    p.wait(f"/Errors (?!0,|–)[\\d.]+, Refused/.test({chart}.querySelector('.chart-plot').getAttribute('aria-label'))", what="the errors on the graph")

    # The arrow keys show the values of a sample and tell them to a screen reader.
    p.js(f"{chart}.querySelector('.chart-plot').focus()")
    p.key("ArrowLeft", times=2)
    p.wait(f"/seconds? ago, Queries: .*Errors: /.test({chart}.querySelector('[aria-live]').textContent)", what="the values of one sample")

    for title, wanted in [("State", "Sessions"), ("Configuration", "Name"), ("Logs", ""), ("System", "")]:
        app.tab(title)
        p.wait("(() => { const x = __t.one('.dashboard'); const s = x.innerText; return s.includes(a) && s.trim().length > 60 && !/undefined|NaN|\\[object/.test(s); })()", wanted, what=f"the content of {title}")
    # Nothing is read while the dashboard is not on screen.
    app.tab("SQL")
    p.wait("!__t.one('.dashboard')")
    p.js("fetch('/api/session').then(() => true)")
    n = len(p.requests)
    p.js("new Promise(r => setTimeout(r, 2200))")  # longer than two refresh periods: the wait is the test
    equal([r for r in p.requests[n:] if "metrics" in r[1] or "admin" in r[1]], [], "reads of a hidden dashboard")


# ---------------------------------------------------------------------------
# Work of the server


@test
def background_work(app: App) -> None:
    """A backup and a compaction run as processes; the backup is on the disk of the server."""
    app.open()
    p = app.page
    app.connect("alpha")
    app.menu("Tools", "Backup Server...")
    app.dialog("Backup (Server: alpha)")
    app.field("Filename", "from-the-ui")
    p.key("Enter")
    app.no_dialog()
    app.toast("Backing up the server: successfully completed.", timeout=90)
    assert any((app.stack.dir / "backups" / "from-the-ui").iterdir()), "the backup is empty"

    app.menu("Tools", "Maintenance...")
    app.dialog("Maintenance")
    app.dialog_button("OK")
    app.no_dialog()
    app.toast("Maintenance (COMPACT): successfully completed.", timeout=90)
    app.tab("Processes")
    p.wait("__t.all('.dock-panel tbody tr').filter(r => /alpha.*Finished/.test(r.innerText.replace(/\\s+/g, ' '))).length === 2", what="two finished processes")
    app.click(".dock-panel tbody .icon-btn", "View details")
    app.dialog("Process Watcher - Maintenance (COMPACT)")
    assert "Successfully completed." in app.dialog_text(), app.dialog_text()
    equal([*p.js("__t.contrast()"), *p.js("__t.layout()"), *unnamed(app)], [], "the watcher")
    p.key("Escape")
    app.no_dialog()
    app.focus_kept("closing the watcher")


# ---------------------------------------------------------------------------
# Preferences


@test
def preferences(app: App) -> None:
    """Settings are saved, used, kept after a reload, refused when wrong, and reset."""
    app.open()
    p = app.page

    def show(category: str) -> None:
        app.click(".prefs-tree [role=treeitem]", category)
        p.wait("__t.one('.prefs-tree [aria-selected=true]')?.textContent === a", category)

    app.menu("File", "Preferences")
    app.click(".prefs-tree [role=treeitem]", "Results grid")
    app.click(".prefs-page [role=combobox]", "Data result rows per page")
    app.click("[role=option]", "50 rows")
    app.click(".prefs-tree [data-id='Query Tool/Options']")
    app.field("Query timeout (seconds)", "0")
    p.wait("__t.one('.prefs-error')?.innerText.includes('greater than or equal to 1')")
    equal(p.js("__t.one('.prefs-bar .icon-btn', 'Save').getAttribute('aria-disabled')"), "true", "a wrong value cannot be saved")
    app.field("Query timeout (seconds)", "42")
    app.click(".prefs-bar .icon-btn", "Save")
    app.toast("Preferences saved.")
    p.reload()
    app.ready()
    equal(p.js("JSON.parse(localStorage.getItem('strata-studio:prefs'))"), {"query.pageSize": 50, "query.timeout": 42})
    app.query_tool()
    app.run("SELECT event_id FROM logs")
    assert "Total rows: 50+" in app.status(), app.status()

    app.menu("File", "Preferences")
    p.wait("__t.one('.prefs')")
    app.click(".prefs-bar .search-box input")
    p.insert("theme")
    p.wait("__t.all('.prefs-tree .prefs-category').length === 1", what="the search to leave one category")
    app.click(".prefs-page [role=combobox]", "Theme")
    app.click("[role=option]", "Dark")
    # Unsaved changes are not lost without a question.
    p.key("Ctrl+Shift+W")
    app.dialog("Warning")
    app.dialog_button("No")
    app.no_dialog()
    app.click(".prefs-bar .icon-btn", "Save")
    p.wait("document.documentElement.dataset.theme === 'dark'")
    app.click(".prefs-bar .icon-btn", "Reset all preferences")
    app.dialog("Reset all preferences")
    app.dialog_button("Reset")
    p.wait("!document.documentElement.dataset.theme && localStorage.getItem('strata-studio:prefs') === '{}'")


@test
def shortcut_editor(app: App) -> None:
    """A changed shortcut works at once and after a reload; a taken one is refused."""
    app.open()
    p = app.page
    app.menu("Help", "Keyboard Shortcuts")
    app.dialog("Keyboard Shortcuts")
    app.dialog_button("Change")
    p.wait("__t.one('.prefs')")
    app.click(".prefs-tree [data-id='Query Tool/Keyboard shortcuts']")
    row = ".pref-shortcut[aria-label='Execute script']"

    def press(keys: str) -> None:
        app.click(f"{row} input")
        p.key(keys)

    press("F7")
    p.wait("__t.one('.prefs-error')?.innerText.includes(\"have the same shortcut: F7.\")", what="the clash with Explain")
    press("J")
    p.wait("__t.one('.prefs-error')?.innerText.includes(\"'Execute script' needs Ctrl\")", what="the refusal of a letter alone")
    app.click(f"{row} [role=checkbox]", "Ctrl")
    p.wait("!__t.one('.prefs-error .form-error')")
    app.click(".prefs-bar .icon-btn", "Save")
    app.toast("Preferences saved.")

    app.query_tool()
    app.run("SELECT service FROM logs LIMIT 4", key="Ctrl+J")
    n = len(p.requests)
    p.key("F5")  # the old one does nothing any more
    app.run("SELECT service FROM logs LIMIT 2", key="Ctrl+J")
    equal(sum(1 for method, path in p.requests[n:] if method == "POST" and path.endswith("/query")), 1, "queries that ran")
    tip = p.js("__t.one(a, 'Execute script').dataset.tipKeys", f"{TOOL} .icon-btn")
    equal(tip, "Ctrl+J", "the tooltip names the new keys")
    p.js("localStorage.setItem('strata-studio:tree-open', '[\"servers\"]')")
    p.reload()
    app.ready()
    p.wait("__t.one(a)", TOOL, what="the Query Tool after the reload")
    app.run("SELECT service FROM logs LIMIT 3", key="Ctrl+J")


@test
def themes(app: App) -> None:
    """The theme follows the system until one is chosen."""
    app.open(scheme="light")
    p = app.page

    def background() -> str:
        return p.js("getComputedStyle(document.body).backgroundColor")

    def choose(name: str, saved: str) -> None:
        app.click(".prefs-page [role=combobox]", "Theme")
        app.click("[role=option]", name)
        app.click(".prefs-bar .icon-btn", "Save")
        p.wait("(document.documentElement.dataset.theme || 'system') === a", saved)

    light = background()
    p.media("dark")
    p.wait("getComputedStyle(document.body).backgroundColor !== a", light, what="the dark theme of the system")
    dark = background()
    app.menu("File", "Preferences")
    app.click(".prefs-tree [data-id='Miscellaneous/User Interface']")
    choose("Light", "light")
    equal(background(), light, "Light on a dark system")
    choose("High Contrast", "high-contrast")
    assert background() not in (light, dark), background()
    p.media("light")
    choose("Dark", "dark")
    equal(background(), dark, "Dark on a light system")
    p.reload()
    app.ready()
    equal(background(), dark, "after a reload")
    app.menu("File", "Preferences")
    app.click(".prefs-tree [data-id='Miscellaneous/User Interface']")
    choose("System", "system")
    equal(background(), light, "System again")


# ---------------------------------------------------------------------------
# Several connections


@test
def two_connections(app: App) -> None:
    """Two Query Tools on two servers keep their rows, their pages and their history apart."""
    app.open(prefs={"query.pageSize": 50})
    p = app.page
    app.query_tool("alpha")
    app.run(NUMBERED.format(120))
    app.query_tool("beta")
    p.wait("__t.all('.dock-tab').some(x => x.textContent.trim() === 'default/globex@beta')", what="the name of the second tab")
    app.run("SELECT event_id, tenant_id FROM logs ORDER BY event_id")
    equal({r[1] for r in app.grid()["rows"]}, {"globex"})
    equal(app.grid()["rows"][0][0], "g-00000")
    assert "Total rows: 30" in app.status(), app.status()

    app.tab("default/acme@alpha")
    p.wait("__t.one(a).innerText.includes('Total rows: 50+')", f"{TOOL} .statusbar", what="the first tab's own rows")
    # The rest of a result comes from the server where it ran, also after the tool moved on.
    app.click(f"{TOOL} .connection-select")
    app.pick("default/globex@beta")
    p.wait("__t.one(a).textContent.includes('default/globex@beta')", f"{TOOL} .connection-name")
    app.click(f"{TOOL} .icon-btn", "Next Page")
    p.wait("__t.one(a).textContent === 'Showing rows: 51 to 100'", f"{TOOL} .output-rows")
    equal(app.grid()["rows"][0][0], "a-00050")
    app.run("SELECT count(*) AS n FROM logs")
    equal(app.grid()["rows"], [["30"]], "the tool now asks the other server")

    # A menu acts for the part that had the focus: the tree, or the tool.
    beta = "__t.all('.dock-tab').filter(x => x.textContent.includes('default/globex@beta')).length === a"
    app.query_tool("alpha")
    app.row("beta")
    app.menu("Tools", "Query Tool")
    p.wait(beta, 3, what="a tool for the server selected in the tree")
    p.wait("__t.focused()?.matches('.editor textarea')")
    p.key("Ctrl+Shift+W")
    p.wait(beta, 2)
    p.wait("__t.one(a)?.textContent.includes('default/acme@alpha')", f"{TOOL} .connection-name", what="the tool for alpha")
    app.row("beta")
    p.js("__t.one(a).focus()", f"{TOOL} .editor textarea")
    app.menu("Tools", "Search Objects...")
    app.dialog("Search Objects - default/acme@alpha")
    p.key("Escape")
    app.no_dialog()
    p.key("Ctrl+Shift+W")

    n = len(p.requests)
    p.reload()
    app.ready()
    p.wait(beta, 2, what="both tabs after the reload")
    assert not [r for r in p.requests[n:] if r[0] == "POST" and r[1].endswith("/query")], "a reload ran a query"

    # A second window has its own tabs, and its own selection.
    first = p
    app.open()
    equal([t for t in app.tabs() if "@" in t], [], "query tabs in a new window")
    app.query_tool("beta")
    app.run("SELECT count(*) AS n FROM logs")
    equal(app.grid()["rows"], [["30"]])
    app.page = first


@test
def menu_bar_without_its_tool(app: App) -> None:
    """The menu bar acts for the part that had the focus, until that part is closed."""
    app.open()
    p = app.page
    app.connect("alpha")
    app.query_tool("alpha")
    app.click(".menubar-item", "Tools")
    app.wait_menu()
    p.key("Escape")
    p.key("Ctrl+Shift+W")
    p.wait("!__t.one(a)", TOOL, what="the tool to close")
    assert "menubar-item" in app.focused(), app.focused()
    p.js("performance.clearResourceTimings()")
    p.key("F5")  # with the tool gone: Refresh, of the server selected in the tree
    p.wait("performance.getEntriesByType('resource').some(x => x.name.endsWith('/api/servers/alpha/schema'))", what="the server to be read again")
    equal(p.js("__t.toasts"), [])


@test
def token_without_permissions(app: App) -> None:
    """What the token may not do is disabled and says why; nothing fails in the console."""
    app.allow(403, "/api/servers/readonly/")
    app.open()
    p = app.page
    app.connect("readonly")
    app.row("readonly")
    app.click(".menubar-item", "Tools")
    items = {x["label"]: x for x in app.wait_menu()}
    for label, permission in [("Maintenance...", "cluster.admin"), ("Retention...", "retention.manage"), ("Backup Server...", "backup.create")]:
        assert items[label]["off"] and permission in items[label]["tip"], items[label]
    p.key("Escape")
    app.tab("Dashboard")
    p.wait("__t.one('.dash-problem')?.innerText.includes('cluster.read')", what="the reason why the graphs are empty")
    app.query_tool("readonly")
    app.run("SELECT count(*) AS n FROM logs")
    equal(app.grid()["rows"], [[str(ALL_ROWS)]])


# ---------------------------------------------------------------------------
# Keyboard, focus, names, colours, layout


@test
def dialogs_by_keyboard(app: App) -> None:
    """Menus and dialogs without a mouse; the focus stays inside and comes back."""
    app.open()
    p = app.page
    app.connect("alpha")
    app.expand("Databases")
    app.row("logs")

    def menubar(menu: int, label: str) -> None:
        p.js("document.querySelector('.menubar-item').focus()")
        p.key("ArrowRight", times=menu)
        p.key("ArrowDown")
        p.wait("__t.focused()?.matches('.menu-item')")
        for _ in range(30):
            if p.js("__t.focused().querySelector('.menu-label').textContent") == label:
                p.key("Enter")
                return
            p.key("ArrowDown")
        raise AssertionError(f"{label} was not reached with the arrow keys")

    TOOLS, HELP = 2, 3
    for menu, label, modal in [
        (HELP, "About StrataStudio", True), (HELP, "Keyboard Shortcuts", True), (HELP, "Quick Search", True), (HELP, "Help Topics", False),
        (TOOLS, "Backup Server...", False), (TOOLS, "Maintenance...", False), (TOOLS, "Retention...", False), (TOOLS, "Export Data...", False),
        (TOOLS, "Search Objects...", False),
    ]:
        menubar(menu, label)
        app.dialog()
        app.focus_kept(f"opening {label}")
        if not p.js("Boolean(__t.focused().closest('dialog'))"):
            raise AssertionError(f"{label}: the focus is outside of the dialog, on {app.focused()}")
        seen = set()
        for _ in range(60 if modal else 0):  # a modal dialog keeps the focus
            p.key("Tab")
            stop = p.js("__t.focused() ? (__t.focused().closest('dialog') ? __t.what(__t.focused()) : 'outside') : 'body'")
            assert stop != "outside", f"{label}: Tab left the modal dialog"
            if stop in seen and stop != "body":
                break
            seen.add(stop)
        p.key("Escape")
        app.no_dialog()
        back = app.focus_kept(f"closing {label}")
        assert "menubar-item" in back, f"{label}: the focus went to {back}"

    # Register a server and close the dialog, asking about the changes.
    p.key("Alt+Shift+B")
    p.wait("__t.focused()?.matches('.tree-row')")
    app.row("alpha")
    p.key("Alt+Shift+N")
    app.dialog("Register - Server")
    p.write("typed")
    p.key("Escape")
    app.dialog("Warning")
    p.wait("__t.nameOf(__t.focused()) === 'Yes'")
    p.key("Escape")
    app.dialog("Register - Server")
    app.focus_kept("answering No")
    p.key("Escape")
    app.dialog("Warning")
    p.key("Enter")
    app.no_dialog()
    assert "tree-row" in app.focus_kept("discarding the changes"), app.focused()

    # The retention policy: set it, with the word that has to be typed, and remove it.
    menubar(TOOLS, "Retention...")
    app.dialog("Retention (Server: alpha)")
    p.wait("__t.focused()?.type === 'number'", what="the cursor in the first field that can be changed")
    p.js("__t.focused().select()")
    p.write("400")
    app.tab_to("Save")
    p.key("Enter")
    app.dialog("Set the retention policy")
    p.write("400")
    p.key("Enter")
    app.no_dialog()
    p.wait("import('/assets/js/api.js').then(m => m.server('alpha').retention()).then(r => r.policy?.max_age_ms === 400 * 86400000)", what="the policy on the server")
    app.focus_kept("setting the policy")


#: Every screen of the studio, for the checks below: name and how to get there.
def screens(app: App):
    p = app.page
    page = "(() => { const x = __t.one('.workspaces > .dock:not([hidden]) .dock-stack[data-stack=main] .dock-panel:not([hidden])'); return x && !x.querySelector('.spinner, .overlay'); })()"

    def settled(more: str = "true", *args) -> None:
        p.wait(f"{page} && ({more})", *args, what="the screen")

    settled()
    yield "Welcome"
    app.connect("alpha")
    app.expand("Databases")
    app.expand("logs", "Columns", "Attribute Keys")
    app.row("alpha")
    app.tab("Dashboard")
    settled("__t.all('.chart-card').length === 7 && __t.all('.chart-card')[0].querySelector('path.series')")
    app.hover(".chart-card[aria-label='Server sessions'] .chart-plot")
    yield "Dashboard, Activity"
    for title in ("State", "Configuration", "Logs", "System"):
        app.tab(title)
        settled("__t.one('.dashboard').innerText.trim().length > 60")
        yield f"Dashboard, {title}"
    app.tab("Activity")
    app.row("logs")
    for title in ("Properties", "SQL", "Statistics", "Dependencies", "Processes"):
        app.tab(title)
        settled()
        yield title
    app.row("logs", button="right")
    app.wait_menu()
    yield "menu of a table"
    p.key("Escape")
    app.click(".menubar-item", "Tools")
    app.wait_menu()
    yield "Tools menu"
    p.key("Escape")

    app.query_tool("alpha")
    app.run("SELECT event_time, service, severity, attributes, attributes['region'] AS region, attributes['none'] AS none, null AS nothing FROM logs LIMIT 60\n-- a comment, 'text' and 12 numbers")
    app.cell(2, 1)
    yield "Query Tool"
    app.cell(2, 3, count=2)
    p.wait("__t.one('.value-viewer')")
    yield "value viewer"
    p.key("Escape")
    app.tab("Messages")
    yield "Messages"
    app.click(f"{TOOL} .icon-btn", "Execute options")
    app.wait_menu()
    yield "Execute options"
    p.key("Escape")
    app.tab("Data Output")
    app.click(f"{TOOL} .icon-btn", "Graph Visualiser")
    settled("__t.one('.dock-tab', 'Graph Visualiser')")
    yield "Graph Visualiser"
    app.run("SELECT service, count(*) AS n FROM logs GROUP BY service ORDER BY n DESC LIMIT 5", key="Shift+F7")
    for title in ("Graphical", "Analysis", "Statistics", "Text"):
        app.click(f"{TOOL} .explain [role=tab]", title)
        yield f"Explain, {title}"
        if title == "Graphical":
            p.js("__t.one('.explain-node').focus()")
            p.key("Enter")
            p.wait("__t.one('.explain-details')", what="the properties of a step")
            yield "Explain, properties of a step"
            p.key("Escape")
            p.wait("!__t.one('.explain-details') && __t.focused()?.matches('.explain-node')", what="the focus on the step again")
    app.tab("Query History")
    p.wait("__t.all('.history-entry').length > 1")
    yield "Query History"
    app.tab("Query")
    p.key("Mod+F")
    p.wait("__t.focused()?.matches('input')", what="the find panel")
    yield "Find"
    p.key("Escape")

    app.menu("Tools", "Query Log")
    settled("__t.one('.dock-panel:not([hidden]) table tbody tr')")
    yield "Query Log"
    app.menu("Tools", "Manage Servers")
    settled("__t.one('.dialog-servers tbody tr')")
    yield "Servers"
    app.menu("File", "Preferences")
    settled("__t.one('.prefs')")
    for category in p.js("__t.all('.prefs-category').map(x => x.dataset.id)"):
        app.click(f".prefs-tree [data-id='{category}']")
        yield f"Preferences, {category}"

    app.row("alpha")
    app.menu("Object", "Properties...")
    app.dialog("alpha")
    for title in ("General", "Connection", "Parameters"):
        app.click(f"{DIALOG} [role=tab]", title)
        yield f"server properties, {title}"
    p.key("Escape")
    app.no_dialog()
    for menu, label in [("Tools", "Backup Server..."), ("Tools", "Maintenance..."), ("Tools", "Retention..."), ("Tools", "Search Objects..."),
                        ("Help", "Quick Search"), ("Help", "Help Topics"), ("Help", "Keyboard Shortcuts"), ("Help", "About StrataStudio"), ("File", "Reset Layout")]:
        app.menu(menu, label)
        app.dialog()
        yield f"dialog {label}"
        p.key("Escape")
        app.no_dialog()
    app.row("logs")
    app.menu("Tools", "Export Data...")
    app.dialog()
    yield "dialog Export Data..."
    p.key("Escape")
    app.no_dialog()


def survey(app: App, check) -> None:
    """Runs check() on every screen and reports all findings at once."""
    found: dict[str, list[str]] = {}
    for name in screens(app):
        for line in check():
            found.setdefault(line, []).append(name)
    assert not found, "\n  ".join(["", *(f"{line}\n      on: {', '.join(where[:4])}{' …' if len(where) > 4 else ''}" for line, where in found.items())])


CONTROL_ROLES = {"button", "textbox", "searchbox", "combobox", "checkbox", "switch", "radio", "tab", "tablist", "menuitem", "menuitemcheckbox", "menubar", "link", "listbox", "option", "spinbutton", "treeitem", "tree", "grid", "slider", "dialog", "splitter", "toolbar", "table", "img", "image"}


def unnamed(app: App) -> list[str]:
    """Controls without a name, as the browser tells it to assistive technology."""
    wrong = []
    for n in app.page.call("Accessibility.getFullAXTree")["nodes"]:
        role = n.get("role", {}).get("value")
        focusable = any(x["name"] == "focusable" and x["value"].get("value") for x in n.get("properties", []))
        if n.get("ignored") or not (role in CONTROL_ROLES or focusable) or role in ("RootWebArea", "main"):
            continue
        if n.get("name", {}).get("value", "").strip() or "backendDOMNodeId" not in n:
            continue
        what = app.describe(n["backendDOMNodeId"])
        if what:
            wrong.append(f"{role} without a name: {what}")
    return wrong


@test
def every_control_has_a_name(app: App) -> None:
    """On every screen; the names are those that a screen reader gets."""
    app.open()
    survey(app, lambda: unnamed(app))


def contrast(app: App, theme: str) -> None:
    app.open(prefs={"ui.theme": theme})
    survey(app, lambda: app.page.js("__t.contrast()"))


@test
def contrast_light(app: App) -> None:
    """Text on every screen has 4.5:1, or 3:1 when it is large (WCAG 1.4.3)."""
    contrast(app, "light")


@test
def contrast_dark(app: App) -> None:
    contrast(app, "dark")


@test
def contrast_high(app: App) -> None:
    contrast(app, "high-contrast")


def layout(app: App, size: tuple[int, int], scale: float = 1) -> None:
    app.open(size=size)
    app.page.resize(*size, scale)
    survey(app, lambda: app.page.js("__t.layout()"))


@test
def layout_at_1024(app: App) -> None:
    """Every control can be reached in a window of 1024 by 768 pixels."""
    layout(app, (1024, 768))


@test
def layout_at_200_percent(app: App) -> None:
    """The same in a window of 1440 by 900 at a zoom of 200 %."""
    layout(app, (720, 450), 2)


def focus_walk(app: App, theme: str) -> None:
    app.open(prefs={"ui.theme": theme})
    p = app.page

    def check() -> list[str]:
        if p.js("Boolean(document.querySelector('.menu-host, .value-viewer'))"):
            return []  # they have the arrow keys, or keep Tab for themselves
        # From the menu bar through the page, or from its first field through a dialog.
        dialog = p.js("window.__from = document.activeElement, Boolean(document.querySelector('dialog[open]'))")
        if not dialog:
            p.js("document.querySelector('.menubar-item').focus()")
        wrong, seen = [], []
        for _ in range(200):
            p.key("Tab")
            stop = p.js("__t.stop()")
            if stop is None:
                if seen:
                    break  # past the last element of the page
                continue
            if dialog and not p.js("Boolean(__t.focused().closest('dialog'))"):
                break
            if stop["id"] in seen:
                # The way round leads to the first element; a dialog may have only that one.
                if stop["id"] != seen[0] or not dialog and len(seen) == 1:
                    wrong.append(f"{stop['what']}: Tab comes back to it, and does not reach what follows")
                break
            seen.append(stop["id"])
            wrong += [f"{stop['what']}: {w}" for w in stop["wrong"]]
            if p.js("__t.focused().matches('.editor textarea')"):
                p.key("Escape")  # then Tab leaves the editor
        else:
            wrong.append("Tab goes on for more than 200 elements")
        if not seen:
            wrong.append("Tab reaches nothing")
        p.js("window.__from.focus()")
        return wrong

    survey(app, check)


@test
def focus_is_visible_light(app: App) -> None:
    """Every stop of the Tab key shows that it has the focus."""
    focus_walk(app, "light")


@test
def focus_is_visible_dark(app: App) -> None:
    focus_walk(app, "dark")


@test
def focus_is_visible_high_contrast(app: App) -> None:
    focus_walk(app, "high-contrast")
