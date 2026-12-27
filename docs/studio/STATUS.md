# StrataStudio status

Crate `apps/stratadb-studio`, binary `strata-studio`. Design:
[ADR-0041](../adr/0041-strata-studio.md). Usage: [README.md](README.md).

## Done
- **Backend (Rust, axum 0.8):**
  - **Connection registry:** add, edit, test and remove servers, through
    the API and the CLI.
    - The file is TOML, format 1, written atomically with mode `0600` in a
      `0700` directory; a looser mode is tightened on load.
    - Tokens are masked (`token_set`) in every response and in `Debug`
      output, never logged, and never put in URLs.
    - A saved token stays with its server: changing the address, or
      weakening or replacing the certificate check of an `https` server,
      needs the token again. The edit form says so as soon as it applies.
    - URLs are normalized. Credentials, paths and queries in URLs are
      refused. A CA file can be set per connection, and TLS verification can
      be turned off per connection.
  - **Proxy:** health, ready, version and status (all three combined),
    query, query status and cancel, metrics, and the admin
    workload/memory/threads/snapshots views, compaction, backup and
    retention.
    - **Queries** carry `query_id` (the studio generates one if needed),
      `page_size`/`cursor`, `workload_class`, `timeout_ms` and `max_rows`.
      Unknown fields are refused.
    - **Bounds:** a semaphore limits concurrent upstream calls, with a
      bounded wait for a slot. Every call has a timeout, and response sizes
      are capped. Redirects are not followed and environment proxies are
      ignored.
    - **Errors** are structured JSON: StrataDB's `error`, `code`,
      `message`, `retryable` and `retry_after_ms`, plus `upstream_status`,
      `source`, `query_id`, `fingerprint` and `request_id`. They keep
      StrataDB's status and `Retry-After`.
    - **Abandoned queries:** a query whose browser request goes away is
      cancelled upstream.
  - **Metrics:** a Prometheus text parser (bounded; unit-tested).
    - It builds a dashboard summary: gauges, per-second rates between
      scrapes, p50/p95/p99/mean per interval and since start (Prometheus
      `histogram_quantile` interpolation), memory regions, workload gauges
      and threads.
    - The previous scrape is kept per connection, bounded.
  - **Security:**
    - loopback by default; a non-loopback listener requires a password, and
      TLS or an explicit `allow_insecure_http`;
    - password login with a constant-time compare, throttling, and
      `HttpOnly`, `SameSite=Strict` session cookies (`Secure` under TLS);
    - the `X-Strata-Studio` header plus `Origin`/`Sec-Fetch-Site` checks;
    - a `Host` check against DNS rebinding;
    - CSP and security headers, and body limits;
    - `audit` tracing events without secrets;
    - optional TLS listener (rustls).
  - **CLI:** `serve`; `connection add|list|remove|test`. Secrets are never
    taken from flags.
- **UI:** vanilla ES modules, embedded, with no build step and no external
  resources. It follows pgAdmin 4 in layout, wording, look and shortcuts
  ([ADR-0062](../adr/0062-studio-pgadmin-parity.md), which also lists the
  deliberate differences).
  - **Shell:** app bar, workspaces, one dock for all tabs (close, reorder,
    split, maximise, reset), breadcrumbs, Quick Search, and preferences with
    a shortcut editor. Themes: system, light, dark and high contrast.
  - **Object Explorer:** servers with their databases, tables, columns and
    attribute keys (from `GET /schema`), the login role (from `whoami`),
    retention, backups, the query log and administration; an object filter,
    Search Objects, and menus per object. Keyboard model of an ARIA tree.
  - **Panels** that follow the selection: Dashboard, Properties, SQL,
    Statistics, Dependencies, Dependents and Processes.
  - **Dashboard:** Activity, State, Configuration, Logs and System. It polls
    only while it is on screen.
  - **Query Tool:** scripts, query at the cursor, completion, find and
    replace, formatting, macros, files, history, several tabs that survive a
    reload, and cancelling on the server.
  - **Data Output:** pages, ranges, selection, copy options, sorting of the
    shown page, filters by selection, a value viewer, the Graph Visualiser,
    and saving the whole result as CSV or JSON. Numbers keep all their
    digits.
  - **Explain:** diagram, analysis, statistics and text.
  - **Dialogs:** Register and Properties of servers (with a connection test),
    Backup, Export Data, Maintenance (compaction), Retention. A destructive
    retention needs the number of days typed.
  - **Query Log:** filters on window, status, fingerprint, text and minimum
    duration; the most expensive queries by CPU time; details.
  - **How it was checked:** by scripts in headless Chromium on macOS against
    live servers, in light and dark, at 1440, 1280 and 1024 px, with values
    compared to the answers of the API, hostile data, failing servers,
    expired sessions and forced colours. These scripts are not in the
    repository; the tests below replace most of them.
  - **Accessibility,** checked by those tests on every screen: names of all
    controls, visible focus, contrast of texts in the three themes, and
    reachable controls at 1024×768 and at a zoom of 200 %.
