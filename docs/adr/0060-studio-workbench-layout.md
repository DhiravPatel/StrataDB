# ADR-0060: StrataStudio workbench in the layout of desktop database admin tools

- **Status:** Accepted; the UI (layout, visual system, Query Tool) is superseded
  by ADR-0062, the backend part stands
- **Extends:** ADR-0041 (StrataStudio), ADR-0042 (studio endpoints:
  `whoami`, `schema`, `queries`, the backup list).
- **Format:** none (UI only; the studio's local registry file is unchanged).

## Context
- **The request:** the owner wants StrataStudio to look and work like
  pgAdmin, the tool their users already know.
- **What was different:** StrataStudio worked, but its layout was its own:
  - a sidebar of links instead of an object tree;
  - each view as a tab with no notion of a selected object;
  - a query tool with one stats line;
  - dashboard cards with sparklines.
- **What was unused:** the object browser showed a fixed column list. The
  server's `GET /api/v1/schema` (real attribute keys), `whoami`,
  `queries` and the backup list (ADR-0042) were not used.
- **The reference:** pgAdmin 4 (9.16, installed on the development
  machine) is released under the PostgreSQL licence.
  - Its layout was taken from its source: the panel names
    (`BrowserComponent.jsx`), Query Tool panes and toolbar
    (`QueryToolComponent.jsx`, `MainToolBar.jsx`), dashboard graphs
    (`Dashboard.jsx`) and the light/dark palette (`Theme/light.js`,
    `dark.js`).
  - **No code, icon or logo was copied, and the product name is not used.**
    StrataStudio keeps its own name, logo and code. It reproduces the
    layout, workflow and palette of that class of tool.

## Decision
### Workbench
- **App bar** (primary colour, 32 px): the StrataStudio brand, then
  **File · Object · Tools · Help** menus. These are keyboard-navigable
  (arrows, Enter, Escape) with submenus (Object › Register › Server…;
  View/Edit Data › All / First 100 / Last 100 Rows).
- **Object Explorer** (left, resizable with a splitter whose width is
  kept, keyboard-resizable). A toolbar (Query Tool, View Data, Register
  server, Refresh) sits above an ARIA tree:

  ```
  Servers (n)
    <server> ●status
      Databases (1) › default › Tables (2) › logs | system.query_log
          Columns (14) › name  type
          Attribute keys (n) › attributes['k']  rows      ← GET /schema
          Resource attribute keys (n)
      Login Roles (1) › <tenant>  token <id>             ← GET /whoami
      Retention                                          ← GET /retention
      Backups (n) › <backup>                             ← admin backup list
      Query Log
      Administration
  ```

  - **Loading:** a server's objects load when it is expanded, and are
    refreshed by Refresh.
  - **Selection:** single selection.
  - **Keyboard:** arrows, Home/End, ←/→ collapse/expand, Enter for the
    default action.
  - **Context menus:** right-click, the context-menu key, or Shift+F10.
    They are per object kind: Connect/Refresh, Test Connection, Query
    Tool, Dashboard, Query Log, Administration, Edit Connection, Remove
    Server; for tables: View/Edit Data, Count Rows, Properties.
  - **Double-click:** a table opens its first 100 rows.
- **Browser tabs:** fixed tabs that follow the selection:
  - **Dashboard:** the selected server's, or a Welcome page with Quick
    Links and Getting Started when none is selected;
  - **Properties:** grouped property grids per object kind;
  - **SQL:** highlighted StrataQL for the object, with "Open in Query
    Tool". For tables it adds a commented reference `CREATE TABLE` (never
    runnable; StrataDB tables have a fixed shape);
  - **Statistics:** server gauges; table row count and event-time range
    and column statistics (rows, present, missing, approximate distinct),
    each answered by a bounded query (10 s timeout, normal class);
  - **Dependencies / Dependents:** the honest structural relations
    (database ⇄ tables ⇄ columns). StrataDB has no other dependency
    graph.

  Each panel renders only while visible, again when the selection
  changes, and drops a stale result.
