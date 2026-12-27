#!/usr/bin/env python3
"""Tests of StrataStudio's interface in a real browser (ADR-0075).

Starts strata-server with generated data and strata-studio on free ports of the
loopback address, and drives a headless Chrome or Chromium with a fresh profile
over the DevTools protocol. Only the Python standard library is used. Without a
browser the tests are skipped, unless --require-browser is given.

Usage:
  cargo build -p stratadb-server -p stratadb-studio
  scripts/studio_ui_test.py                    all tests
  scripts/studio_ui_test.py paging contrast    tests whose name contains one of these
  scripts/studio_ui_test.py --list             the names

A failure saves a picture of every page of the test and the logs of the
programs in a directory outside the source tree, and says where.
"""

from __future__ import annotations

import argparse
import os
import shutil
import sys
import tempfile
import time
import traceback
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
sys.dont_write_bytecode = True
sys.path.insert(0, str(ROOT / "scripts"))

from studio_ui.app import App  # noqa: E402
from studio_ui.cdp import Browser, BrowserError, find_browser  # noqa: E402
from studio_ui.stack import Stack  # noqa: E402
from studio_ui.tests import TESTS  # noqa: E402


def arguments() -> argparse.Namespace:
    built = Path(os.environ.get("CARGO_TARGET_DIR", ROOT / "target")) / "debug"
    p = argparse.ArgumentParser(description="Tests of StrataStudio's interface in a headless browser.")
    p.add_argument("names", nargs="*", help="run only tests whose name contains one of these")
    p.add_argument("--list", action="store_true", help="print the names of the tests")
    p.add_argument("--server-bin", type=Path, default=built / "strata-server")
    p.add_argument("--studio-bin", type=Path, default=built / "strata-studio")
    p.add_argument("--chrome", help="the browser (default: $CHROME, or an installed Chrome, Chromium or Edge)")
    p.add_argument("--require-browser", action="store_true", help="fail instead of skipping when there is no browser")
    p.add_argument("--no-sandbox", action="store_true", help="start the browser without its sandbox, for containers and runners that forbid user namespaces")
    p.add_argument("--ui-dir", type=Path, help="take the interface from this directory instead of from the program, to try changes without a build")
    p.add_argument("--out", type=Path, help="directory for pictures and logs of failures (default: a new temporary one)")
    return p.parse_args()


def failure(app: App | None, name: str, error: Exception, out: Path, secrets: list[str]) -> None:
    """Prints why a test failed, and saves what its pages look like."""
    here = [f for f in traceback.extract_tb(error.__traceback__) if f.filename.endswith("tests.py")]
    where = "\n  ".join(f"tests.py:{f.lineno}: {f.line}" for f in here) or ("when it had ended" if isinstance(error, AssertionError) else "".join(traceback.format_exception(error)))
    text = f"FAILED ({type(error).__name__})\n  {where}\n  {str(error) or 'the condition is not true'}"
    for s in secrets:
        text = text.replace(s, "<secret>")
    print(text)
    out.mkdir(parents=True, exist_ok=True)
    for i, page in enumerate(app.pages if app else []):
        try:
            picture = out / f"{name}{f'-{i + 1}' if i else ''}.png"
            page.screenshot(picture)
            print(f"  picture: {picture}")
        except (BrowserError, OSError) as e:
            print(f"  no picture: {e}")
        for problem in page.problems[:20]:
            print(f"  the page reported: {problem}")


def main() -> int:
    args = arguments()
    tests = [(name, f) for name, f in TESTS if not args.names or any(n in name for n in args.names)]
    if args.list:
        print("\n".join(name for name, _ in tests))
        return 0
    if not tests:
        print(f"no test has a name with {' or '.join(args.names)}", file=sys.stderr)
        return 2
    chrome = find_browser(args.chrome)
    if not chrome:
        found = f"{args.chrome} is not a program" if args.chrome else "no Chrome, Chromium or Edge was found (set CHROME or --chrome)"
        print(f"{'FAILED' if args.require_browser else 'SKIPPED'}: the tests of the studio's interface need a browser: {found}")
        return 1 if args.require_browser else 0
    for program in (args.server_bin, args.studio_bin):
        if not program.is_file():
            print(f"{program} does not exist: run `cargo build -p stratadb-server -p stratadb-studio` first", file=sys.stderr)
            return 2

    out = args.out or Path(tempfile.gettempdir()) / f"studio-ui-{os.getpid()}"
    work = Path(tempfile.mkdtemp(prefix="studio-ui-work-"))
    failed: list[str] = []
    stack, browser = Stack(args.server_bin, args.studio_bin, work), None
    began = time.monotonic()
    try:
        stack.up()
        browser = Browser(chrome, work / "profile", work / "browser.log", not args.no_sandbox)
        print(f"{browser.version}, {len(tests)} tests, ready after {time.monotonic() - began:.0f} s", flush=True)
        for name, run in tests:
            print(f"{name} ... ", end="", flush=True)
            t0, app = time.monotonic(), None
            downloads = work / "downloads" / name
            downloads.mkdir(parents=True)
            try:
                app = App(browser, stack, downloads, args.ui_dir)
                run(app)
                app.check_clean()
                print(f"ok ({time.monotonic() - t0:.1f} s)", flush=True)
            except Exception as e:  # also a list that is shorter than a test expects: the other tests still run
                failed.append(name)
                failure(app, name, e, out, stack.secrets())
            finally:
                try:
                    if app:
                        browser.drop_context(app.context)
                except (BrowserError, OSError) as e:
                    print(f"  the browser does not close the pages of {name}: {e}", flush=True)
        for log in stack.leaks():
            failed.append(log)
            print(f"FAILED: a token or the password is in {log}")
    finally:
        if browser:
            browser.close()
        stack.down()
        if failed or sys.exc_info()[0]:
            out.mkdir(parents=True, exist_ok=True)
            for log in work.glob("*.log"):
                shutil.copy(log, out)
            print(f"logs: {out}")
        shutil.rmtree(work, ignore_errors=True)
    passed = sum(name not in failed for name, _ in tests)
    print(f"{passed} of {len(tests)} tests passed in {time.monotonic() - began:.0f} s" + (f"; failed: {', '.join(failed)}" if failed else ""))
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