- **Packaging** (`deployments/`): a systemd unit, an image and a compose
  service, confined like those of the server (ADR-0075).
- **Tests of the interface:** `scripts/studio_ui_test.py` drives a headless
  Chrome, Chromium or Edge (ADR-0075; README, Development).
- **Tests:** `cargo test -p stratadb-studio`:
  - **Unit tests:** config, registry, auth/CSRF/host, metrics parser and
    summary, error mapping.
  - **Integration tests** (`tests/studio.rs`): a real in-process
    StrataDB server (with the query log enabled) and the studio, both on
    ephemeral ports. They cover:
    - the registry: masking, persistence across restarts, 0600/0700 modes,
      edits keeping the token, and edits refused without it (nothing is
      saved, and the new address is never called);
    - connection probes;
    - queries: pagination, EXPLAIN, errors, studio-side validation, a bad
      token, an unreachable server;
    - the query-log browser's generated SQL;
    - queued status, cancel, `429 TOO_MANY_QUERIES` with retry hints, and
      cancel-on-disconnect;
    - metrics JSON and the 403 without `cluster.read`;
    - admin views and actions (compaction, backup and its conflict,
      backups disabled, retention);
    - auth: login, cookies, logout and throttling;
    - CSRF and `Host` checks, body limits;
    - numbers beyond 2^53 arriving in the browser as the server wrote them;
    - UI assets: headers, CSP, no inline script, module imports resolving,
      no external origins, and no `JSON.parse` on answers of a server (it
      rounds large integers).

  - **Deployment files** (`tests/deployment.rs`): the configurations are
    valid, and the unit and the compose service are confined like those of
    the server.

## Known limitations
- **No JS unit tests:** the repository has no JS toolchain. The UI is
  checked through Rust tests (assets, headers, imports, and the SQL it
  generates) and in a browser. The browser tests do not try opening and saving
  files, find and replace, macros, formatting, auto complete, the scratch pad,
  moving tabs between strips, or what the Graph Visualiser draws.
- **Browsers:** only Chromium is tested. Firefox, Safari, a real screen
  reader and touch were not tried.
- **Not run:** the systemd unit, the image and the compose service were
  written on a machine without systemd and Docker.
- **At a zoom of 200 %** in a window of 1440×900 every control can be reached, but
  the panels of the Query Tool are low: they scroll or have to be maximised, and
  the find panel covers most of the editor while it is open.
- **Field borders** are as light as in the reference and miss the contrast
  that WCAG 1.4.11 asks for; the high contrast theme has strong ones.
- **Attribute keys:** the number at a key counts all rows of the segments
  that hold it, so it is an upper bound. At most 500 keys per scope are
  listed, from flushed segments only.
- **Connection test:** it probes `query`, `cluster.read` and
  `retention.manage` without side effects. `cluster.admin` and
  `backup.create` show once the server is connected (`whoami`).
- **Work in progress is not listed by the server:** the Processes panel knows
  only what this page started, and a reload empties it. Backups and
  compactions cannot be stopped.
- **One tenant per connection:** a connection is one token, so one tenant.
  Studio users are not separated: anyone who can log in to the studio can
  use every saved connection. There is no per-user registry and no roles.
- **Shared login throttle:** the limit is global (20 failures per minute),
  so an attacker can briefly lock out the real user.
