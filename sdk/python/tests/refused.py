"""What the client makes of a refusal, run by apps/stratadb-server/tests/clients.rs
against a server that allows one connection per client address."""

import os
import random
import socket
import threading
from urllib.parse import urlsplit

from stratadb_client import Client, ServerError

url, token = os.environ["STRATADB_REFUSED_URL"], os.environ["STRATADB_TOKEN"]

# Several MB after compression: the server answers long before it has them.
batch = [{"body": random.randbytes(4096).hex()} for _ in range(1000)]
attempts = []
bad = Client(url, "sdb_bad", on_attempt=lambda *a: attempts.append(a))
try:
    bad.ingest(batch)
    raise SystemExit("a bad token was accepted")
except ServerError as e:
    assert (e.status, e.kind) == (401, "unauthenticated"), e
assert len(attempts) == 1, attempts

# The only connection is taken for a while.
u = urlsplit(url)
while True:
    held = socket.create_connection((u.hostname, u.port), timeout=0.2)
    try:
        held.recv(1)  # closed at once while the connection before still counts
    except socket.timeout:  # TimeoutError since Python 3.10
        break
    except OSError:
        pass
threading.Timer(1.0, held.close).start()
r = Client(url, token, max_retries=20, base_backoff=0.1, max_backoff=0.3).ingest([{"body": "x"}])
assert r.accepted == 1 and r.attempts > 1, r
print("refused: ok")
