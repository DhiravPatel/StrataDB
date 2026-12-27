//! `strata-bench startup`: what opening (and closing) a database costs, by
//! number of segments and by step (ADR-0072, docs/benchmarks/harness.md).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value as J};
use stratadb_common::cpu::CpuTimer;
use stratadb_common::io::{default_max_open_files, IoEngine, PreadEngine};
use stratadb_common::{fsutil, Error, Result, TenantId};
use stratadb_storage::{CompactionOptions, Durability, Engine, EngineOptions, IdempotencyKey};
use stratadb_testkit::{Generator, Profile};

use crate::stats::summarize;

#[derive(clap::Args, Debug)]
pub struct Args {
    /// Databases to build, by number of segments.
    #[arg(long, value_delimiter = ',', default_value = "10,300,3000")]
    pub segments: Vec<usize>,
    #[arg(long, default_value_t = 50)]
    pub rows_per_segment: usize,
    /// Tenants per database (a flush writes one segment for each).
    #[arg(long, default_value_t = 100)]
    pub tenants: usize,
    /// Rows left in the WAL for the next open to replay, in batches of 500.
    #[arg(long, default_value_t = 0)]
    pub wal_rows: usize,
    /// Leave the database as a killed process would, without a clean shutdown.
    #[arg(long)]
    pub killed: bool,
    #[arg(long, default_value_t = 15)]
    pub reps: usize,
    /// Existing database to open instead of building any. It is opened with
    /// the default options and written to (a clean shutdown marks it).
    #[arg(long, conflicts_with_all = ["segments", "data_dir"])]
    pub open: Option<PathBuf>,
    /// Where to build the databases (default: a temporary directory, removed).
    #[arg(long)]
    pub data_dir: Option<PathBuf>,
    /// Write JSON here instead of stdout.
    #[arg(long)]
    pub out: Option<PathBuf>,
}

fn options(dir: &Path) -> EngineOptions {
    let mut o = EngineOptions::new(dir);
    o.background = false;
    o.flush_on_close = false;
    o.compaction = CompactionOptions {
        enabled: false,
        ..CompactionOptions::default()
    };
    o.wal.durability = Durability::Async;
    o
}

/// A database of `segments` segments of `a.rows_per_segment` rows each, and
/// `a.wal_rows` rows in the WAL only.
fn build(dir: &Path, segments: usize, a: &Args) -> Result<()> {
    let e = Engine::open(options(dir))?;
    let mut gen = Generator::new(Profile::HighCardinality, 1, 1);
    let tenants: Vec<TenantId> = (0..a.tenants.clamp(1, segments.max(1)))
        .map(|t| TenantId::new(format!("tenant-{t}")))
        .collect::<Result<_>>()?;
    let mut write = |t: &TenantId, rows: usize, n: usize| {
        let mut events = gen.batch(rows);
        for e in &mut events {
            e.tenant_id = t.clone();
        }
        let key = IdempotencyKey::new(format!("batch-{n}"), [0; 32])?;
        e.write_batch_idempotent(t, events, Some(key)).map(|_| ())
    };
    for s in 0..segments {
        write(&tenants[s % tenants.len()], a.rows_per_segment.max(1), s)?;
        if (s + 1) % tenants.len() == 0 {
            e.flush()?;
        }
    }
    e.flush()?;
    for (i, start) in (0..a.wal_rows).step_by(500).enumerate() {
        let rows = (a.wal_rows - start).min(500);
        write(&tenants[i % tenants.len()], rows, segments + i)?;
    }
    if e.stats().segments != segments {
        return Err(Error::internal("the database has another segment count"));
    }
    e.close()
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

/// Open and close the database `reps` times.
fn measure(dir: &Path, reps: usize, killed: bool) -> Result<J> {
    let mut wall = Vec::new();
    let mut cpu = Vec::new();
    let mut close = Vec::new();
    let mut steps: [Vec<f64>; 5] = Default::default();
    let mut last = J::Null;
    for rep in 0..reps.max(1) + 1 {
        // An engine of its own: its counters are this open's, and no file is
        // still open from the run before.
        let io = Arc::new(PreadEngine::new(default_max_open_files()));
        let mut o = options(dir);
        o.io = Some(Arc::clone(&io) as Arc<dyn IoEngine>);
        let dirs = fsutil::dir_syncs();
        let t = CpuTimer::start();
        let e = Engine::open(o)?;
        let s = t.stop();
        let (io, dirs_open) = (io.stats(), fsutil::dir_syncs() - dirs);
        let r = e.open_report().clone();
        let t = Instant::now();
        if killed {
            drop(e);
        } else {
            e.close()?;
        }
        let closed = t.elapsed();
        if rep == 0 {
            // It may have followed another kind of shutdown.
            continue;
        }
        wall.push(ms(s.wall));
        cpu.push(ms(s.process_cpu));
        close.push(ms(closed));
        for (v, d) in steps.iter_mut().zip([
            r.steps.directory,
            r.steps.manifest,
            r.steps.cleanup,
            r.steps.segments,
            r.steps.wal,
        ]) {
            v.push(ms(d));
        }
        last = json!({
            "segments": r.segments,
            "wal_rows_replayed": r.rows_recovered_from_wal,
            "file_opens": io.opens,
            "file_reads": io.reads,
            "bytes_read": io.bytes_read,
            "file_fsyncs": io.syncs,
            "directory_fsyncs": dirs_open,
        });
    }
    let median = |v: &[f64]| summarize(v).median;
    last["open_ms"] = json!(summarize(&wall));
    last["open_cpu_ms"] = json!(median(&cpu));
    last["close_ms"] = json!(median(&close));
    last["steps_ms"] = json!({
        "directory": median(&steps[0]), "manifest": median(&steps[1]),
        "cleanup": median(&steps[2]), "segments": median(&steps[3]), "wal": median(&steps[4]),
    });
    Ok(last)
}

pub fn run(a: &Args) -> Result<J> {
    let mut results = Vec::new();
    if let Some(dir) = &a.open {
        results.push(measure(dir, a.reps, a.killed)?);
    } else {
        let root = a.data_dir.clone().unwrap_or_else(|| {
            std::env::temp_dir().join(format!("strata-bench-startup-{}", std::process::id()))
        });
        for &n in &a.segments {
            let dir = root.join(format!("segments-{n}"));
            build(&dir, n, a)?;
            results.push(measure(&dir, a.reps, a.killed)?);
        }
        if a.data_dir.is_none() {
            let _ = std::fs::remove_dir_all(&root);
        }
    }
    Ok(json!({
        "label": "developer-hardware measurement; not a production capacity claim",
        "stratadb_version": env!("CARGO_PKG_VERSION"),
        "build": if cfg!(debug_assertions) { "debug" } else { "release" },
        "environment": {"os": std::env::consts::OS, "arch": std::env::consts::ARCH,
                        "cpus": std::thread::available_parallelism().map(|n| n.get()).unwrap_or(0)},
        "config": {"rows_per_segment": a.rows_per_segment, "tenants": a.tenants,
                   "wal_rows": a.wal_rows, "killed": a.killed, "reps": a.reps,
                   "cache_state": "warm (OS page cache not dropped)"},
        "databases": results,
    }))
}
