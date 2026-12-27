//! A parsed payload as one flat list of nodes in document order.
//!
//! The ingest mappings ([`crate::json`], [`crate::otlp`]) read a payload once
//! and copy what they keep into an event. A [`serde_json::Value`] is the wrong
//! shape for that: it allocates every key, every string and a B-tree per
//! object, only to be cloned and dropped. A tape allocates one vector; strings
//! stay slices of the payload unless they contain escapes.
//!
//! What parses, and with which error, is decided by `serde_json`'s
//! deserializer, exactly as for a `serde_json::Value`, with one exception: if
//! a dependency enables serde_json's `raw_value` feature (axum does), a `Value`
//! replaces `{"$serde_json::private::RawValue": "<json>"}` by the JSON in the
//! string, outside the parser's depth limit. Here that is an object like any
//! other. Repeated object keys are kept, so readers must let the last one win
//! as `serde_json::Map` does.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt;
use std::rc::Rc;

use serde::de::{DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor};

use crate::budget::{Meter, Refused};
use crate::value::Value;

#[derive(Debug, PartialEq)]
pub(crate) enum Node<'a> {
    Null,
    Bool(bool),
    Int(i64),
    /// Only integers beyond `i64::MAX`.
    UInt(u64),
    Float(f64),
    Str(Cow<'a, str>),
    /// Raw bytes; JSON has none, OTLP protobuf does.
    Bytes(&'a [u8]),
    /// The next `n` nodes are the items, with everything nested in them.
    Array(usize),
    /// The next `n` nodes are key ([`Node::Str`]), value, key, value, ...
    Object(usize),
}

impl Node<'_> {
    pub(crate) fn uint(u: u64) -> Self {
        i64::try_from(u).map_or(Node::UInt(u), Node::Int)
    }
}

/// What a node takes, with its place in a list of positions.
const NODE: usize = std::mem::size_of::<Node<'_>>() + std::mem::size_of::<usize>();

/// Values are addressed by the position of their first node.
#[derive(Debug)]
pub(crate) struct Tape<'a> {
    nodes: Vec<Node<'a>>,
    /// Counts the nodes here, and what is made of them in the mappings.
    pub(crate) meter: Rc<Meter<'a>>,
}

impl Default for Tape<'_> {
    fn default() -> Self {
        Self::new(&Rc::new(Meter::unlimited()))
    }
}

impl Drop for Tape<'_> {
    fn drop(&mut self) {
        self.meter.sub(self.nodes.capacity() * NODE);
    }
}

impl<'a> Tape<'a> {
    pub(crate) fn new(meter: &Rc<Meter<'a>>) -> Self {
        Self {
            nodes: Vec::new(),
            meter: Rc::clone(meter),
        }
    }

    /// Room for at least `more` nodes, counted before it is allocated.
    #[cold]
    fn grow(&mut self, more: usize) -> Result<(), Refused> {
        let more = more.max(self.nodes.capacity()).max(64);
        self.meter.add(more * NODE)?;
        self.nodes.reserve_exact(more);
        Ok(())
    }

    /// Replace the contents by the document in `json`.
    pub(crate) fn read_str(&mut self, json: &'a str) -> serde_json::Result<()> {
        self.read(&mut serde_json::Deserializer::from_str(json))
    }

    /// [`Tape::read_str`] for text not known to be UTF-8.
    pub(crate) fn read_slice(&mut self, json: &'a [u8]) -> serde_json::Result<()> {
        self.read(&mut serde_json::Deserializer::from_slice(json))
    }

