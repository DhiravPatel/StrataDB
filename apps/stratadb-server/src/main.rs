//! `strata-server`: run the HTTP API, manage API tokens, validate configuration.

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use clap::{Args, Parser, Subcommand};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConnection, DigitallySignedStruct};
use serde_json::json;
use stratadb_common::{time, Error, ErrorKind, Result, TenantId};
use stratadb_server::audit::{self, AuditLog};
use stratadb_server::auth::TokenStore;
use stratadb_server::config::{resolve, FileConfig, Overrides, Resolved};
use stratadb_server::{net, parse_permissions, router, tls, AppState};
use stratadb_storage::Engine;

#[derive(Parser)]
#[command(name = "strata-server", version, about = "StrataDB server")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

/// Settings shared by `serve` and `config`. Precedence: flag > env > file > default.
#[derive(Args, Clone)]
struct ServeOpts {
    /// TOML configuration file (see docs/operations/configuration.md).
    #[arg(long, env = "STRATADB_CONFIG")]
    config: Option<PathBuf>,
    #[arg(long, env = "STRATADB_DATA_DIR")]
    data_dir: Option<PathBuf>,
    /// Default 127.0.0.1:7070.
    #[arg(long, env = "STRATADB_LISTEN")]
    listen: Option<SocketAddr>,
    /// async | sync | group_commit (default group_commit).
    #[arg(long, env = "STRATADB_DURABILITY")]
    durability: Option<String>,
    /// Allow a non-loopback address without TLS (not recommended).
    #[arg(long)]
    insecure_allow_remote_without_tls: bool,
    #[arg(long)]
    max_body_bytes: Option<usize>,
    /// Enable `POST /api/v1/admin/backup`, writing named backups here.
    #[arg(long, env = "STRATADB_BACKUP_DIR")]
    backup_dir: Option<PathBuf>,
    /// Default retention for tenants without a policy (days; omit = keep forever).
    #[arg(long)]
    default_retention_days: Option<u64>,
    /// PEM certificate chain; enables TLS (requires --tls-key).
    #[arg(long, env = "STRATADB_TLS_CERT")]
    tls_cert: Option<PathBuf>,
    /// PEM private key for --tls-cert.
    #[arg(long, env = "STRATADB_TLS_KEY")]
    tls_key: Option<PathBuf>,
    /// Key-encryption key file: enables encryption at rest (ADR-0024).
    #[arg(long, env = "STRATADB_KEY_FILE")]
    key_file: Option<PathBuf>,
}

impl ServeOpts {
    fn resolve(&self) -> Result<Resolved> {
        let file = match &self.config {
            Some(p) => FileConfig::load(p)?,
            None => FileConfig::default(),
        };
        resolve(
            &file,
            &Overrides {
                data_dir: self.data_dir.clone(),
                listen: self.listen,
                durability: self.durability.clone(),
                tls_cert: self.tls_cert.clone(),
                tls_key: self.tls_key.clone(),
                max_body_bytes: self.max_body_bytes,
                backup_dir: self.backup_dir.clone(),
                default_retention_days: self.default_retention_days,
                insecure_allow_remote_without_tls: self.insecure_allow_remote_without_tls,
                key_file: self.key_file.clone(),
            },
        )
    }
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the HTTP API.
    Serve(ServeOpts),
    /// Validate configuration and print the effective (secret-free) settings.
    Config(ServeOpts),
    /// Exit 0 if the server at --addr is ready: GET /api/v1/ready answers 200.
    /// A server whose engine has failed answers 503 and must be restarted.
    Healthcheck {
        #[arg(long, default_value = "127.0.0.1:7070")]
        addr: SocketAddr,
        /// Use HTTPS. The certificate is not verified, so --addr must be a
        /// loopback address.
        #[arg(long, conflicts_with = "tcp_only")]
        tls: bool,
        /// Only check that the port accepts connections; a server whose engine
        /// has failed passes too.
        #[arg(long)]
        tcp_only: bool,
    },
    /// Manage API tokens (a running server picks up changes by itself).
    Token {
        #[command(subcommand)]
        cmd: TokenCmd,
    },
    /// Verify the hash chain of the audit log through all its files. Exit code
    /// 0: intact; 3: something was altered or removed; 1: it could not be read.
    AuditVerify {
        #[arg(long)]
        data_dir: PathBuf,
    },
    /// Print the lines of the audit log as stored, all files, oldest first,
    /// and verify the chain on the way (exit codes as for `audit-verify`).
    AuditShow {
        #[arg(long)]
        data_dir: PathBuf,
        /// Only records from this time on (RFC 3339, e.g. 2026-12-26T00:00:00Z).
        #[arg(long, value_parser = parse_time)]
        since: Option<i64>,
        /// Only records before this time (RFC 3339).
        #[arg(long, value_parser = parse_time)]
        until: Option<i64>,
        /// Only this event, e.g. `token_create`; repeat it for several.
        #[arg(long)]
        event: Vec<String>,
        /// Only records of callers of this tenant.
        #[arg(long)]
        tenant: Option<String>,
        /// Only the newest N of these records (at most 1000).
        #[arg(long, value_parser = clap::value_parser!(u16).range(1..=1000))]
        last: Option<u16>,
    },
}

