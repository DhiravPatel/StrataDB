# Deployment

## systemd (Linux)
```bash
sudo useradd --system --user-group --home /var/lib/stratadb --shell /usr/sbin/nologin stratadb
sudo install -d -o stratadb -g stratadb -m 0700 /var/lib/stratadb /var/backups/stratadb
sudo install -m 0755 target/release/strata-server target/release/strata /usr/local/bin/
# Configuration and TLS files: written by root, readable by the service user.
sudo install -d -m 0755 /etc/stratadb /etc/stratadb/tls
sudo install -o root -g stratadb -m 0640 cert.pem key.pem /etc/stratadb/tls/
sudo install -o root -g stratadb -m 0640 deployments/examples/strata.toml /etc/stratadb/strata.toml   # edit it
sudo -u stratadb strata-server config --config /etc/stratadb/strata.toml           # validate
sudo install -m 0644 deployments/systemd/stratadb.service /etc/systemd/system/
sudo systemctl daemon-reload && sudo systemctl enable --now stratadb
sudo -u stratadb strata-server token create --data-dir /var/lib/stratadb --tenant acme --permissions ingest,query
strata-server healthcheck --addr 127.0.0.1:7070 --tls                              # exit 0 = ready
```
`config` fails if the service user cannot read the file, and `serve` needs to read
the TLS key, so keep the group `stratadb` when you replace either.

**New certificate.** Replace both files. The server reads them again within 10 s, or
at once on `systemctl kill -s HUP stratadb`; open connections keep the old
certificate. If the new pair does not load or match, the old one stays in use, an error
is logged and `strata_tls_reloads_total{result="error"}` rises. Without TLS, SIGHUP
ends the server.

`Restart=on-failure` acts when the process exits. A server whose engine has
failed keeps running and answers 503, so systemd does not restart it: monitor
`/api/v1/ready` (or run the health check below from a timer).

## Docker
`deployments/docker/Dockerfile` (non-root UID 10001, `/data` volume, TLS
material mounted at `/etc/stratadb/tls`, built-in health check) and
`deployments/compose/docker-compose.yml` (read-only root FS, all capabilities
dropped, 60 s stop grace period for flushing). The mounted TLS files must be
readable by UID 10001.

**Verified:** CI builds the image, checks that it runs as UID 10001 and runs
`strata-server --version` in it. **Not verified:** serving traffic, TLS and the
health check in a container, the compose file, and the systemd unit.

**Commit in the program:** `git_commit` of `system.build_info` is the value that
the environment variable `STRATADB_GIT_COMMIT` has while the program is built,
and `NULL` without it (the build does not run git):
`STRATADB_GIT_COMMIT=$(git rev-parse HEAD) cargo build --release --locked -p stratadb-server`,
or `docker build --build-arg STRATADB_GIT_COMMIT=$(git rev-parse HEAD) …`.

## StrataStudio
The studio ([docs/studio/README.md](../studio/README.md)) is a service of its own:
it needs only the HTTP API of the servers, and may run on another machine. It keeps
their API tokens, so it has its own user and shares no directory with a server.

**systemd:**
```bash
sudo useradd --system --user-group --home /var/lib/strata-studio --shell /usr/sbin/nologin strata-studio
sudo install -d -o strata-studio -g strata-studio -m 0700 /var/lib/strata-studio
sudo install -m 0755 target/release/strata-studio /usr/local/bin/
sudo install -d -m 0755 /etc/strata-studio
sudo install -o root -g root -m 0644 deployments/examples/studio.toml /etc/strata-studio/studio.toml   # edit it
# The studio's password, at least 12 characters, for its user alone.
sudo install -o strata-studio -g strata-studio -m 0600 /dev/null /etc/strata-studio/password
sudo tee /etc/strata-studio/password >/dev/null   # type it, Enter, Ctrl+D
sudo install -m 0644 deployments/systemd/strata-studio.service /etc/systemd/system/
sudo systemctl daemon-reload && sudo systemctl enable --now strata-studio
curl http://127.0.0.1:7171/api/session            # {"auth_required":true,…}
```
It listens on `127.0.0.1:7171`. From another machine, use an SSH tunnel
(`ssh -L 7171:127.0.0.1:7171 host`), a proxy that does TLS (add its name to
`allowed_hosts`), or another `listen` address together with `[tls]`. Add the servers
in the interface. With `strata-studio connection add`, stop the service first, and
run it as `sudo -u strata-studio` with the same `--config`.

For the servers, all users of a studio are one client, the studio's address: they
share its connections (`max_connections_per_client`) and its failed logins. When a
connection has a token that was revoked, more than 10 requests in a second are
answered `429` instead of `401`; other connections are not affected (ADR-0068).

