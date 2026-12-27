# StrataStudio

`strata-studio` is a web administration and query tool for StrataDB, in the
spirit of pgAdmin. One binary serves:
- a single-page UI (embedded; no external resources);
- a JSON API that proxies to one or more StrataDB servers.

The browser never talks to StrataDB directly and never receives an API
token: the studio sends each token only to the server it was saved for. The
design is described in
[ADR-0041](../adr/0041-strata-studio.md); what is done and what is missing
is in [STATUS.md](STATUS.md).

## Install and run
```sh
cargo build --release -p stratadb-studio      # → target/release/strata-studio

# A server and a token to use (example; see docs/api/http.md).
strata-server token create --data-dir ./data --tenant demo \
  --permissions ingest,query,cluster.read,cluster.admin,retention.manage,backup.create
strata-server serve --data-dir ./data --backup-dir ./backups &

# Register it with the studio. The token is read from the environment or
# stdin, never from a flag.
STRATA_STUDIO_TOKEN=sdb_... strata-studio connection add --name local --url http://127.0.0.1:7070
strata-studio connection test --name local     # exit 0 when reachable and the token works

strata-studio serve                             # http://127.0.0.1:7171/
```

You can also add servers in the UI: **Object › Register › Server...**, or Add
New Server on the Welcome page.