- **Sessions** live in memory: restarting the studio logs everyone out.
- **Environment proxies** (`HTTPS_PROXY`) are ignored for upstream calls.
- **Blocking threads:** the upstream client (ureq) is blocking. Each
  in-flight call holds a blocking thread, at most `max_concurrent_upstream`
  (32).
- **Aggregate pagination:** servers since ADR-0042 ignore `page_size` on
  aggregates and answer `"paginated": false`, so those queries run once.
  Older servers reject it with 400; the studio then retries without it, and
  the failed first attempt appears in `system.query_log`.
- **Saving a result** covers at most 50,000 rows, the most that the grid
  holds. Export Data... of a table writes up to its row limit, with at most
  5 minutes for each page of 2,000 rows.
- **Cancelling a large sort** can take seconds after the server has accepted
  it; the status bar then says that the cancellation was requested.
- **Lifetime-only metrics:** the dashboard rates come from the studio's own
  previous scrape, so a new dashboard shows rates only after the second
  refresh, and several studios each keep their own baseline.
- **Memory and query log off:** on a server without memory accounting or
  the query log, those sections show StrataDB's `unsupported` message.

## Server changes requested
**Status: all five are implemented** in `strata-server` (ADR-0042, tests in
`apps/stratadb-server/tests/studio_api.rs`, documented in
`docs/api/http.md`), and the UI uses them.

The original requests are kept below for reference.

1. **Caller identity and permissions.** New endpoint
   `GET /api/v1/whoami`; permission: any valid token.
   ```json
   {"tenant": "acme", "token_id": "b4bf84c58e77b76e",
    "permissions": ["query", "cluster.read", "cluster.admin", "retention.manage", "backup.create"],
    "expires_ms": null}
   ```
   Lets the studio show exact permissions, including `cluster.admin` and
   `backup.create`, and grey out actions the token cannot perform, instead
   of probing. It returns no secret: `token_id` is the public id that
   `token list` already prints.
2. **Schema discovery.** New endpoint `GET /api/v1/schema`; permission:
   `query`; the caller's tenant only.
   ```json
   {"tables": [
      {"name": "logs", "columns": [{"name": "event_time", "type": "timestamp"}, ...],
       "attribute_keys": [{"key": "region", "scope": "attributes", "rows": 1200}, ...],
       "attribute_keys_truncated": false},
      {"name": "system.query_log", "enabled": true, "columns": [...],
       "attribute_keys": [{"key": "elapsed_us", "scope": "attributes"}, ...]}]}
   ```
   `attribute_keys` should be bounded (for example the top 500 by row
   count, from segment metadata or the shredded-key directory, never a
   scan). Lets the object browser list real attribute keys and drop its
   hard-coded column list.
3. **Backup configuration and listing.** New endpoint
   `GET /api/v1/admin/backup`; permission: `backup.create`.
   ```json
   {"enabled": true, "backups": [{"name": "b1", "created_unix_ms": 1764262000000, "bytes": 12345, "rows": 10}],
    "truncated": false}
   ```
   It answers `{"enabled": false, "backups": []}` without `--backup-dir`,
   and the list is bounded (for example the newest 100). Lets the Admin
   panel say up front whether backups are possible, and show existing
   names, instead of learning it from a failed `POST`.
4. **Accept `page_size` on non-paginable queries.** `POST /api/v1/query`
   with `page_size` on an aggregate or `EXPLAIN` should run the query as if
   `page_size` were absent (still bounded by `max_rows`). The response
   would add `"paginated": false` and `next_cursor: null`, instead of
   `400 "aggregate queries cannot be paginated"`. This removes the studio's
   retry and the spurious failed entry in `system.query_log`. (Alternative:
   a `"paginate": "auto"` request field with that behaviour, keeping the
   current 400 for explicit callers.)
5. **List the caller's running and queued queries** (optional, for a
   pgAdmin-like "activity" view). New endpoint `GET /api/v1/queries`;
   permission: `query`; the caller's tenant only. The list is bounded by
   the concurrency limits plus the queue, so it is naturally small.
   ```json
   {"queries": [{"query_id": "ss12…", "state": "running|queued", "class": "normal",
                 "queue_position": null, "elapsed_ms": 1200, "fingerprint": "2e17…",
                 "cancel_requested": false}]}
   ```
   It would carry no query text (or the normalized text only), like
   `system.query_log`.