    fn read<R: serde_json::de::Read<'a>>(
        &mut self,
        de: &mut serde_json::Deserializer<R>,
    ) -> serde_json::Result<()> {
        self.nodes.clear();
        self.append_from(de)
    }

    /// Append the document in `json`.
    pub(crate) fn append_str(&mut self, json: &'a str) -> serde_json::Result<()> {
        self.append_from(&mut serde_json::Deserializer::from_str(json))
    }

    fn append_from<R: serde_json::de::Read<'a>>(
        &mut self,
        de: &mut serde_json::Deserializer<R>,
    ) -> serde_json::Result<()> {
        Append(self).deserialize(&mut *de)?;
        de.end()
    }

    /// Append an already parsed value.
    pub(crate) fn push_json(&mut self, v: &'a serde_json::Value) -> Result<(), Refused> {
        use serde_json::Value as J;
        match v {
            J::Null => self.push(Node::Null),
            J::Bool(b) => self.push(Node::Bool(*b)),
            J::Number(n) => self.push(match (n.as_i64(), n.as_u64()) {
                (Some(i), _) => Node::Int(i),
                (None, Some(u)) => Node::UInt(u),
                (None, None) => n.as_f64().map_or(Node::Null, Node::Float),
            }),
            J::String(s) => self.push(Node::Str(Cow::Borrowed(s))),
            J::Array(a) => {
                let at = self.open()?;
                a.iter().try_for_each(|x| self.push_json(x))?;
                self.close_array(at);
                Ok(())
            }
            J::Object(o) => {
                let at = self.open()?;
                for (k, x) in o {
                    self.push(Node::Str(Cow::Borrowed(k)))?;
                    self.push_json(x)?;
                }
                self.close_object(at);
                Ok(())
            }
        }
    }

    #[inline]
    pub(crate) fn push(&mut self, n: Node<'a>) -> Result<(), Refused> {
        if self.nodes.len() == self.nodes.capacity() {
            self.grow(1)?;
        }
        self.nodes.push(n);
        Ok(())
    }

    #[inline]
    pub(crate) fn push_str(&mut self, s: &'a str) -> Result<(), Refused> {
        self.push(Node::Str(Cow::Borrowed(s)))
    }

    /// Start a container; what is pushed until `close_*` belongs to it.
    pub(crate) fn open(&mut self) -> Result<usize, Refused> {
        self.push(Node::Null)?;
        Ok(self.nodes.len() - 1)
    }

    pub(crate) fn close_array(&mut self, at: usize) {
        self.nodes[at] = Node::Array(self.nodes.len() - at - 1);
    }

    pub(crate) fn close_object(&mut self, at: usize) {
        self.nodes[at] = Node::Object(self.nodes.len() - at - 1);
    }

    pub(crate) fn len(&self) -> usize {
        self.nodes.len()
    }

    /// Drop all but the first `len` nodes.
    pub(crate) fn truncate(&mut self, len: usize) {
        self.nodes.truncate(len);
    }

    /// Drop what was pushed since the container at `at` was opened.
    pub(crate) fn clear_open(&mut self, at: usize) {
        self.nodes.truncate(at + 1);
    }

    /// Move all nodes of `other` to the end of this tape.
    pub(crate) fn append(&mut self, other: &mut Self) -> Result<(), Refused> {
        let more = other.nodes.len();
        if self.nodes.capacity() - self.nodes.len() < more {
            self.grow(more)?;
        }
        self.nodes.append(&mut other.nodes);
        Ok(())
    }

    pub(crate) fn node(&self, at: usize) -> &Node<'a> {
        &self.nodes[at]
    }

    /// Position after the value at `at`.
    pub(crate) fn after(&self, at: usize) -> usize {
        match self.nodes[at] {
            Node::Array(n) | Node::Object(n) => at + 1 + n,
            _ => at + 1,
        }
    }

    /// Items of the array at `at`; nothing for any other node.
    pub(crate) fn items(&self, at: usize) -> impl Iterator<Item = usize> + use<'_, 'a> {
        let end = match self.nodes[at] {
            Node::Array(n) => at + 1 + n,
            _ => at + 1,
        };
        let mut next = at + 1;
        std::iter::from_fn(move || {
            (next < end).then(|| {
                let item = next;
                next = self.after(item);
                item
            })
        })
    }

    /// Entries of the object at `at` as key and position of the value;
    /// nothing for any other node. The key is at the position before.
    pub(crate) fn entries(&self, at: usize) -> impl Iterator<Item = (&str, usize)> + use<'_, 'a> {
        let end = match self.nodes[at] {
            Node::Object(n) => at + 1 + n,
            _ => at + 1,
        };
        let mut next = at + 1;
        std::iter::from_fn(move || {
            (next < end).then(|| {
                let v = next + 1;
                let k = self.str(next).unwrap_or_default();
                next = self.after(v);
                (k, v)
            })
        })
    }

    /// Value of `key` in the object at `at`.
    pub(crate) fn get(&self, at: usize, key: &str) -> Option<usize> {
        self.entries(at)
            .filter(|(k, _)| *k == key)
            .last()
            .map(|e| e.1)
    }

    pub(crate) fn str(&self, at: usize) -> Option<&str> {
        match &self.nodes[at] {
            Node::Str(s) => Some(s),
            _ => None,
        }
    }

    /// Append the value at `at` as `serde_json::Value` prints it: without
    /// spaces, the keys of an object sorted, a repeated key once with its last
    /// value.
    pub(crate) fn write_json(&self, at: usize, out: &mut Vec<u8>) {
        // Writing into a vector does not fail.
        fn scalar(out: &mut Vec<u8>, v: &(impl serde::Serialize + ?Sized)) {
            let _ = serde_json::to_writer(out, v);
        }
        match self.node(at) {
            Node::Null => scalar(out, &()),
            Node::Bool(b) => scalar(out, b),
            Node::Int(i) => scalar(out, i),
            Node::UInt(u) => scalar(out, u),
            Node::Float(f) => scalar(out, f),
            Node::Str(s) => scalar(out, &**s),
            Node::Bytes(b) => scalar(out, b),
            Node::Array(_) => {
                out.push(b'[');
                for (i, item) in self.items(at).enumerate() {
                    if i > 0 {
                        out.push(b',');
                    }
                    self.write_json(item, out);
                }
                out.push(b']');
            }
            Node::Object(_) => {
                out.push(b'{');
                let entries: BTreeMap<&str, usize> = self.entries(at).collect();
                for (i, (k, v)) in entries.into_iter().enumerate() {
                    if i > 0 {
                        out.push(b',');
                    }
                    scalar(out, k);
                    out.push(b':');
                    self.write_json(v, out);
                }
                out.push(b'}');
            }
        }
    }

    /// Move the string at `at` out, leaving an empty one.
    pub(crate) fn take_str(&mut self, at: usize) -> Option<String> {
        match &mut self.nodes[at] {
            Node::Str(s) => Some(std::mem::take(s).into_owned()),
            _ => None,
        }
    }
}

