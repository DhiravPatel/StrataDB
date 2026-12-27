//! Canonical StrataDB event model (spec §2.2, §6).
//!
//! * [`Value`] — typed attribute values; attributes are *not* stringly typed.
//! * [`Event`] — the canonical log event.
//! * [`codec`] — versioned binary encoding used by the WAL and segments.
//! * [`validate`] — ingestion limits and validation rules.
//! * [`json`] — mapping from JSON/NDJSON payloads to canonical events.
//! * [`budget`] — memory the mappings take, granted before it is taken.
//! * [`record`] — events from typed columns and JSON text (Parquet import).

pub mod budget;
pub mod codec;
pub mod column;
pub mod columnar;
pub mod event;
pub mod json;
pub mod otlp;
pub mod otlp_proto;
pub mod record;
#[cfg(test)]
mod reference;
mod tape;
pub mod text;
pub mod validate;
pub mod value;

pub use event::{Event, Severity, EVENT_SCHEMA_VERSION};
pub use validate::Limits;
pub use value::Value;
