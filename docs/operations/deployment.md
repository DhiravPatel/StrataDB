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
the TLS key, so keep the group `stratadb` when you replace either. A new
certificate takes effect at the next restart.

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

StrataStudio has no image or unit yet; run `strata-studio` from a build
(docs/studio/README.md).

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
- Verify the audit chain periodically: `strata-server audit-verify --data-dir …`.
- Alert on `auth_failure_suppressed` in `<data-dir>/audit/audit.log`: more than 50
  failed logins in a second (`details.count` is the number without a record of their
  own). The log is not rotated, so watch its size.
