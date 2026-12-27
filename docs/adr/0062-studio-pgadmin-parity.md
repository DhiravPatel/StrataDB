# ADR-0062: StrataStudio looks and works like pgAdmin 4

- **Status:** Accepted
- **Extends:** ADR-0041 (StrataStudio). **Replaces** the layout, the visual
  system and the Query Tool of ADR-0060; its backend part stays as it is.
- **Format:** none (UI only). What the browser keeps in `localStorage` under
  `strata-studio:` is read leniently: a value that does not fit is ignored.

## Context
- **The request:** the owner wants the studio's UI to be exactly like
  pgAdmin's, so that its users are at home at first sight. ADR-0060 had taken
  over the layout of that class of tool, but not its look, its names, its
  dialogs or most of its workflow.
- **The reference** is pgAdmin 4, version 9.16, on the development machine:
  its running UI with an empty profile, measured in the browser (positions,
  sizes, colours, fonts), and the screenshots of its documentation. The
  screens that need a connected server (dashboard, results, explain) were
  compared with those screenshots only, because the reference was never
  connected to a database.
- **The limits** are those of ADR-0041: no framework and no build step, the
  same Content-Security-Policy, no `innerHTML` or `eval`, no external
  resource, and no token in the browser.
- **The licence:** pgAdmin is under the PostgreSQL licence, but its name and
  its logo are not ours to use. The studio takes over arrangement, wording
  and colours. Code, icon files, logos and names are not taken over.

## Decision
### Layout
- **App bar** (30 px) with File, Object, Tools and Help. **Workspace bar** on
  the left edge: default workspace, Query Tool workspace, and Preferences at
  the bottom.
- **Object Explorer** with its small toolbar, 24 px rows and object
  breadcrumbs. Servers have no status dot any more; their icon says whether
  they are connected.
- **One dock for all tabs** (`js/shell/dock.js`): tabs can be closed,
  reordered, split off, maximised and reset. The same component arranges the
  workbench and the panels inside a Query Tool. The arrangement is kept; a new
  Query Tool always starts with the text and the data in front.
- **Dialogs** for one object (Register, Properties, Backup, Export,
  Maintenance, Retention) share one component (`js/ui/object-dialog.js`):
  tabs, label column, error bar at the bottom, Close / Reset / Save.
- **Dashboard:** Activity, State, Configuration, Logs and System, as in the
  reference, filled with what StrataDB measures.
- **Query Tool:** connection bar, toolbar, Query / Query History / Scratch
  Pad above, Data Output / Messages / Explain / Graph Visualiser below, and
  the status bar.

### Visual system
- **Colours** are role variables in `css/base.css` for three themes: light,
  dark and high contrast. The theme follows the operating system unless one
  is chosen in Preferences.
- **Forced colours** (the contrast themes of the operating system) have their
  own rules, so that switches, selection and the active tab stay visible.
- **Fonts:** two are embedded, unmodified, because the reference uses the
  same families and widths decide most of the layout:

  | File | Used for | Licence |
  |---|---|---|
  | `Roboto-Regular.ttf` 2.137 | everything but code | Apache 2.0 |
  | `SourceCodePro-Regular.ttf` 2.030 | queries, plans, ids | SIL OFL 1.1 |

  The licence texts lie next to them in `ui/fonts/`, are served with the UI,
  and are linked from Help › About. Bold is synthesised by the browser, as in
  the reference. "Source" is a reserved font name: the file must not be
  subset or converted under its name.
- **Icons** are our own drawings in `js/icons.js`. They follow the meaning and
  the colour of what users expect in that place, not its shape.

### Behaviour that the look alone does not give
- **Disabled controls say why.** A control that StrataDB cannot support stays
  in its place, disabled, with the reason in its tooltip and in
  `aria-description`. So does one that cannot be used right now.
- **Numbers keep their digits.** JavaScript has only doubles: `JSON.parse`
  turns 9007199254740993 into 9007199254740992 and 1.0 into 1. Rows are read
  with `js/json.js`, which keeps the text of every number that JavaScript
  would write differently, through the grid, the viewer, copying, saving, the
  export and the statistics. Sorting compares large integers exactly; graphs
  draw doubles and name the exact value.
