//! Events from named columns, some of which hold JSON text: the rows of a
//! columnar file (Parquet import). They go through the mapping of [`crate::json`]
//! without a `serde_json::Value` in between.

use std::borrow::Cow;

use stratadb_common::{Result, TenantId};

use crate::budget::Refused;
use crate::event::Event;
use crate::json::event_at;
use crate::tape::{Node, Tape};
use crate::validate::Limits;

/// The value of a [`Record`] field.
#[derive(Debug)]
pub enum Field<'a> {
    Null,
    Bool(bool),
    Int(i64),
    UInt(u64),
    /// Not finite: null, as in JSON.
    Float(f64),
    Text(Cow<'a, str>),
    /// A JSON document, whose value the field has.
    Json(&'a str),
    List(Vec<Field<'a>>),
    Object(Vec<(Cow<'a, str>, Field<'a>)>),
}

/// The fields of one event in the shape of the JSON ingest format
/// (docs/api/ingestion.md). The last value of a repeated field counts.
#[derive(Debug)]
pub struct Record<'a> {
    /// One object, open until it is read.
    tape: Tape<'a>,
}

impl Default for Record<'_> {
    fn default() -> Self {
        Self::new()
    }
}

/// A tape without a budget is never refused memory.
fn granted<T: Default>(r: std::result::Result<T, Refused>) -> T {
    r.unwrap_or_default()
}

impl<'a> Record<'a> {
    pub fn new() -> Self {
        let mut tape = Tape::default();
        granted(tape.open());
        Self { tape }
    }

    /// Add a field. Fails, without adding it, for a [`Field::Json`] that is not
    /// one.
    pub fn push(
        &mut self,
        name: impl Into<Cow<'a, str>>,
        value: Field<'a>,
    ) -> serde_json::Result<()> {
        let before = self.tape.len();
        granted(self.tape.push(Node::Str(name.into())));
        self.value(value)
            .inspect_err(|_| self.tape.truncate(before))
    }

    fn value(&mut self, v: Field<'a>) -> serde_json::Result<()> {
        let t = &mut self.tape;
        let node = match v {
            Field::Null => Node::Null,
            Field::Bool(b) => Node::Bool(b),
            Field::Int(i) => Node::Int(i),
            Field::UInt(u) => Node::uint(u),
            Field::Float(f) if f.is_finite() => Node::Float(f),
            Field::Float(_) => Node::Null,
            Field::Text(s) => Node::Str(s),
            Field::Json(s) => return t.append_str(s),
            Field::List(items) => {
                let at = granted(t.open());
                for x in items {
                    self.value(x)?;
                }
                self.tape.close_array(at);
                return Ok(());
            }
            Field::Object(entries) => {
                let at = granted(t.open());
                for (k, x) in entries {
                    granted(self.tape.push(Node::Str(k)));
                    self.value(x)?;
                }
                self.tape.close_object(at);
                return Ok(());
            }
        };
        granted(t.push(node));
        Ok(())
    }

    /// The record as compact JSON with sorted keys, exactly as its
    /// `serde_json::Value` prints: it identifies the content of an import.
    pub fn to_json(&mut self) -> Vec<u8> {
        self.tape.close_object(0);
        let mut out = Vec::new();
        self.tape.write_json(0, &mut out);
        out
    }

    /// Map the record to an event and validate it, like
    /// [`crate::json::event_from_json`] for its `serde_json::Value`.
    pub fn into_event(
        mut self,
        tenant: &TenantId,
        ingest_time: i64,
        lim: &Limits,
    ) -> Result<Event> {
        self.tape.close_object(0);
        event_at(&mut self.tape, 0, tenant, ingest_time, lim)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json::event_from_json;
    use serde_json::{json, Value as J};

    #[test]
    fn a_record_maps_like_its_json() {
        let doc = r#"{"b":1,"a":[1.0,-0.0,1e300,18446744073709551615,"\u00e9\n"],"b":{"z":null}}"#;
        let mut r = Record::new();
        r.push("service", Field::Text("api".into())).unwrap();
        r.push("service", Field::Text("web".into())).unwrap();
        r.push("attributes", Field::Json(doc)).unwrap();
        r.push("nan", Field::Float(f64::NAN)).unwrap();
        r.push("big", Field::UInt(u64::MAX)).unwrap();
        r.push("small", Field::UInt(7)).unwrap();
        let list = Field::List(vec![Field::Null, Field::Bool(true)]);
        let entries = vec![("k".into(), Field::Int(-1)), ("k".into(), Field::Int(2))];
        r.push("nested", Field::List(vec![list, Field::Object(entries)]))
            .unwrap();
        // A field that is refused leaves nothing behind.
        let bad = Field::List(vec![Field::Int(1), Field::Json("{\"a\":")]);
        assert!(r.push("bad", bad).is_err());
        assert!(r.push("bad", Field::Json("1 2")).is_err());

        let doc: J = serde_json::from_str(doc).unwrap();
        let v = json!({"service": "web", "attributes": doc, "nan": null, "big": u64::MAX,
                       "small": 7, "nested": [[null, true], {"k": 2}]});
        assert_eq!(String::from_utf8(r.to_json()).unwrap(), v.to_string());
        let (t, lim) = (TenantId::new("t").unwrap(), Limits::default());
        let want = event_from_json(&v, &t, 5, &lim).unwrap();
        assert_eq!(r.into_event(&t, 5, &lim).unwrap(), want);
    }
}
