//! The system tables a query can read besides `system.query_log` (ADR-0067):
//! who may read them, their rows, and what `GET /api/v1/schema` says of them.
//!
//! A table shows what an HTTP endpoint shows, from the same source, and
//! needs the same permission. Rows that belong to a tenant are only read for
//! the tenant that asks.

use serde_json::{json, Value as J};
use stratadb_common::{Error, Result, TenantId};
use stratadb_query::systable::{self, int, millis, opt, Rows};
use stratadb_query::Table;
use stratadb_schema::Value;
use stratadb_storage::Snapshot;

use crate::auth::{Permission, Principal};
use crate::AppState;

/// The permission a table needs besides `query`: that of the endpoint with
/// the same numbers. `system.build_info` is as public as `/version`,
/// `system.columns` is documentation, and `system.parts` holds rows of the
/// caller's tenant alone.
fn permission(t: Table) -> Option<Permission> {
    match t {
        // GET /api/v1/admin/snapshots, /admin/workload and /metrics.
        Table::Snapshots | Table::WorkloadStats | Table::Metrics => Some(Permission::ClusterRead),
        Table::Logs | Table::QueryLog | Table::BuildInfo | Table::Parts | Table::Columns => None,
    }
}

/// The right to read one built table, checked when it is made.
pub(crate) struct Access {
    st: AppState,
    table: Table,
}

impl Access {
    /// `None` for tables that are stored. A missing permission is refused
    /// and audited exactly as the endpoint does it.
    pub(crate) fn of(st: &AppState, p: &Principal, table: Table) -> Result<Option<Access>> {
        if !table.is_built() {
            return Ok(None);
        }
        if let Some(perm) = permission(table) {
            crate::require(st, p, perm)?;
        }
        Ok(Some(Access {
            st: st.clone(),
            table,
        }))
    }

    /// The rows of `table` now, for `tenant`.
    pub(crate) fn snapshot(&self, tenant: &TenantId, table: Table) -> Result<Snapshot> {
        if table != self.table {
            return Err(Error::internal("system table read without a check"));
        }
        let st = &self.st;
        match table {
            Table::BuildInfo => systable::build_info(tenant),
            Table::Columns => systable::columns(tenant),
            Table::Parts => {
                let logs = st.engine.snapshot(tenant);
                let queries = st.query_log.as_ref().map(|q| q.engine().snapshot(tenant));
                let mut tables = vec![(Table::Logs, &logs)];
                tables.extend(queries.as_ref().map(|q| (Table::QueryLog, q)));
                systable::parts(tenant, &tables)
            }
            Table::Snapshots => Rows::snapshot(tenant, table, snapshots(st, tenant)),
            Table::WorkloadStats => Rows::snapshot(tenant, table, workload(&st.admission.stats())),
            Table::Metrics => Rows::snapshot(tenant, table, metrics(&crate::metrics_text(st))),
            Table::Logs | Table::QueryLog => Err(Error::internal("not a built table")),
        }
    }
}

/// A float cell; metrics and rates that are not finite have no value.
fn float(v: f64) -> Value {
    opt(Some(v).filter(|v| v.is_finite()))
}

fn count(v: usize) -> Value {
    int(v as u64)
}

/// `system.snapshots`: the open snapshots of both engines. Those of another
/// tenant show neither its name nor what holds them, since a query id is
/// text the tenant chose.
fn snapshots(st: &AppState, tenant: &TenantId) -> Vec<Vec<Value>> {
    let logs = (Table::Logs, st.engine.snapshots());
    let queries = st
        .query_log
        .as_ref()
        .map(|q| (Table::QueryLog, q.engine().snapshots()));
    let mut rows = Vec::new();
    for (table, report) in std::iter::once(logs).chain(queries) {
        for s in report.open {
            let own = s.tenant == tenant.as_str();
            rows.push(vec![
                table.name().into(),
                int(s.id),
                own.into(),
                opt(own.then_some(s.tenant)),
                opt(s.holder.filter(|_| own)),
                millis(s.created_unix_ms),
                int(s.age_ms),
                count(s.segments),
                count(s.obsolete_segments_pinned),
                int(s.obsolete_bytes_pinned),
            ]);
        }
    }
    rows
}