/// Collects the entries of a map; the last value of a repeated key wins.
///
/// Inserting n keys into a `BTreeMap` takes up to n²/2 comparisons, most when
/// they come sorted. For more than a few keys it is cheaper to build the map
/// from a list, which sorts first.
pub(crate) enum MapBuilder {
    Small(BTreeMap<String, Value>),
    Large(Vec<(String, Value)>),
}

impl MapBuilder {
    /// `n` is about the number of entries to expect.
    pub(crate) fn new(n: usize) -> Self {
        if n <= 8 {
            MapBuilder::Small(BTreeMap::new())
        } else {
            MapBuilder::Large(Vec::with_capacity(n.min(64)))
        }
    }

    pub(crate) fn insert(&mut self, k: String, v: Value) {
        match self {
            MapBuilder::Small(m) => {
                m.insert(k, v);
            }
            MapBuilder::Large(l) => l.push((k, v)),
        }
    }

    pub(crate) fn finish(self) -> BTreeMap<String, Value> {
        match self {
            MapBuilder::Small(m) => m,
            MapBuilder::Large(l) => l.into_iter().collect(),
        }
    }
}

/// Appends the next value of a deserializer to a tape.
struct Append<'t, 'a>(&'t mut Tape<'a>);

/// Ends the parse; the caller takes the reason from the meter.
fn no_memory<E: serde::de::Error>(_: Refused) -> E {
    E::custom("no memory for mapping the payload")
}

impl<'de> DeserializeSeed<'de> for Append<'_, 'de> {
    type Value = ();
    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<(), D::Error> {
        d.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Append<'_, 'de> {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("any valid JSON value")
    }
    fn visit_unit<E: serde::de::Error>(self) -> Result<(), E> {
        self.0.push(Node::Null).map_err(no_memory)
    }
    fn visit_bool<E: serde::de::Error>(self, v: bool) -> Result<(), E> {
        self.0.push(Node::Bool(v)).map_err(no_memory)
    }
    fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<(), E> {
        self.0.push(Node::Int(v)).map_err(no_memory)
    }
    fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<(), E> {
        self.0.push(Node::uint(v)).map_err(no_memory)
    }
    fn visit_f64<E: serde::de::Error>(self, v: f64) -> Result<(), E> {
        self.0.push(Node::Float(v)).map_err(no_memory)
    }
    fn visit_borrowed_str<E: serde::de::Error>(self, v: &'de str) -> Result<(), E> {
        self.0.push_str(v).map_err(no_memory)
    }
    fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<(), E> {
        self.0
            .push(Node::Str(Cow::Owned(v.to_owned())))
            .map_err(no_memory)
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut a: A) -> Result<(), A::Error> {
        let at = self.0.open().map_err(no_memory)?;
        while a.next_element_seed(Append(self.0))?.is_some() {}
        self.0.close_array(at);
        Ok(())
    }
    fn visit_map<A: MapAccess<'de>>(self, mut a: A) -> Result<(), A::Error> {
        let at = self.0.open().map_err(no_memory)?;
        while a.next_key_seed(Append(self.0))?.is_some() {
            a.next_value_seed(Append(self.0))?;
        }
        self.0.close_object(at);
        Ok(())
    }
}