fn parse_time(s: &str) -> std::result::Result<i64, String> {
    time::parse_rfc3339(s).map_err(|e| e.to_string())
}

/// Exit code of the audit commands for a broken chain.
const EXIT_AUDIT_BROKEN: u8 = 3;

#[derive(Subcommand)]
enum TokenCmd {
    /// Create a token; the plaintext is printed once and never stored.
    Create {
        #[arg(long)]
        data_dir: PathBuf,
        #[arg(long)]
        tenant: String,
        /// Comma-separated, e.g. `ingest,query`.
        #[arg(long)]
        permissions: String,
        #[arg(long)]
        ttl_days: Option<u64>,
        #[arg(long)]
        description: Option<String>,
    },
    List {
        #[arg(long)]
        data_dir: PathBuf,
    },
    Revoke {
        #[arg(long)]
        data_dir: PathBuf,
        #[arg(long)]
        id: String,
    },
}

/// Wait at shutdown for cancelled queries to end and be recorded.
const CANCEL_WAIT: Duration = Duration::from_secs(5);

async fn shutdown_signal() {
    let ctrl_c = tokio::signal::ctrl_c();
    #[cfg(unix)]
    {
        let mut term =
            match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
                Ok(t) => t,
                Err(_) => {
                    let _ = ctrl_c.await;
                    return;
                }
            };
        tokio::select! {
            _ = ctrl_c => {},
            _ = term.recv() => {},
        }
    }
    #[cfg(not(unix))]
    let _ = ctrl_c.await;
}

/// JSON logs on stderr; level via `STRATADB_LOG` (e.g. `info`, `debug`,
/// `stratadb_storage=debug,access=warn`). Default `info`.
fn init_logging() {
    let filter = tracing_subscriber::EnvFilter::try_from_env("STRATADB_LOG")
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .json()
        .flatten_event(true)
        .with_current_span(false)
        .with_span_list(false)
        .with_target(true)
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .try_init();
}