/// `system.workload_stats`: one row for each class.
fn workload(r: &crate::admission::WorkloadReport) -> Vec<Vec<Value>> {
    let row = |c: &crate::admission::ClassReport| {
        vec![
            c.class.into(),
            count(c.slots),
            count(c.configured_slots),
            count(c.running),
            count(c.queued),
            int(c.arrivals_total),
            int(c.admitted_total),
            int(c.rejected_queue_full_total),
            int(c.rejected_overloaded_total),
            int(c.queue_timeouts_total),
            int(c.cancelled_queued_total),
            int(c.demoted_total),
            float(c.arrival_rate),
            float(c.mean_service_ms),
            float(c.utilization),
            c.queue_wait_p99_ms.map_or(Value::Null, float),
            float(c.cpu_seconds_total),
            count(r.max_concurrent_queries),
            count(r.running),
            count(r.queued),
            count(r.queue_max),
            float(r.cpu_utilization),
            int(r.cpu_throttled_intervals_total),
            int(r.batch_adjustments_total),
            r.pressure_cpu_some_avg10.map_or(Value::Null, float),
            r.pressure_memory_full_avg10.map_or(Value::Null, float),
        ]
    };
    r.classes.iter().map(row).collect()
}

/// `system.metrics`: the samples of the text of `GET /api/v1/metrics`, so
/// that the two can never disagree.
fn metrics(text: &str) -> Vec<Vec<Value>> {
    text.lines()
        .filter(|l| !l.starts_with('#'))
        .filter_map(|l| {
            // A label value can hold blanks, the value of a sample cannot.
            let (series, value) = l.trim().rsplit_once(' ')?;
            let (name, labels) = match series.split_once('{') {
                Some((name, rest)) => (name, rest.strip_suffix('}')?),
                None => (series, ""),
            };
            Some(vec![name.into(), labels.into(), float(value.parse().ok()?)])
        })
        .collect()
}

/// The columns of a table for `GET /api/v1/schema`.
pub(crate) fn columns_json(t: Table) -> J {
    let col =
        |c: &systable::Column| json!({"name": c.name, "type": c.ty.name(), "description": c.doc});
    t.columns().iter().map(col).collect()
}

/// The built tables for `GET /api/v1/schema`; `enabled` says whether `p`
/// may read one, `requires` what it needs for that.
pub(crate) fn schema_json(p: &Principal) -> Vec<J> {
    Table::ALL
        .into_iter()
        .filter(|t| t.is_built())
        .map(|t| {
            let perm = permission(t);
            let mut o = json!({
                "name": t.name(),
                "enabled": perm.is_none_or(|perm| p.permissions.contains(&perm)),
                "description": t.doc(),
                "columns": columns_json(t),
            });
            if let Some(perm) = perm {
                o["requires"] = json!(perm.as_str());
            }
            o
        })
        .collect()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn samples_are_split_into_name_labels_and_value() {
        let text = "# HELP a_total Text with a } and 1\n# TYPE a_total counter\na_total 12\n\
                    b{class=\"normal\"} 0.5\nc_bucket{le=\"+Inf\",device=\"a b\"} 3\n\
                    d{x=\"{}\"} NaN\n\nnot a sample\n";
        let s = |v: &str| Value::from(v);
        assert_eq!(
            metrics(text),
            vec![
                vec![s("a_total"), s(""), Value::Float(12.0)],
                vec![s("b"), s("class=\"normal\""), Value::Float(0.5)],
                vec![
                    s("c_bucket"),
                    s("le=\"+Inf\",device=\"a b\""),
                    Value::Float(3.0)
                ],
                vec![s("d"), s("x=\"{}\""), Value::Null],
            ]
        );
    }
}
