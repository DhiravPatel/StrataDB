//! One line of the audit log and its place in the hash chain
//! (docs/storage-format/audit-log-v2.md).

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use stratadb_common::{time, Error, Result};

use super::Entry;

/// `prev` of the first record ever.
const GENESIS: &str = "genesis";
/// Longest line, with its newline. Readers hold one line in memory.
pub(super) const MAX_LINE: usize = 1 << 20;

pub(super) fn sha256_hex(b: &[u8]) -> String {
    Sha256::digest(b)
        .iter()
        .map(|x| format!("{x:02x}"))
        .collect()
}

fn to_bytes(record: &Value) -> Result<Vec<u8>> {
    serde_json::to_vec(record).map_err(|e| Error::internal(e.to_string()))
}

/// A stored line whose record matches its hash.
#[derive(Debug, Clone)]
pub(super) struct Line {
    pub hash: String,
    pub record: Value,
}

impl Line {
    /// `raw` may end with its newline.
    pub fn parse(raw: &[u8]) -> Result<Self, &'static str> {
        let mut v: Value = serde_json::from_slice(raw).map_err(|_| "not JSON")?;
        let record = v
            .get_mut("record")
            .map(Value::take)
            .ok_or("no audit record")?;
        let bytes = to_bytes(&record).map_err(|_| "no audit record")?;
        let hash = sha256_hex(&bytes);
        if v["hash"].as_str() != Some(hash.as_str()) {
            return Err("record hash mismatch (record altered)");
        }
        // The hash covers what was parsed. Text the parser drops (a repeated
        // key, a field beside `record`) would show in the line, unhashed.
        let as_written = raw
            .strip_suffix(b"\n")
            .unwrap_or(raw)
            .strip_prefix(format!("{{\"hash\":\"{hash}\",\"record\":").as_bytes())
            .and_then(|rest| rest.strip_suffix(b"}"));
        if as_written != Some(bytes.as_slice()) {
            return Err("text that the hash does not cover (line altered)");
        }
        Ok(Self { hash, record })
    }

    pub fn event(&self) -> &str {
        self.record["event"].as_str().unwrap_or_default()
    }

    pub fn ts_ns(&self) -> Option<i64> {
        time::parse_rfc3339(self.record["ts"].as_str()?).ok()
    }

    fn seq(&self) -> Option<u64> {
        self.record["seq"].as_u64()
    }
}

/// A place between two records: the hash before it and the number of the
/// record after it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Position {
    pub prev: String,
    pub seq: u64,
}

impl Position {
    pub fn start() -> Self {
        Self {
            prev: GENESIS.to_owned(),
            seq: 0,
        }
    }

    /// Where `line` says it is.
    pub fn before(line: &Line) -> Result<Self, &'static str> {
        let prev = line.record["prev"].as_str().ok_or("no previous hash")?;
        let seq = line.seq().ok_or("no sequence number")?;
        if (seq == 0) != (prev == GENESIS) {
            return Err("chain broken (previous record missing or altered)");
        }
        Ok(Self {
            prev: prev.to_owned(),
            seq,
        })
    }

    pub fn after(line: &Line) -> Result<Self, &'static str> {
        let seq = line.seq().and_then(|s| s.checked_add(1));
        Ok(Self {
            prev: line.hash.clone(),
            seq: seq.ok_or("no sequence number")?,
        })
    }

    /// Move past `line`, which must belong here.
    pub fn follow(&mut self, line: &Line) -> Result<(), &'static str> {
        if line.record["prev"].as_str() != Some(self.prev.as_str()) {
            return Err("chain broken (previous record missing or altered)");
        }
        if line.seq() != Some(self.seq) {
            return Err("sequence gap");
        }
        *self = Self::after(line)?;
        Ok(())
    }

    /// Append the line of `e` to `out` and move past it.
    pub fn write(&mut self, e: &Entry, out: &mut Vec<u8>) -> Result<()> {
        let record = json!({
            "seq": self.seq,
            "ts": time::format_rfc3339(e.at_ns),
            "event": e.event,
            "token_id": e.actor.as_ref().map(|a| &a.0),
            "tenant": e.actor.as_ref().map(|a| &a.1),
            "details": e.details,
            "prev": self.prev,
        });
        let hash = sha256_hex(&to_bytes(&record)?);
        let start = out.len();
        serde_json::to_writer(&mut *out, &json!({"hash": hash, "record": record}))
            .map_err(|e| Error::internal(e.to_string()))?;
        out.push(b'\n');
        let len = out.len() - start;
        if len > MAX_LINE {
            return Err(Error::internal(format!("audit record of {len} bytes")));
        }
        *self = Self {
            prev: hash,
            seq: self.seq + 1,
        };
        Ok(())
    }
}
