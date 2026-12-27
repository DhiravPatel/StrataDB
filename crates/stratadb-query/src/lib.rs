//! StrataDB query engine (spec §13, epic E; ADR-0006).
//!
//! `parse` → [`plan::Plan`] (validation, projection, pruning) → [`exec::execute`]
//! over a tenant-scoped [`stratadb_storage::Snapshot`]. The language reference
//! is in `docs/query-language/`.

mod args;
pub mod ast;
pub mod diag;
mod distinct;
pub mod estimate;
pub mod eval;
pub mod exec;
mod expr_index;
pub mod fingerprint;
mod groups;
mod having;
mod kernels;
pub mod lexer;
pub mod page;
pub mod parser;
pub mod partial_cache;
pub mod plan;
pub mod pool;
mod quantile;
pub mod result_cache;
mod sort;
pub mod systable;
mod topk;
mod values;
mod vector;

pub use ast::Table;
pub use distinct::{EXACT_MAX as APPROX_DISTINCT_EXACT_MAX, RSE as APPROX_DISTINCT_RSE};
pub use eval::Datum;
pub use exec::{
    execute, execute_page, execute_page_prepared, execute_prepared, parse, Catalog, Estimate,
    HashTableStats, Page, PageRequest, Parsed, Prepared, QueryOptions, QueryOutput, QueryStats,
    StreamSink, STREAM_BLOCK_ROWS, TARGET_MS_PER_WORKER,
};
pub use fingerprint::{fingerprint, identify, Fingerprint, PlanKey};
pub use partial_cache::PartialCache;
pub use pool::{
    configure_scan_pool, scan_pool, tenant_key, ClassUsage, PoolStats, Step, Tag, Task,
};
pub use quantile::{
    ALPHA as APPROX_QUANTILE_ALPHA, EXACT_MAX as APPROX_QUANTILE_EXACT_MAX,
    MAX_BINS as APPROX_QUANTILE_MAX_BINS,
};
pub use result_cache::ResultCache;
pub use topk::{capacity as approx_top_k_capacity, kept as approx_top_k_kept};