To run it as a service, with systemd or in a container, see
[Deployment](../operations/deployment.md#stratastudio).

There is no command to edit a server. Change it in the UI, or remove it and
add it again, which reads the token again. Use the commands while the studio
is stopped: it reads the registry only when it starts.

### Commands
| Command | |
|---|---|
| `strata-studio serve [--listen ADDR] [--data-dir DIR] [--config FILE]` | serve the UI and API (default `127.0.0.1:7171`, data dir `~/.strata-studio`) |
| `strata-studio connection add --name N --url URL [--no-tls-verify] [--ca-file PEM]` | add a server; token from `STRATA_STUDIO_TOKEN` or the first line of stdin |
| `strata-studio connection list [--json]` | list servers (tokens are never printed) |
| `strata-studio connection remove --name N` | remove a server |
| `strata-studio connection test --name N` | probe reachability, readiness, version and token permissions (JSON; exit 1 on failure) |

All commands take `--data-dir` / `--config`.

Environment variables:
- `STRATA_STUDIO_DATA_DIR`, `STRATA_STUDIO_CONFIG`, `STRATA_STUDIO_LISTEN`;
- `STRATA_STUDIO_PASSWORD` (the studio password);
- `STRATA_STUDIO_LOG`: a tracing filter, default `info`. Logs are JSON on
  stderr.

### Configuration file
Everything is optional. Command-line flags win over the environment, which
wins over the file.

```toml
listen = "127.0.0.1:7171"
data_dir = "~/.strata-studio"
# Accept these extra Host names on a loopback listener (e.g. behind a local proxy).
allowed_hosts = []
# Allow a non-loopback listener without TLS, behind a TLS-terminating proxy.
allow_insecure_http = false

[auth]
# Either; STRATA_STUDIO_PASSWORD overrides both. At least 12 characters.
password_file = "/etc/strata-studio/password"   # first line; keep it 0600
# password = "..."

[tls]                       # serve HTTPS (rustls)
cert = "/etc/strata-studio/cert.pem"
key = "/etc/strata-studio/key.pem"

[limits]
max_response_bytes = 33554432    # upstream response cap (32 MiB)
request_timeout_ms = 15000       # health/metrics/admin calls
max_query_timeout_ms = 310000    # a query's call: its timeout_ms + 5 s, capped here
admin_timeout_ms = 600000        # compaction and backup
max_concurrent_upstream = 32     # upstream calls in flight
upstream_queue_timeout_ms = 5000 # wait for a slot, then 503
max_body_bytes = 1048576         # browser request bodies
session_ttl_secs = 43200         # idle session lifetime
max_sessions = 1024
```

## Using the UI
The workbench has the layout, the names and the shortcuts of the desktop
database administration tool that most of its users know
([ADR-0062](../adr/0062-studio-pgadmin-parity.md)). What StrataDB cannot do
keeps its place there and is disabled; its tooltip says why.

- **Workspaces** (the bar on the left edge): the default workspace with the
  Object Explorer, the Query Tool workspace, and Preferences at the bottom.
- **Menu bar:**
  - **File:** Preferences, Reset Layout, and Logout when the studio has a
    password;
  - **Object:** what can be done with the selected object, for example
    Register › Server..., Refresh..., View/Edit Data, Scripts, Properties...;
  - **Tools:** Query Tool, Query Log, Backup Server..., Export Data...,
    Maintenance..., Manage Servers, Retention..., Search Objects...;
  - **Help:** Quick Search (menus and help topics), Help Topics, Keyboard
    Shortcuts, About StrataStudio.
- **Object Explorer:** Servers › *server* › Databases › default › Tables ›
  `logs` | `system.query_log` › Columns, Attribute Keys and Resource
  Attribute Keys. The other [system tables](../query-language/system-tables.md)
  have only Columns; one that the token may not read says which permission it
  needs, and its columns can still be seen. Below a server are also Login Roles (the tenant and the
  permissions of the token), Retention, Backups, Query Log and
  Administration.
  - Expanding a server connects it and loads its objects.
  - Arrows move, ←/→ close and open, Enter or a double-click runs the
    default action, and a right-click, the menu key or Shift+F10 opens the
    menu of the object.
  - The number behind an attribute key is an upper bound: it counts all rows
    of the segments that hold the key. At most 500 keys per scope are listed.
- **Tabs that follow the selection:** Dashboard, Properties, SQL, Statistics,
  Dependencies, Dependents and Processes. Tabs can be closed, dragged to
  another place or beside another panel, and maximised; File › Reset Layout
  puts them back.
- **Dashboard:** the Welcome page, or for a connected server
  - **Activity:** graphs of sessions, queries, events, rows, block I/O and
    latencies. Queries per second has a line for all queries that ended, and
    one each for those among them that ended badly: Errors (invalid
    queries, timeouts, and queries that a failure or an overload of the server
    stopped), Refused (over a limit: rows, memory or query slots) and Cancelled. The tooltips of the legend say the
    same. All of it counts the whole server, not one tenant;
  - **State:** sessions (the tenant's queries, which can be cancelled), work
    classes and snapshots;
  - **Configuration:** the settings that the server reports;
  - **Logs:** the tenant's query log as text, JSON, CSV or a table;
  - **System:** CPU, memory and storage of the server process.

  It reads nothing while it is not on screen.
- **Query Tool** (Alt+Shift+Q; the tab is named `default/<tenant>@<server>`):
  - **Running:** Execute script (F5) runs the selection or all statements,
    one after the other, up to the first error; Execute query (Alt+F5) runs
    the statement at the cursor. Explain is F7 and Explain Analyze Shift+F7.
    Cancel query (Alt+Shift+C), closing the tab and disconnecting the server
    cancel the query on the server.
  - **Editor:** completion (Ctrl+Space), find and replace, Format SQL,
    comments, brackets, and macros with `$SELECTION$`. Escape, then Tab
    leaves it with the keyboard.
  - **Data Output:** pages (`page_size` / `next_cursor`), selection of cells,
    rows and columns, copying with or without headers, sorting of the shown
    page, a viewer for long values, and the Graph Visualiser. Numbers are
    shown, copied and saved with the digits the server sent, also beyond
    2^53. `[missing]` is a field that the event does not have; it is not
    null.
  - **Save results to file** (F8, CSV) fetches the pages that are still
    missing and saves the whole result, up to 50,000 rows.
  - **Explain:** the plan as a diagram, a table, statistics and the server's
    text.
  - **Messages** and **Query History** (the last 100 per server, kept in
    this browser).
  - After a reload of the page the tabs come back with their text; nothing
    is run. Preferences › Query Tool › Options turns this off. When a
    session expires, the sign-in covers the page and the work goes on after
    it.
- **Export Data...** writes up to the chosen row limit to a CSV or JSON file,
  with a filter and a choice of columns, as work of the class `batch`.
- **Preferences:** theme (system, light, dark, high contrast), layout,
  editor, results, dashboard, and the keyboard shortcuts.

Preferences, layout, history and macros are kept in the browser
(`localStorage`), the texts of open query tabs in `sessionStorage`. Neither
holds a token.

## Security model
- **Tokens:**
  - stored only in `<data-dir>/connections.toml`: mode `0600`, in a `0700`
    directory, written atomically;
  - sent only as `Authorization: Bearer` from the studio to StrataDB;
  - never returned to the browser (`token_set: true` instead), never
    logged, never put in a URL.
- **Editing a connection:** leave the token empty to keep the saved one. The
  studio asks for it again, and otherwise answers `400` and saves nothing,
  when the change could show the saved token to someone else:
  - a different server address (scheme, host or port; `https://db` and
    `https://db:443` are the same address);
  - for an `https` server whose certificate is verified: turning
    verification off, or setting, changing or clearing the CA file. Each lets
    a server with another certificate pose as yours and read the token.

  This matters because everyone who can use the studio can edit its
  connections, and with no studio password that is every process on the
  machine. They can use a saved token through the studio, but not read it or
  send it elsewhere. Changes that cannot weaken the connection (turning
  verification on, or TLS settings of a plain `http` server) need no token.
- **Listener:** loopback by default. A non-loopback `--listen` needs:
  - a studio password (`STRATA_STUDIO_PASSWORD` or `[auth]`);
  - TLS (`[tls]`), or `allow_insecure_http = true` behind a TLS proxy.
- **Login:** an `HttpOnly`, `SameSite=Strict` session cookie (`Secure`
  under TLS), 12 h idle expiry, and at most 20 failed logins per minute.
  With no password configured (loopback only), there is no login.
- **CSRF:** state-changing requests need `X-Strata-Studio: 1`. A present
  `Origin` must match `Host`, and a present `Sec-Fetch-Site` must be
  same-origin.
- **DNS rebinding:** a loopback studio rejects `Host` names that are not
  loopback, unless they are listed in `allowed_hosts`.
- **Headers:** a strict CSP (`'self'` only, no inline script or style,
  `frame-ancestors 'none'`), `nosniff`, `X-Frame-Options: DENY`,
  `no-referrer`, COOP/CORP, HSTS under TLS, and `no-store` on the API.
- **Bounds:** body, response size, timeouts and upstream concurrency (see
  `[limits]`). Upstream redirects are not followed, and proxy environment
  variables are ignored.
- **Audit:** state changes are logged with target `audit`: the action, the
  actor (`local`, `cli` or a session label), the connection and the outcome.
  The log never contains secrets or query text. StrataDB also audits the
  admin calls themselves (ADR-0022).
- **Tenancy:** each connection's token belongs to one tenant, and StrataDB
  enforces that. The studio adds no access of its own beyond "can log in to
  the studio": every studio user can use every saved connection.

## Studio API (used by the UI)
Errors are `{"error", "message", "retryable", "source": "studio"|"upstream"}`.
Upstream errors add `upstream_status` and, when present, `code`,
`retry_after_ms`, `query_id`, `fingerprint` and `request_id`. They keep
StrataDB's status code (for example 429), and a `Retry-After` header when
StrataDB sent one.

| Method | Path | |
|---|---|---|
| GET | `/api/session` | `auth_required`, `authenticated`, version, limits |
| POST | `/api/auth/login`, `/api/auth/logout` | `{"password"}` |
| GET, POST | `/api/connections` | list (masked) / add `{name, url, token, tls_verify?, ca_file?}` |
| GET, PUT, DELETE | `/api/connections/{name}` | view / patch `{url?, token?, tls_verify?, ca_file?}` (a new address or weaker TLS needs `token`, see Security model) / remove |
| POST | `/api/connections/{name}/test`, `/api/connection-test` | probe a saved connection as saved (no body) / unsaved settings, which include their own `token` |
| GET | `/api/servers/{name}/status` | health + ready + version in one call |
| GET | `/api/servers/{name}/health`, `/ready`, `/version` | proxied |
| POST | `/api/servers/{name}/query` | `{query, query_id?, page_size?, cursor?, workload_class?, timeout_ms?, max_rows?}` |
| GET, DELETE | `/api/servers/{name}/query/{id}` | status / cancel |
| GET | `/api/servers/{name}/metrics` | dashboard summary (rates and interval latencies since the previous call) |
| GET | `/api/servers/{name}/metrics/families` | every parsed Prometheus family |
| GET | `/api/servers/{name}/admin/{workload,memory,threads,snapshots}` | proxied |
| POST | `/api/servers/{name}/admin/compaction`, `/admin/backup` | proxied (`{"name"}` for backup) |
| GET, PUT, DELETE | `/api/servers/{name}/retention` | proxied (`{max_age_days, hold}`) |

The registry file (`connections.toml`, format 1):
```toml
version = 1
[[connection]]
name = "local"
url = "http://127.0.0.1:7070"
token = "sdb_..."
tls_verify = true
# ca_file = "/abs/path/ca.pem"
```

## Development
```sh
cargo build -p stratadb-studio
cargo test -p stratadb-studio          # unit tests + tests/studio.rs (real in-process server)
cargo clippy -p stratadb-studio --all-targets -- -D warnings

# The interface in a headless Chrome, Chromium or Edge (skipped without one).
cargo build -p stratadb-server -p stratadb-studio
scripts/studio_ui_test.py                              # all tests; --list: their names
scripts/studio_ui_test.py paging --ui-dir apps/stratadb-studio/ui    # one, with the files as they are now
```

The browser tests need Python 3.12 and nothing else (ADR-0075). They start
their own server and studios on free ports, with generated data in a temporary
directory, and use none of your browser's profiles. A failure saves pictures of
the pages and the logs of the programs outside the source tree, and says where.
A new screen belongs in `screens()` in `scripts/studio_ui/tests.py`, which the
checks of names, focus, contrast and layout go through.

The UI lives in `apps/stratadb-studio/ui/` and is embedded at compile time,
so rebuild after editing it (or use `--ui-dir`, as above). Every file there
must also be listed in `src/web.rs` (`ASSETS`): a test compares the list with the directory, and
fails if a module, stylesheet or page refers to a file that is not embedded.
The fonts in `ui/fonts/` (Roboto, Source Code Pro) are third-party files
under the licences next to them; everything else, icons included, is our own.
