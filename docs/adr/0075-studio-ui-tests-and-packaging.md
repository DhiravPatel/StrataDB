# ADR-0075: StrataStudio's interface is tested in a real browser, and the studio is packaged

- **Status:** Accepted
- **Extends:** ADR-0041 (StrataStudio) and ADR-0062 (its interface), which had
  no automatic tests of the interface.
- **Format:** none

## Context
- The interface is about 120 plain JavaScript modules. `cargo test` can only see
  that they are embedded and that their imports resolve. Everything else was
  checked by hand, or with scripts that are not in the repository, so every
  change could break it unnoticed.
- The repository has no JavaScript toolchain, and ADR-0041 wants none. Adding
  Node, Playwright or Selenium would bring hundreds of packages for the tests
  of one program.
- The studio could only be run from a build: there was no unit and no image, and
  so no recommended confinement for a program that keeps API tokens.

## Decision
### Tests in a browser
- **`scripts/studio_ui_test.py`** starts `strata-server` with generated data and
  two studios (one with a password) on free loopback ports, and drives an
  installed Chrome, Chromium or Edge. It uses the Python standard library only.
  Python is already needed for the layer check.
- **The DevTools protocol over a pipe** (`--remote-debugging-pipe`), not over a
  port: no WebSocket client is needed, and no other program of the machine can
  drive the browser meanwhile.
- **Real input.** Keys and mouse events go through the browser, so focus, scroll,
  covered elements and shortcuts behave as for a user. A click fails when
  something covers the element. The clipboard is the one thing replaced: the
  tests must not write to that of the person at the machine.
- **Waiting on conditions**, with one exception: that a hidden dashboard reads
  nothing can only be seen by letting two refresh periods pass.
- **Expected values** come from the generated data or from the server's API,
  never from the page.
- **Every test has a storage of its own,** as in a fresh profile, and fails on an
  error or a warning in the console, an uncaught exception, a request to another
  host, an error status that the test did not announce, or a token or password in
  an address, a cookie that scripts can read, the storage or the elements of the
  page. At the end the logs of the programs are searched for them too.
- **Accessibility** is checked on every screen that `screens()` in
  `scripts/studio_ui/tests.py` lists; a new screen belongs there:
  - every control has a name in the accessibility tree of the browser;
  - every stop of the Tab key is visible and shows the focus, by a ring of at
    least 3:1, by another change of its look, or in a text field by its caret
    (WCAG 2.4.7), and Tab goes on from it (WCAG 2.1.2);
  - the contrast of all texts, computed from the styles, reaches 4.5:1, or 3:1
    for large text (WCAG 1.4.3), in the three themes;
  - every control can be reached with the mouse, after scrolling to it, at
    1024×768, and in a window of 1440×900 at a zoom of 200 %. What a menu, a
    dialog, the value viewer or the find panel covers while it is open does not
    count.
- **Without a browser the tests are skipped** with a message and exit code 0, so
  that the script can be run anywhere. CI passes `--require-browser`, which turns
  that into a failure.
- **`--ui-dir`** serves the files of the source tree in place of the embedded
  ones, so that an edit can be tried without a build.
- They are not part of `cargo test` or `scripts/check.sh`: they need a browser
  and some minutes. CI runs them as the job `studio-ui`.

### Errors on the dashboard
- The server counts six outcomes of a query. The graph "Queries per second" showed
  only `error`, which a healthy server never has, under the name Errors, and left out
  invalid queries, timeouts and cancelled queries. Errors now adds up `invalid`,
  `timeout` and `error`; Refused (`rejected`) and Cancelled (`cancelled`) have lines
  of their own, because each asks for another reaction: correct the query, raise a
  limit, or nothing. The legend explains them. The server counts queries that it
  turned away because it was overloaded (`SERVER_OVERLOADED`) as `error`, not as
  `rejected`, so the legend names them under Errors.

### Packaging
- **systemd:** `deployments/systemd/strata-studio.service` has the hardening of
  the server's unit, but a user and directories of its own: a studio that is
  broken into must not reach the data files, and the server must not read the
  tokens of the studio. It listens on `127.0.0.1` and asks for a password, because
  every user of the machine reaches a loopback port.
- **Image:** `deployments/docker/Dockerfile.studio`, separate from the server's,
  so that neither contains the other's program. Inside a container the studio has
  to listen on all addresses, so the existing rules apply: it does not start
  without a password and TLS. Its health check only opens the port: the studio
  has no state that could fail while the port answers.
- **Compose:** a service in the profile `studio`, so that `up` without the
  profile starts what it did before. The port is published on `127.0.0.1`.
- `apps/stratadb-studio/tests/deployment.rs` checks that the two configurations
  are valid, and that the unit and the service have the same confinement as those
  of the server.

## Alternatives
- **Playwright or Selenium:** more comfortable, and they drive Firefox and Safari,
  but they need a toolchain, a driver and downloads that nothing else here needs.
- **`chrome --dump-dom` or a DOM in Python:** neither can press keys, nor compute
  styles and layout.
- **WebDriver over HTTP** with the standard library: needs a matching driver
  program next to the browser, and gives no console, network or accessibility
  events.
- **Tests in Rust:** the same protocol code, plus a new dependency or a hand-made
  client in the workspace, for scripts that change with every screen.
- **Comparing screenshots:** fonts and versions differ between machines, so they
  fail for reasons that are not faults.

## Consequences
- **Only Chromium is covered.** Firefox and Safari, a real screen reader, touch
  and the contrast themes of an operating system remain unchecked.
- **The contrast check** knows background colours only, not images. Lines, icons
  and field borders (WCAG 1.4.11) are not checked.
- **A renamed control breaks its tests:** they find elements by the names that
  users read, and in some places by class names.
- **Names of private protocol methods** may change with a new Chrome. The runner
  uses few of them, most of them stable for years.