- **Tool tabs** (closable): Query Tool (titled `default/<tenant>@<server>`
  as such tools do), Query Log, Administration, Manage Servers.
  - Middle-click or Delete closes a tab; Ctrl+Alt+] and [ switch tabs.
  - Alt+Shift+Q opens the Query Tool.

### Query Tool
- **Toolbar:**
  - Open File / Save File (local `.sql`, ≤ 1 MiB, read in the browser);
  - Execute (F5, or Ctrl+Enter; runs the selection if any), Explain
    (F7), Explain Analyze (Shift+F7), Stop (Esc);
  - a rows-per-page picker, Download (CSV with F8, or JSON), Clear;
  - execute options (work class, timeout).
- **Upper pane:** Query and Query History tabs. The editor has a
  line-number gutter and reports Ln/Col.
- **Splitter:** a draggable, keyboard-resizable split between the panes,
  whose position is kept.
- **Lower pane:**
  - **Data Output:** a grid whose headers show the column name and its
    type (inferred from the values). It has row numbers, arrow-key cell
    navigation, Ctrl+C to copy a cell, a double-click value viewer, and
    a pager;
  - **Messages:** the statement, a success line with the duration and
    the row count, the server's timing and scan details, or `ERROR:
    <code>: <message>`;
  - **Explain:** the plan.
- **Status bar:** total rows, the query state (queued with its position,
  running, complete, failed), the duration as `00:00:00.123`, the server,
  and Ln/Col.
- **Unchanged behaviour:**
  - query ids and cancellation (also on tab close);
  - paging with automatic fallback for aggregates;
  - refusal countdowns, the formula-safe CSV and the history (100 per
    server).

### Dashboard
- **Graphs:** six line-graph cards over the last 60 samples, at a
  1/2/5/10/30 s refresh (or paused, and paused while hidden):
  - server queries (running, queued);
  - queries per second (total, errors, refused);
  - events in (events and batches per second);
  - rows out (rows scanned per second);
  - storage I/O (segment reads and WAL writes per second);
  - query latency (p50, p95).
- **Server activity:** tabs for
  - **Sessions:** the tenant's active queries, with a confirmed Cancel;
  - **Workload, Memory** (with the cache pool and pressure, ADR-0058),
    **Storage** (with the compaction write limit and the device
    bandwidth, ADR-0059), **Snapshots** and **Threads**.

### Visual system
- **Palette** (one set of CSS variables, light and dark): primary
  `#326690`, selection `#d6effc`, borders `#dde0e6` / `#bac1cd`, toolbar
  and empty space `#ebeef3`, muted text `#646b82`, and the editor token
  colours. The dark theme uses `#1e1e1e` / `#222` / `#234d6e`. The theme
  follows the OS unless chosen (File › Preferences, or the app bar).
- **Density:** 13 px text, 24 px tree rows, 28–30 px tab strips and
  toolbars, 4 px radii. Dialogs have a primary-coloured title bar.
- **Icons:** our own 16 px SVG set (`icons.js`), drawn with
  `createElementNS`.

### Studio backend
- **New proxies:** `GET /api/servers/{name}/whoami`, `/schema` and
  `/queries`.
- **New admin views:** `backup` (list) and `throttle` (ADR-0059).
- **Metrics summary:** now includes the compaction throttle gauges.

### Unchanged constraints
- No inline script or style and no `innerHTML`/`eval`; the CSP is
  unchanged. Element sizes set from JavaScript use the CSSOM, which the
  CSP allows.
- No external resource; everything is embedded with `include_str!`.
- Tokens never reach the browser.
- Every list and history stays bounded:
  - the Object Explorer shows at most 500 keys per scope;
  - Messages keeps 200 lines;
  - there are at most 30 tabs (the oldest closable one goes first).

## Alternatives rejected
- **Embed pgAdmin's React code or assets:** a framework and build step
  would break the no-build, CSP-strict design (ADR-0041). It would also
  ship another project's code and branding.
- **A canvas grid or virtual scrolling:** pages are at most 5,000 rows;
  a DOM table with sticky headers stays simple and accessible.
- **Fetch statistics eagerly for every node:** queries would run while
  browsing. Statistics run only when that tab is visible.

## Consequences
- **Scope:** a UI-only change plus five read-only proxy routes; the
  StrataDB API is unchanged.
- **Not done:**
  - ERD, Schema Diff, PSQL tool, Import/Export dialogs and graphical
    explain (StrataDB has no equivalents yet);
  - preferences beyond the theme;
  - multi-select in the tree;
  - drag-and-drop tab docking.