fn serve(r: Resolved) -> Result<()> {
    // Server lifecycle (spec IX.22.7): STARTING until the config is applied.
    let life = Arc::new(stratadb_server::lifecycle::Lifecycle::default());
    let tls = match &r.tls {
        Some(t) => Some(Arc::new(tls::Certificates::load(&t.cert, &t.key)?)),
        None => None,
    };
    let tokens = TokenStore::load(&r.data_dir)?;
    if tokens.list().iter().all(|t| t.revoked) {
        tracing::warn!(
            component = "auth",
            "no active API tokens; create one with `strata-server token create`"
        );
    }
    // Thread plan (STRATA-SYS-03-014/015): every engine thread is named
    // `sx-*` and registered in the inventory (GET /api/v1/admin/threads).
    let _main_thread = stratadb_common::threads::register(stratadb_common::threads::Role::Main);
    let plan = r.threads;
    // Host facts at startup (spec STRATA-SYS-02-003, partial); the full
    // readiness check is `strata doctor host`.
    let read = |p: &str| std::fs::read_to_string(p).ok().map(|s| s.trim().to_owned());
    tracing::info!(
        component = "server",
        os = std::env::consts::OS,
        arch = std::env::consts::ARCH,
        kernel = read("/proc/sys/kernel/osrelease").unwrap_or_else(|| "unknown".into()),
        logical_cpus = stratadb_common::threads::logical_cpus(),
        thp =
            read("/sys/kernel/mm/transparent_hugepage/enabled").unwrap_or_else(|| "unknown".into()),
        clocksource = read("/sys/devices/system/clocksource/clocksource0/current_clocksource")
            .unwrap_or_else(|| "unknown".into()),
        "host (run `strata doctor host` for the readiness report)"
    );
    // Effective limits (STRATA-SYS-02-027/028): pools are sized from the
    // cgroup v2 CPU quota and cpuset, the memory budget from memory.max /
    // memory.high, not from host totals.
    {
        let cg = stratadb_common::cgroup::limits();
        let cpu = stratadb_common::cgroup::cpu_plan();
        tracing::info!(
            component = "server",
            cgroup = cg.dir.as_deref().unwrap_or("none"),
            host_cpus = cpu.host,
            effective_cpus = cpu.effective,
            cpu_source = cpu.source,
            cpu_quota = cpu.quota,
            cpuset_cpus = cpu.cpuset,
            memory_max = cg.memory_max,
            memory_high = cg.memory_high,
            io_max_devices = cg.io_max.len(),
            "effective resource limits"
        );
        for l in &cg.io_max {
            tracing::info!(
                component = "server",
                device = %l.device,
                rbps = l.rbps,
                wbps = l.wbps,
                riops = l.riops,
                wiops = l.wiops,
                "cgroup io.max limit (reported; no engine pool is sized from it)"
            );
        }
    }
    // File descriptors (STRATA-SYS-02-036/037): raise the soft limit to the
    // hard limit, then size the segment file cache (half of it by default).
    match stratadb_common::io::raise_nofile_limit() {
        Ok((old, new)) if new > old => {
            tracing::info!(
                component = "server",
                old,
                new,
                "raised RLIMIT_NOFILE soft limit"
            )
        }
        Ok(_) => {}
        Err(e) => tracing::warn!(component = "server", error = %e, "could not raise RLIMIT_NOFILE"),
    }
    if let Some(n) = r.max_open_files {
        stratadb_common::io::configure_max_open_files(n)?;
    }
    if let Some(n) = r.io_max_inflight_per_device {
        stratadb_common::io::configure_max_inflight_per_device(n)?;
    }
    let io = stratadb_common::io::default_io();
    tracing::info!(
        component = "server",
        max_open_files = io.stats().max_open_files,
        max_inflight_per_device = io.stats().max_inflight_per_device,
        backend = io.name(),
        "storage I/O engine"
    );
    stratadb_query::configure_scan_pool(plan.scan)?;
    tracing::info!(
        component = "server",
        cpus = plan.cpus,
        budget = plan.budget,
        net = plan.net,
        scan = plan.scan,
        blocking = plan.blocking,
        total = plan.total(),
        "thread plan"
    );
    let pool = stratadb_query::scan_pool();
    tracing::info!(
        component = "query",
        scan_threads = pool.workers(),
        "scan worker pool started"
    );
    // Memory budget and regions (spec VIII.5.2, STRATA-SYS-02-029).
    let detected = stratadb_common::memory::detect_memory_limit();
    let mplan = r.memory.plan(detected)?;
    let mem = stratadb_server::memory::ServerMemory::new(mplan.clone(), r.server.quotas.clone());
    let mut eopts = r.engine.clone();
    eopts.memory = Some(Arc::clone(&mem.ingest));
    eopts.cache_memory = Some(Arc::clone(&mem.cache));
    eopts.background_memory = Some(Arc::clone(&mem.background));
    // The decoded column cache lives in the cache region.
    if eopts.column_cache_bytes as u64 > mplan.cache {
        tracing::warn!(
            component = "memory",
            configured = eopts.column_cache_bytes,
            capped = mplan.cache,
            "column_cache_bytes capped to the cache memory region"
        );
        eopts.column_cache_bytes = usize::try_from(mplan.cache).unwrap_or(usize::MAX);
    }
    // Flush well before the ingest region fills (active + frozen memtables).
    let cap = usize::try_from(mplan.ingest / 4)
        .unwrap_or(usize::MAX)
        .max(1 << 20);
    if eopts.memtable_max_bytes > cap {
        tracing::info!(
            component = "memory",
            configured = eopts.memtable_max_bytes,
            capped = cap,
            "memtable_max_bytes capped to a quarter of the ingest memory region"
        );
        eopts.memtable_max_bytes = cap;
    }
    tracing::info!(
        component = "memory",
        budget = mplan.budget,
        source = mplan.source,
        detected = detected.map(|d| d.0),
        ingest = mplan.ingest,
        cache = mplan.cache,
        background = mplan.background,
        query_pool = mplan.query,
        query_pool_elastic = mplan.query_elastic,
        cache_min = mplan.cache_min,
        per_query = mplan.per_query,
        "memory budget"
    );
    life.recovering();
    let engine = Arc::new(Engine::open(eopts.clone())?);
    // Evictable caches shrink before queries fail (ADR-0058).
    if let Some(c) = engine.column_cache_reclaimable() {
        mem.register_cache("column", &c);
    }
    life.warming();
    let query_log = if r.query_log.enabled {
        let q = stratadb_server::query_log::QueryLog::open(&r.data_dir, &eopts, &r.query_log)?;
        tracing::info!(
            component = "query_log",
            dir = %stratadb_server::query_log::dir(&r.data_dir).display(),
            flush_ms = r.query_log.flush_interval.as_millis() as u64,
            retention_days = r.query_log.retention.as_secs() / 86_400,
            "system.query_log enabled"
        );
        if let Some(c) = q.engine().column_cache_reclaimable() {
            mem.register_cache("query_log_column", &c);
        }
        Some(Arc::new(q))
    } else {
        None
    };
    let audit = AuditLog::open(&r.data_dir)?.with_rotation(r.audit.clone());
    audit.record(
        "server_start",
        None,
        json!({"listen": r.listen.to_string(), "tls": tls.is_some()}),
    )?;
    let mut state = AppState::new(Arc::clone(&engine), tokens, r.server.clone())
        .with_audit(AuditLog::open(&r.data_dir)?.with_rotation(r.audit.clone()))
        .with_memory(Arc::clone(&mem))
        .with_lifecycle(Arc::clone(&life));
    if let Some(q) = &query_log {
        state = state.with_query_log(Arc::clone(q));
    }
    let admission = state.admission();
    let boost_state = state.clone();
    let drain_state = state.clone();
    // Segment files take half of the descriptor limit by default; client
    // connections at most a quarter.
    let mut conn = r.server.conn.clone();
    if let Some(soft) = stratadb_common::io::nofile_soft_limit() {
        let cap = usize::try_from(soft / 4).unwrap_or(usize::MAX).max(1);
        if conn.max_connections > cap {
            tracing::info!(
                component = "server",
                configured = conn.max_connections,
                capped = cap,
                "max_connections capped to a quarter of RLIMIT_NOFILE"
            );
            conn.max_connections = cap;
        }
    }
    let auditor = state.auditor();
    let conn_stats = state.conn_stats();
    let reload_auditor = auditor.clone();
    let app = router(state);
    let net_id = std::sync::atomic::AtomicUsize::new(0);
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .worker_threads(plan.net)
        .thread_stack_size(stratadb_common::threads::STACK_BYTES)
        // StrataDB runs blocking work on its own sx-blk pool; tokio's
        // blocking pool is only a small reserve (counted in the plan).
        .max_blocking_threads(stratadb_server::TOKIO_BLOCKING_THREADS)
        .thread_name_fn(move || {
            let n = net_id.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            stratadb_common::threads::Role::Net.thread_name(n)
        })
        .on_thread_start(|| {
            stratadb_common::threads::register_current(stratadb_common::threads::Role::Net)
        })
        .on_thread_park(stratadb_common::threads::update_current_cpu)
        .build()
        .map_err(|e| Error::io("starting runtime", e))?;
    let listen = r.listen;
    let (life_rt, health_engine) = (Arc::clone(&life), Arc::downgrade(&engine));
    let served = rt.block_on(async move {
        let life = life_rt;
        // RSS vs tracked memory every 10 s (STRATA-SYS-05-009), off the
        // async workers since reading RSS may spawn `ps` outside Linux.
        // The same tick re-evaluates device/table/server health (it reads
        // disk space).
        let sampler = Arc::clone(&mem);
        // A weak reference, so shutdown can still take sole ownership of the
        // engine to close it.
        let health_life = Arc::clone(&life);
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(10));
            loop {
                tick.tick().await;
                let m = Arc::clone(&sampler);
                let (l, e) = (Arc::clone(&health_life), health_engine.clone());
                let _ = tokio::task::spawn_blocking(move || {
                    m.sample();
                    if let Some(e) = e.upgrade() {
                        l.tick(&e, std::time::Instant::now());
                    }
                })
                .await;
            }
        });
        // Memory pressure (STRATA-SYS-02-029, ADR-0058): every second, read
        // the cgroup's memory.current and memory PSI; near memory.high the
        // caches shrink to their minimum before the kernel throttles.
        let pressure_mem = Arc::clone(&mem);
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(1));
            loop {
                tick.tick().await;
                let m = Arc::clone(&pressure_mem);
                let _ = tokio::task::spawn_blocking(move || {
                    let limit = stratadb_common::cgroup::limits()
                        .memory_limit()
                        .map(|l| l.0);
                    m.pressure_tick(stratadb_common::cgroup::memory_use(), limit);
                })
                .await;
            }
        });
        // Compaction write throttle (spec STRATA-SYS-04-022, ADR-0059): every
        // second, boost the background rewrite rate while no query runs or
        // waits and nothing was ingested.
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(1));
            let mut last_events = 0u64;
            loop {
                tick.tick().await;
                let s = boost_state.clone();
                let mut last = last_events;
                if let Ok(l) = tokio::task::spawn_blocking(move || {
                    s.merge_boost_tick(&mut last);
                    last
                })
                .await
                {
                    last_events = l;
                }
            }
        });
        // Admission controller (spec STRATA-SYS-11-005): AIMD on batch
        // slots, pressure readings, demotions. Reads /proc, so it runs off
        // the async workers.
        let interval = admission.settings().controller_interval;
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(interval);
            loop {
                tick.tick().await;
                let a = Arc::clone(&admission);
                let _ = tokio::task::spawn_blocking(move || a.tick()).await;
            }
        });
        let listener = tokio::net::TcpListener::bind(listen)
            .await
            .map_err(|e| Error::io(format!("binding {listen}"), e))?;
        tracing::info!(component = "server", addr = %listen, tls = tls.is_some(), "listening");
        life.ready();
        let signal_life = Arc::clone(&life);
        let on_signal = move || {
            let l = Arc::clone(&signal_life);
            async move {
                shutdown_signal().await;
                l.draining();
            }
        };
        let clients = net::ClientListener::new(listener, &conn, Arc::clone(&conn_stats));
        let closed = match tls {
            Some(certs) => {
                let reloaded = move || {
                    let e = audit::Entry::new("tls_certificate_reloaded", None, json!({}));
                    if let Some(Err(e)) = reload_auditor.as_ref().map(|a| a.record(e)) {
                        tracing::error!(component = "audit", error = %e, "audit record could not be written");
                    }
                };
                tokio::spawn(tls::watch(
                    Arc::clone(&certs),
                    Arc::clone(&conn_stats),
                    tls::RELOAD_INTERVAL,
                    reloaded,
                ));
                let l = tls::TlsListener::over(clients, certs)
                    .map_err(|e| Error::io("starting TLS listener", e))?;
                net::serve(l, app, &conn, &conn_stats, on_signal()).await
            }
            None => net::serve(clients, app, &conn, &conn_stats, on_signal()).await,
        };
        if closed > 0 {
            tracing::warn!(
                component = "server",
                connections = closed,
                "shutdown deadline reached; closed open connections and cancelled their queries"
            );
        }
        // Cancelled queries stop at their next batch and are recorded.
        if tokio::time::timeout(CANCEL_WAIT, drain_state.queries_finished())
            .await
            .is_err()
        {
            tracing::warn!(component = "server", "queries still running at shutdown");
        }
        Ok::<(), Error>(())
    });
    // Ends the periodic tasks, which hold the engine, so it can be closed,
    // and the connections that could still report security events.
    rt.shutdown_timeout(Duration::from_secs(1));
    // Security events still in memory, before the stop record.
    if let Some(Err(e)) = auditor.map(|a| a.flush()) {
        tracing::error!(component = "audit", error = %e, "audit records could not be written");
    }
    served?;
    tracing::info!(component = "server", "shutting down; flushing");
    if let Err(e) = audit.record("server_stop", None, json!({})) {
        tracing::error!(component = "audit", error = %e, "audit record could not be written");
    }
    if let Some(q) = query_log {
        // Writes the buffered entries; a failure loses only query log entries.
        q.shutdown();
        if let Ok(q) = Arc::try_unwrap(q) {
            if let Err(e) = q.close() {
                tracing::warn!(component = "query_log", error = %e, "closing the query log");
            }
        }
    }
    let closed = match Arc::try_unwrap(engine) {
        Ok(e) => e.close(),
        // A query that ignores its cancellation still holds the engine, and
        // the process exits without dropping it. Recovery covers the rest.
        Err(e) => e.sync_wal(),
    };
    life.stopped();
    closed
}