- **Text from the server cannot disguise itself.** It is only ever inserted
  as text, and characters that change the direction of the text around them
  are shown by their number, for example `[U+202E]`, in cells, plans, tables,
  properties, the tree, breadcrumbs, search results, tooltips and graphs. The
  editor, the value viewer, copies and files keep the original.
- **An answer that is not an object or a list is an error.** The API client
  (`js/api.js`) says that the studio cannot read it, instead of handing an
  empty value to a page. Fields that are missing in an object leave their row
  or value empty.
- **Work survives.** After a reload the query tabs come back with their text
  (`sessionStorage`, this browser tab only; nothing is run; can be turned
  off). An expired session shows the sign-in as a modal dialog over
  everything and then continues without a reload.
- **A result belongs to its server.** Its next pages come from the server
  where it ran, also after the tool was connected to another one.

## Deliberate differences
- **Left out, because StrataDB has nothing like it:** the PSQL, Schema Diff,
  ERD, Debugger and AI tools, server groups and tags, SSH tunnels, geometry
  viewer, and all commands that create, drop or change tables.
- **In place, but disabled with a reason:** Commit and Rollback, Add row,
  Paste, Delete and Save Data Changes, Delete on objects, Terminate session,
  and Import in the export dialog.
- **Filled with StrataDB's own facts:** work classes and snapshots instead of
  locks and prepared transactions; the query log instead of a server log;
  only the settings that the server reports; queries instead of sessions; one
  maintenance operation, COMPACT. The Properties of an attribute key give the
  rows of the segments with the key, because the exact number is not known.
- **Explain** gives the time of the whole execution at the top step and a
  dash everywhere else: the server does not measure single steps, and
  invented numbers are worse than none. Text, phases and pruning are extra.
- **Paging** shows "of N+" until the last page was fetched, because a cursor
  gives no total. A result holds at most 50,000 rows in the browser.
- **Added:** `[missing]` next to null, Retention, Backups, Query Log and
  Administration in the tree, Test in the Register dialog, sorting of the
  shown page, keyboard access to the menu of a cell.
- **Not copied, because it is a defect or hard to read:** the cut-off title
  of the Object Explorer; breadcrumbs that cover the Preferences button;
  muted text below a contrast of 4.5:1.
- **Accepted against our own rules:** the borders of text and select fields
  are as light as in the reference, 1.1 to 2.4:1 against the background,
  where WCAG 1.4.11 asks for 3:1. The high contrast theme is there for users
  who need more.

## Alternatives rejected
- **Embed the reference's code:** a React application with a build step, a
  Python server behind it and another project's branding (see ADR-0060).
- **System fonts only:** no licence files and 360 KB less in the binary, but
  every label, tab and column would have another width than users know.
- **BigInt or a JSON library for exact numbers:** BigInt cannot hold 1e+300 or
  -0.0, and a library breaks the rule of no dependencies in the UI.
- **Keep query tabs in `localStorage`:** they would appear in every other
  browser tab and stay after the browser is closed.

## Consequences
- **Tests in the repository** (`tests/studio.rs`) cover what Rust can see:
  that every file is embedded and nothing else is loaded, the headers, that
  numbers pass through the studio unchanged, that only the known readers call
  `JSON.parse`, and the answer by which the UI knows that a server is gone.
- **The UI itself has no automatic tests there** (it has since ADR-0075),
  because the repository has
  no JavaScript toolchain (ADR-0041). It was checked with scripts in headless
  Chromium on macOS, at 1440×900, 1280×800 and 1024×768, against real
  servers, by comparing the numbers on the screen with the answers of the
  API, and by looking at screenshots next to the reference.
- **Not checked:** Firefox and Safari, Windows and Linux, a real screen
  reader, real Windows contrast themes (only emulated), touch, zoom of 200 %
  and more, and TLS servers through the UI.
- **The reference moves on.** The studio follows version 9.16; a newer one
  changes nothing here by itself.
- **Size:** the UI grew from 20 files to 120, most of them small modules. Every
  one has to be listed in `src/web.rs`; a test compares the list with
  the directory.
