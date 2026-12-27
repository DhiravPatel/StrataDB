"""The programs under test: one strata-server with two tenants and generated
data, and two studios. All of them listen on free ports of the loopback address
and keep their files in one temporary directory.

`Stack.main` is the studio of most tests. It has no password and three
connections to the same server:

    alpha      tenant acme, all permissions
    beta       tenant globex, all permissions
    readonly   tenant acme, may only query

The tenant scratch is for tests that write.

`Stack.empty` starts without connections and asks for a password.
"""

from __future__ import annotations

import json
import os
import re
import signal
import socket
import subprocess
import time
import urllib.error
import urllib.request
from datetime import datetime, timedelta, timezone
from pathlib import Path

PASSWORD = "correct-horse-battery"
ALL = "ingest,query,cluster.read,cluster.admin,retention.manage,backup.create"
SERVICES = ["auth", "billing", "checkout", "gateway", "inventory", "search", "web"]
SEVERITIES = ["DEBUG", "INFO", "INFO", "INFO", "WARN", "ERROR"]
WORDS = ["accepted", "retried", "rejected", "queued", "finished"]
ROWS = 20_000
#: Numbers that a JavaScript double cannot hold, or would write differently.
EXACT = {"big": "9007199254740993", "neg": "-9223372036854775808", "u64": "18446744073709551615", "zero": "-0.0", "one": "1.0"}
#: The same number for a double as `big`, and the next one: events exact-2 and exact-3.
NEAR = ["9007199254740992", "9007199254740994"]
#: All events of the tenant acme: also exact, exact-2, exact-3 and hostile.
ALL_ROWS = ROWS + 4
#: Text that a page must neither run nor let change the text around it.
HOSTILE = "<img src=x onerror=\"document.title='hacked'\"> \u202egnp.exe"


class StackError(Exception):
    pass


def events(count: int, prefix: str, start: datetime) -> list[dict]:
    """The same list for the same arguments; the last one is the newest."""
    return [{
        "event_id": f"{prefix}-{i:05}", "event_time": (start + timedelta(milliseconds=250 * i)).strftime("%Y-%m-%dT%H:%M:%S.%fZ"),
        "service": SERVICES[i % 7], "severity": SEVERITIES[i % 6], "body": f"request {i} {WORDS[i % 5]}",
        "attributes": {"region": ["eu-west", "us-east"][i % 2], "status": [200, 200, 404, 500][i % 4], "n": i},
    } for i in range(count)]


def http(url: str, body: bytes | None = None, headers: dict | None = None, timeout: float = 120) -> bytes:
    request = urllib.request.Request(url, data=body, headers=headers or {})
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    try:
        with opener.open(request, timeout=timeout) as r:
            return r.read()
    except urllib.error.HTTPError as e:
        raise StackError(f"{url}: {e.code} {e.read()[:500]!r}") from e


def free_port() -> int:
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


class Program:
    """A process that says in its log, as JSON lines, where it listens."""

    def __init__(self, name: str, args: list, log: Path, pattern: str, env: dict | None = None):
        self.name, self.log = name, log
        with log.open("wb") as out:
            self.process = subprocess.Popen([str(a) for a in args], stdin=subprocess.DEVNULL, stdout=out, stderr=out, env=env, start_new_session=True)
        until = time.monotonic() + 60
        while True:
            found = re.search(pattern, log.read_text(errors="replace"))
            if found:
                self.port = int(found[1])
                return
            if self.process.poll() is not None or time.monotonic() > until:
                self.stop()
                raise StackError(f"{name} did not start; its log ends with:\n{self.tail()}")
            time.sleep(0.02)

    def tail(self, lines: int = 15) -> str:
        return "\n".join(self.log.read_text(errors="replace").splitlines()[-lines:])

    def stop(self) -> None:
        if self.process.poll() is None:
            self.process.send_signal(signal.SIGTERM)
            try:
                self.process.wait(20)
            except subprocess.TimeoutExpired:
                self.process.kill()
                self.process.wait()