/// Accepts any certificate. The health check asks a server on its own host
/// whether it is ready and sends no credentials; the certificate names the
/// public host, not the loopback address used here.
#[derive(Debug)]
struct AnyCertificate(Vec<rustls::SignatureScheme>);

impl ServerCertVerifier for AnyCertificate {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.0.clone()
    }
}

fn healthcheck_tls(addr: SocketAddr) -> std::result::Result<ClientConnection, rustls::Error> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let schemes = provider
        .signature_verification_algorithms
        .supported_schemes();
    let cfg = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AnyCertificate(schemes)))
        .with_no_client_auth();
    ClientConnection::new(Arc::new(cfg), addr.ip().into())
}

/// `GET /api/v1/ready`; returns the start of the response.
fn get_ready(s: &mut (impl Read + Write)) -> std::io::Result<String> {
    s.write_all(b"GET /api/v1/ready HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")?;
    let mut buf = Vec::new();
    let end = s.take(16 * 1024).read_to_end(&mut buf);
    // A connection closed without a TLS close_notify is an error, but the
    // response before it is complete.
    if buf.is_empty() {
        end?;
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

fn healthcheck(addr: SocketAddr, tls: bool, tcp_only: bool) -> Result<()> {
    if tls && !addr.ip().is_loopback() {
        return Err(Error::invalid_input(format!(
            "--tls does not verify the certificate, so --addr must be a loopback address, not {addr}"
        )));
    }
    let timeout = Duration::from_secs(3);
    let mut sock = TcpStream::connect_timeout(&addr, timeout)
        .map_err(|e| Error::unavailable(format!("cannot connect to {addr}: {e}")))?;
    if tcp_only {
        return Ok(());
    }
    sock.set_read_timeout(Some(timeout))
        .and_then(|()| sock.set_write_timeout(Some(timeout)))
        .map_err(|e| Error::io("socket", e))?;
    let response = if tls {
        let mut conn =
            healthcheck_tls(addr).map_err(|e| Error::internal(format!("TLS client setup: {e}")))?;
        get_ready(&mut rustls::Stream::new(&mut conn, &mut sock))
    } else {
        get_ready(&mut sock)
    }
    .map_err(|e| Error::unavailable(format!("no response from {addr}: {e}")))?;
    if response.starts_with("HTTP/1.1 200") {
        Ok(())
    } else {
        Err(Error::unavailable(format!(
            "not ready: {} {}",
            response.lines().next().unwrap_or("<no response>"),
            response.split_once("\r\n\r\n").map_or("", |(_, b)| b)
        )))
    }
}

fn audit_verify(data_dir: &Path) -> Result<()> {
    let s = audit::check(data_dir)?;
    if let Some(e) = s.broken {
        return Err(e);
    }
    let (last_seq, last_hash) = s.last.unzip();
    println!(
        "{}",
        json!({"result": "ok", "records": s.records, "files": s.files, "bytes": s.bytes,
               "first_seq": s.first_seq, "last_seq": last_seq, "last_hash": last_hash,
               "torn_tail_bytes": s.torn_bytes})
    );
    Ok(())
}

fn audit_show(data_dir: &Path, filter: &audit::Filter, last: Option<u16>) -> Result<()> {
    fn print(out: &mut impl Write, raw: &[u8]) -> Result<()> {
        out.write_all(raw)
            .and_then(|()| out.write_all(b"\n"))
            .map_err(|e| Error::io("writing records", e))
    }
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    let mut newest = VecDeque::new();
    let shown = audit::show(data_dir, filter, |raw| match last {
        None => print(&mut out, raw),
        Some(n) => {
            if newest.len() == usize::from(n) {
                newest.pop_front();
            }
            newest.push_back(raw.to_vec());
            Ok(())
        }
    })
    .and_then(|s| {
        for raw in &newest {
            print(&mut out, raw)?;
        }
        out.flush().map_err(|e| Error::io("writing records", e))?;
        Ok(s)
    });
    match shown {
        // `| head` has seen enough.
        Err(Error::Io { source, .. }) if source.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
        r => r?.broken.map_or(Ok(()), Err),
    }
}

fn run(cli: Cli) -> Result<()> {
    match cli.cmd {
        Cmd::Serve(o) => {
            init_logging();
            serve(o.resolve()?)
        }
        Cmd::Config(o) => {
            let r = o.resolve()?;
            println!(
                "{}",
                serde_json::to_string_pretty(&r.display()).unwrap_or_default()
            );
            Ok(())
        }
        Cmd::Healthcheck {
            addr,
            tls,
            tcp_only,
        } => healthcheck(addr, tls, tcp_only),
        Cmd::Token {
            cmd:
                TokenCmd::Create {
                    data_dir,
                    tenant,
                    permissions,
                    ttl_days,
                    description,
                },
        } => {
            let mut store = TokenStore::load(&data_dir)?;
            let expires = ttl_days
                .map(|d| {
                    i64::try_from(d)
                        .ok()
                        .and_then(|d| d.checked_mul(86_400_000))
                })
                .map(|ms| ms.map(|ms| time::now_unix_millis().saturating_add(ms)))
                .map(|v| v.ok_or_else(|| Error::invalid_input("ttl-days too large")))
                .transpose()?;
            let (rec, token) = store.create(
                TenantId::new(tenant)?,
                parse_permissions(&permissions)?,
                expires,
                description,
            )?;
            AuditLog::open(&data_dir)?.record(
                "token_create",
                Some((rec.id.as_str(), rec.tenant.as_str())),
                json!({"permissions": rec.permissions.iter().map(|p| p.as_str()).collect::<Vec<_>>(),
                       "expires_ms": rec.expires_ms, "source": "cli"}),
            )?;
            println!(
                "{}",
                json!({"id": rec.id, "tenant": rec.tenant.as_str(),
                "permissions": rec.permissions.iter().map(|p| p.as_str()).collect::<Vec<_>>(),
                "expires_ms": rec.expires_ms, "token": token,
                "note": "store this token now; it cannot be shown again"})
            );
            Ok(())
        }
        Cmd::Token {
            cmd: TokenCmd::List { data_dir },
        } => {
            for r in TokenStore::load(&data_dir)?.list() {
                println!(
                    "{}",
                    json!({"id": r.id, "tenant": r.tenant.as_str(),
                    "permissions": r.permissions.iter().map(|p| p.as_str()).collect::<Vec<_>>(),
                    "revoked": r.revoked, "expires_ms": r.expires_ms, "description": r.description})
                );
            }
            Ok(())
        }
        Cmd::Token {
            cmd: TokenCmd::Revoke { data_dir, id },
        } => {
            TokenStore::load(&data_dir)?.revoke(&id)?;
            AuditLog::open(&data_dir)?.record(
                "token_revoke",
                None,
                json!({"id": id, "source": "cli"}),
            )?;
            println!("{}", json!({"revoked": id}));
            Ok(())
        }
        Cmd::AuditVerify { data_dir } => audit_verify(&data_dir),
        Cmd::AuditShow {
            data_dir,
            since,
            until,
            event,
            tenant,
            last,
        } => audit_show(
            &data_dir,
            &audit::Filter {
                since_ns: since,
                until_ns: until,
                events: event,
                tenant,
            },
            last,
        ),
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let reads_audit = matches!(cli.cmd, Cmd::AuditVerify { .. } | Cmd::AuditShow { .. });
    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!(
                "{}",
                json!({"error": e.kind().as_str(), "message": e.to_string()})
            );
            if reads_audit && e.kind() == ErrorKind::Corruption {
                ExitCode::from(EXIT_AUDIT_BROKEN)
            } else {
                ExitCode::FAILURE
            }
        }
    }
}