**Docker:** `deployments/docker/Dockerfile.studio` builds an image with the same
confinement as the server's (non-root UID 10001, `/data` volume). Inside a container
the studio listens on all addresses, so it starts only with
`STRATA_STUDIO_PASSWORD` and with TLS files at `/etc/strata-studio/tls` that UID
10001 can read. In `deployments/compose/docker-compose.yml` it is a service of the
profile `studio`, published on the loopback address of the host only:
```bash
export STRATA_STUDIO_PASSWORD=…
docker compose -f deployments/compose/docker-compose.yml --profile studio up -d
```
There the server is `https://stratadb:7070`. The studio trusts public certificate
authorities; for a private one, mount its certificate and enter that path as the CA
file of the connection.

**Verified:** `cargo test -p stratadb-studio --test deployment` checks that both
configurations are valid and that the unit and the service are confined like those
of the server. **Not verified:** the unit has not run under systemd. CI builds the
image, asks a confined container for its session over TLS and checks the syntax of
the compose file; nobody has run the compose service.

## Behind a reverse proxy
Name the proxy in the configuration, or all its users count as one client
(ADR-0068):
```toml
[security]
trusted_proxies = ["10.0.0.5", "10.1.0.0/24"]
```
- **The proxy must set `X-Forwarded-For`** to the address it was called from, or append
  that address (nginx: `$proxy_add_x_forwarded_for`). The server takes the last
  address in it that is not a trusted proxy. A proxy that passes on the client's own
  header unchanged lets clients choose their address.
- **The connection limit per client does not apply** to listed proxies and to
  loopback addresses. Limit connections per user in the proxy.
- **Idle connections:** the proxy's keep-alive timeout towards the server must be
  shorter than `[limits] keep_alive_timeout_ms` (75 s).
- **Not listed:** all users of the proxy share the limit of 10 failed logins per
  second that are answered 401, audit records name the proxy, and unless the
  proxy runs on the same host, it may hold only a quarter of
  `max_connections`. Valid tokens work as usual.
- **Other shared addresses:** StrataStudio on another host sends the requests of all
  its users from its own address, and so does a NAT gateway or a container
  platform that rewrites the source address. Raise `[limits]
  max_connections_per_client` if they need more than a quarter of the connections.

## Health check
`strata-server healthcheck --addr 127.0.0.1:7070` asks `GET /api/v1/ready` and
exits 0 only on 200. It fails when the engine has failed (503; restart the
server), while the server shuts down (503), and when nothing listens: while
recovery runs at startup the port is not open yet.

| Option | Use |
|---|---|
| none | plain HTTP |
| `--tls` | HTTPS. The certificate is not verified, because it names the public host and not the loopback address, so `--addr` must be a loopback address. The request carries no credentials |
| `--tcp-only` | only that the port accepts connections; a failed engine passes |

The image runs the `--tls` form and, if that fails, the plain one, so it works
for a container started with or without TLS. Docker marks an unhealthy container
but does not restart it by itself; an orchestrator or a monitor must do that. A
recovery that outlasts the 30 s start period and three more checks shows as
unhealthy until it ends; raise the start period if your WAL takes longer.

## Operational checklist
- Keep `data_dir` on a local SSD with `fsync` that honours flushes (no network FS).
- Monitor `/api/v1/metrics` (`stratadb_engine_failed`, `stratadb_disk_free_bytes`,
  `stratadb_write_rejections_total`, `stratadb_disk_write_rejections_total`).
- `/api/v1/ready` returns 503 when the engine is in the failed state (restart required).
- Back up to another failure domain (docs/runbooks/backup-restore.md).
- Verify the audit chain periodically: `strata-server audit-verify --data-dir …`
  reads all audit files, also while the server runs. Exit code 0: intact; 3:
  altered (runbooks/recovery.md#audit-log); 1: it could not be read. Store the
  `last_seq` and `last_hash` it prints on another machine: a later log that does
  not contain that record had its end removed.
- `strata-server audit-show --data-dir …` prints the records as stored, one JSON
  object per line, with `--since`, `--until` (RFC 3339), `--event` (repeatable),
  `--tenant` and `--last N`.
- Alert on `auth_failure_suppressed` in `<data-dir>/audit/audit.log`: a client had
  more than 10 failed logins in a second, or all together more than 50
  (`details.count` is the number without a record of their own, `details.clients`
  names the clients with the most).
- The server starts a new audit file at 64 MiB and keeps all old ones; `[audit]`
  changes that and can limit their number or age (configuration.md). Ship
  finished files (`audit-<number>.log`, never written to again) off the host. Do
  not rotate or delete audit files with other tools such as `logrotate`: that
  breaks the chain.