class Stack:
    def __init__(self, server: Path, studio: Path, directory: Path):
        self.server_bin, self.studio_bin, self.dir = server, studio, directory
        self.programs: list[Program] = []
        self.start = (datetime.now(timezone.utc) - timedelta(days=1)).replace(microsecond=0)
        self.acme = events(ROWS, "a", self.start)
        self.globex = events(30, "g", self.start)
        # Nothing of the caller's configuration reaches the programs.
        self.env = {k: v for k, v in os.environ.items() if not k.startswith(("STRATA", "HTTP_PROXY", "HTTPS_PROXY"))} | {"HOME": str(directory)}

    def up(self) -> None:
        data = self.dir / "server"
        self.tokens = {who: self.token(data, tenant, permissions) for who, tenant, permissions in [
            ("alpha", "acme", ALL), ("beta", "globex", ALL), ("readonly", "acme", "query"), ("scratch", "scratch", ALL)]}
        # The server logs the address it was given, not the port it got for 0.
        port = free_port()
        self.url = f"http://127.0.0.1:{port}"
        self.serve(data, port)
        self.ingest("alpha", self.acme)
        self.ingest("beta", self.globex)
        attributes = "{" + ",".join(f'"{k}":{v}' for k, v in EXACT.items()) + "}"
        special = {"event_time": self.acme[0]["event_time"], "service": "numbers", "severity": "INFO"}
        self.ingest_text("alpha", json.dumps({**special, "event_id": "exact", "body": "numbers"})[:-1] + f', "attributes": {attributes}}}\n')
        for i, n in enumerate(NEAR):
            self.ingest_text("alpha", json.dumps({**special, "event_id": f"exact-{i + 2}", "body": "numbers", "attributes": {"big": int(n)}}) + "\n")
        self.ingest_text("alpha", json.dumps({**special, "event_id": "hostile", "body": HOSTILE}) + "\n")
        # The keys of attributes are known for flushed rows, and stopping flushes them.
        self.server.stop()
        self.serve(data, port)
        self.main = self.studio("studio", {who: token for who, token in self.tokens.items() if who != "scratch"})
        self.empty = self.studio("studio-empty", {}, PASSWORD)
        self.slow = self.slow_query()

    def serve(self, data: Path, port: int) -> None:
        self.server = self.run("strata-server", [self.server_bin, "serve", "--data-dir", data, "--listen", f"127.0.0.1:{port}", "--backup-dir", self.dir / "backups"], r'"message":"listening".*?"addr":"127\.0\.0\.1:(\d+)"')

    def run(self, name: str, args: list, pattern: str, env: dict | None = None) -> Program:
        p = Program(name, args, self.dir / f"{name}.log", pattern, {**self.env, **(env or {})})
        self.programs.append(p)
        return p

    def studio(self, name: str, connections: dict, password: str | None = None) -> str:
        data = self.dir / name
        for who, token in connections.items():
            subprocess.run([self.studio_bin, "connection", "add", "--data-dir", data, "--name", who, "--url", self.url], check=True, env={**self.env, "STRATA_STUDIO_TOKEN": token}, capture_output=True)
        p = self.run(name, [self.studio_bin, "serve", "--data-dir", data, "--listen", "127.0.0.1:0"], r"listening on http://127\.0\.0\.1:(\d+)/", {"STRATA_STUDIO_PASSWORD": password} if password else None)
        return f"http://127.0.0.1:{p.port}"

    def token(self, data: Path, tenant: str, permissions: str) -> str:
        r = subprocess.run([self.server_bin, "token", "create", "--data-dir", data, "--tenant", tenant, "--permissions", permissions], check=True, env=self.env, capture_output=True, text=True)
        return json.loads(r.stdout)["token"]

    def secrets(self) -> list[str]:
        """What must not show up in a page, an address or a log."""
        return [PASSWORD, *self.tokens.values()]

    def leaks(self) -> list[str]:
        """The logs that contain one of them."""
        return [log.name for log in sorted(self.dir.glob("*.log")) if any(s.encode() in log.read_bytes() for s in self.secrets())]

    # -- The server's own API, to prepare data and to compare with the screen

    def headers(self, who: str, kind: str = "application/json") -> dict:
        return {"Authorization": f"Bearer {self.tokens[who]}", "Content-Type": kind}

    def ingest(self, who: str, rows: list[dict]) -> None:
        for i in range(0, len(rows), 5000):
            self.ingest_text(who, "".join(json.dumps(r) + "\n" for r in rows[i:i + 5000]))

    def ingest_text(self, who: str, text: str) -> None:
        http(f"{self.url}/api/v1/ingest", text.encode(), self.headers(who, "application/x-ndjson"))

    def query_text(self, sql: str, who: str = "alpha", **more) -> str:
        """The answer as the server wrote it, with all digits."""
        return http(f"{self.url}/api/v1/query", json.dumps({"query": sql, **more}).encode(), self.headers(who)).decode()

    def query(self, sql: str, who: str = "alpha", **more) -> list[dict]:
        return json.loads(self.query_text(sql, who, **more))["rows"]

    def outcomes(self) -> dict[str, float]:
        """stratadb_queries_total by outcome."""
        text = http(f"{self.url}/api/v1/metrics", headers=self.headers("alpha")).decode()
        return {m[1]: float(m[2]) for m in re.finditer(r'^stratadb_queries_total\{outcome="(\w+)"\} (\S+)$', text, re.M)}

    def slow_query(self, seconds: float = 12.0) -> str:
        """A query that takes about this long, whatever the build and the
        machine: a filter with as many terms as a first try says are needed."""
        def sql(terms: int, salt: str) -> str:
            return "SELECT count(*) AS n FROM logs WHERE " + " OR ".join(f"body ILIKE '%{salt}{i}%'" for i in range(terms))
        terms, took = 40, 0.0
        while True:
            t0 = time.monotonic()
            self.query(sql(terms, "x"))
            took = time.monotonic() - t0
            if took > 0.4 or terms >= 2000:
                break
            terms = min(2000, terms * 4)
        return sql(max(20, min(2400, int(terms * seconds / took))), "y")

    def down(self) -> None:
        for p in reversed(self.programs):
            p.stop()
