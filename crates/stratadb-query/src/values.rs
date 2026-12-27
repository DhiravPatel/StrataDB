//! Values held once each: the state behind `count(DISTINCT x)` (ADR-0064) and
//! the value table of `approx_top_k(x, k)` (ADR-0065).
//!
//! - **Equality** ([`Key`]): two values are one when they have the same type
//!   and compare equal, and numbers are one when they denote the same number:
//!   `5`, `5u` and `5.0` are one value, `-0.0` is `0`. Integers and floats
//!   compare exactly, with no rounding, so the relation is transitive. Null,
//!   missing, NaN, lists and maps are no values (as in
//!   `approx_count_distinct`).
//! - **Real values:** a hash only finds the candidates; the value's own bytes
//!   decide. A hash collision never merges two values.
//! - **Hashing:** aHash with a seed drawn once per process: values cannot be
//!   crafted to collide, and states built by different workers or taken from
//!   the partial cache hash alike. No result depends on the seed.
//! - **Memory:** every allocation is announced to the caller before it is
//!   made ([`Room`]), and `heap_bytes` is what is held.

use std::cmp::Ordering;
use std::hash::{BuildHasher, Hasher};
use std::sync::OnceLock;

use hashbrown::HashTable;
use stratadb_common::codec::{Decoder, Encoder};
use stratadb_common::{Error, Result};
use stratadb_schema::Value;

use crate::args::ArgRef;

/// Asked before a state allocates: `n` is what the insert or merge has grown the
/// state by so far plus what it is about to allocate, so the last answer covers
/// everything. An error (the query's memory limit) stops an insert with the
/// state unchanged.
pub(crate) type Room<'r> = dyn FnMut(usize) -> Result<()> + 'r;

/// A countable value in canonical form: one form per value.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Key<'a> {
    Bool(bool),
    /// Every number that is an integer in the `i64` range.
    Int(i64),
    /// Integers above it.
    UInt(u64),
    /// Every other number (never NaN).
    Float(f64),
    Time(i64),
    Str(&'a str),
    Bytes(&'a [u8]),
}

#[cfg(test)]
thread_local! {
    /// Values hashed by this thread.
    pub(crate) static HASHED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn seed() -> &'static ahash::RandomState {
    static SEED: OnceLock<ahash::RandomState> = OnceLock::new();
    SEED.get_or_init(ahash::RandomState::new)
}

/// The tag of strings; that of bytes, the last one, follows.
const STR: u8 = 5;

impl<'a> Key<'a> {
    /// `None` for values that are not counted: null, NaN, lists and maps.
    pub(crate) fn of(v: &'a Value) -> Option<Key<'a>> {
        Some(match v {
            Value::Null | Value::List(_) | Value::Map(_) => return None,
            Value::Bool(b) => Key::Bool(*b),
            Value::Int(i) => Key::Int(*i),
            Value::UInt(u) => i64::try_from(*u).map_or(Key::UInt(*u), Key::Int),
            Value::Float(f) => return Key::float(*f),
            Value::Timestamp(t) => Key::Time(*t),
            Value::String(s) => Key::Str(s),
            Value::Bytes(b) => Key::Bytes(b),
        })
    }

    pub(crate) fn of_arg(a: &'a ArgRef<'_>) -> Option<Key<'a>> {
        match a {
            ArgRef::Str(s) => Some(Key::Str(s)),
            other => other.value().and_then(Key::of),
        }
    }

    fn float(f: f64) -> Option<Key<'a>> {
        /// 2^63: the integers from `-TOP` up to (not including) `TOP` are the
        /// `i64`s, and those below `2 * TOP` the `u64`s.
        const TOP: f64 = 9_223_372_036_854_775_808.0;
        if f.is_nan() {
            return None;
        }
        Some(if f.trunc() != f {
            Key::Float(f)
        } else if (-TOP..TOP).contains(&f) {
            Key::Int(f as i64)
        } else if (TOP..2.0 * TOP).contains(&f) {
            Key::UInt(f as u64)
        } else {
            Key::Float(f)
        })
    }

    fn tag(self) -> u8 {
        match self {
            Key::Bool(_) => 0,
            Key::Int(_) => 1,
            Key::UInt(_) => 2,
            Key::Float(_) => 3,
            Key::Time(_) => 4,
            Key::Str(_) => STR,
            Key::Bytes(_) => STR + 1,
        }
    }

    /// `f` of the value's bytes: with the tag, equal bytes ⇔ equal keys.
    #[inline]
    fn with_bytes<R>(self, f: impl FnOnce(&[u8]) -> R) -> R {
        match self {
            Key::Bool(b) => f(&[u8::from(b)]),
            Key::Int(i) | Key::Time(i) => f(&i.to_le_bytes()),
            Key::UInt(u) => f(&u.to_le_bytes()),
            Key::Float(x) => f(&x.to_bits().to_le_bytes()),
            Key::Str(s) => f(s.as_bytes()),
            Key::Bytes(b) => f(b),
        }
    }

    /// The key of `tag` and the bytes [`Key::with_bytes`] gave.
    fn from_bytes(tag: u8, b: &'a [u8]) -> Key<'a> {
        let word = || {
            let mut w = [0u8; 8];
            w.iter_mut().zip(b).for_each(|(w, b)| *w = *b);
            u64::from_le_bytes(w)
        };
        match tag {
            0 => Key::Bool(b != [0]),
            1 => Key::Int(word() as i64),
            2 => Key::UInt(word()),
            3 => Key::Float(f64::from_bits(word())),
            4 => Key::Time(word() as i64),
            // Taken from a `&str`, so this is UTF-8.
            STR => std::str::from_utf8(b).map_or(Key::Bytes(b), Key::Str),
            _ => Key::Bytes(b),
        }
    }

    #[inline]
    pub(crate) fn hash(self) -> u64 {
        #[cfg(test)]
        HASHED.with(|n| n.set(n.get() + 1));
        self.with_bytes(|b| hash_parts(self.tag(), b))
    }

    pub(crate) fn to_value(self) -> Value {
        match self {
            Key::Bool(b) => Value::Bool(b),
            Key::Int(i) => Value::Int(i),
            Key::UInt(u) => Value::UInt(u),
            Key::Float(f) => Value::Float(f),
            Key::Time(t) => Value::Timestamp(t),
            Key::Str(s) => Value::String(s.to_owned()),
            Key::Bytes(b) => Value::Bytes(b.to_vec()),
        }
    }

    /// `ORDER BY`'s order ([`crate::eval::sort_cmp`]).
    pub(crate) fn order(self, other: Key<'_>) -> Ordering {
        use Key::*;
        let int_float = |i: i128, f: f64| {
            // Never NaN: always comparable.
            crate::eval::int_float_cmp(i, f).unwrap_or(Ordering::Equal)
        };
        match (self, other) {
            (Bool(a), Bool(b)) => a.cmp(&b),
            (Int(a), Int(b)) | (Time(a), Time(b)) => a.cmp(&b),
            (UInt(a), UInt(b)) => a.cmp(&b),
            (Int(_), UInt(_)) => Ordering::Less,
            (UInt(_), Int(_)) => Ordering::Greater,
            (Float(a), Float(b)) => a.total_cmp(&b),
            (Int(a), Float(b)) => int_float(a.into(), b),
            (UInt(a), Float(b)) => int_float(a.into(), b),
            (Float(a), Int(b)) => int_float(b.into(), a).reverse(),
            (Float(a), UInt(b)) => int_float(b.into(), a).reverse(),
            (Str(a), Str(b)) => a.cmp(b),
            (Bytes(a), Bytes(b)) => a.cmp(b),
            // Bool < number < timestamp < string < bytes, as the tags.
            _ => self.tag().cmp(&other.tag()),
        }
    }
}

#[inline]
fn hash_parts(tag: u8, bytes: &[u8]) -> u64 {
    let mut h = seed().build_hasher();
    h.write_u8(tag);
    match <[u8; 8]>::try_from(bytes) {
        Ok(word) => h.write_u64(u64::from_le_bytes(word)),
        Err(_) => h.write(bytes),
    }
    h.finish()
}

/// [`Key::order`] of two entries of a [`ValueTable`] ([`ValueTable::entry`]).
/// Strings are ordered as their bytes, without checking that they are UTF-8.
pub(crate) fn entry_order(a: &[u8], b: &[u8]) -> Ordering {
    let (Some((s, x)), Some((t, y))) = (a.split_first(), b.split_first()) else {
        return a.cmp(b); // no entry is empty
    };
    if s == t && *s >= STR {
        return x.cmp(y);
    }
    Key::from_bytes(*s, x).order(Key::from_bytes(*t, y))
}

/// The capacity to give `v` for `add` more elements (doubling), when it has
/// no room for them.
fn grown_capacity<T>(v: &Vec<T>, add: usize) -> Option<usize> {
    let need = v.len() + add;
    (need > v.capacity()).then(|| need.max(v.capacity().saturating_mul(2)).max(4))
}

/// Upper bound of the bytes a hash table of `capacity` elements allocates
/// when it grows: the next power of two of buckets, a control byte each, and
/// the trailing control group with its padding.
fn regrown_bytes(capacity: usize, element: usize) -> usize {
    let buckets = ((capacity + 1).saturating_mul(8) / 7 + 1)
        .next_power_of_two()
        .max(4);
    buckets.saturating_mul(element + 1).saturating_add(32)
}

/// Half a hash and the entry it belongs to: growing the table needs no value.
#[derive(Debug, Clone, Copy)]
struct Slot {
    hash: u32,
    at: u32,
}

impl Slot {
    /// A full hash for the table: its bucket comes from the low bits, its
    /// control byte from the top ones.
    fn spread(hash: u32) -> u64 {
        u64::from(hash) * 0x1_0000_0001
    }
}

/// Different values, numbered in the order they came. Their bytes lie one
/// after the other in one buffer.
#[derive(Debug, Clone, Default)]
pub(crate) struct ValueTable {
    slots: HashTable<Slot>,
    /// Where each entry (its tag, then its bytes) ends in `bytes`.
    ends: Vec<usize>,
    bytes: Vec<u8>,
}

impl ValueTable {
    pub(crate) fn len(&self) -> usize {
        self.ends.len()
    }

    pub(crate) fn heap_bytes(&self) -> usize {
        self.slots.allocation_size()
            + self.ends.capacity() * std::mem::size_of::<usize>()
            + self.bytes.capacity()
    }

    /// Bytes of the values held (each with its tag).
    pub(crate) fn value_bytes(&self) -> usize {
        self.bytes.len()
    }

    fn span(&self, at: usize) -> std::ops::Range<usize> {
        let start = at.checked_sub(1).map_or(0, |p| self.ends[p]);
        start..self.ends[at]
    }

    pub(crate) fn key(&self, at: usize) -> Key<'_> {
        let e = self.entry(at);
        Key::from_bytes(e[0], &e[1..])
    }

    /// The tag and bytes of entry `at`.
    pub(crate) fn entry(&self, at: usize) -> &[u8] {
        &self.bytes[self.span(at)]
    }

    /// The entry of `key` (`hash` from [`Key::hash`]).
    #[inline]
    pub(crate) fn find(&self, key: Key<'_>, hash: u64) -> Option<usize> {
        let (tag, hash) = (key.tag(), hash as u32);
        key.with_bytes(|b| {
            self.slots
                .find(Slot::spread(hash), |s| {
                    s.hash == hash && {
                        let e = self.entry(s.at as usize);
                        e[0] == tag && &e[1..] == b
                    }
                })
                .map(|s| s.at as usize)
        })
    }

    /// Upper bound of the bytes that appending all of `o` allocates.
    pub(crate) fn merge_room(&self, o: &ValueTable) -> usize {
        // Doubling: the last buffer has less than twice the bytes needed, and
        // the one before it, held while it is copied, less than those.
        let doubled = |need: usize, held: usize, size: usize| match need > held {
            true => (3 * need + 4).saturating_mul(size),
            false => 0,
        };
        let n = self.len() + o.len();
        let slots = match n > self.slots.capacity() {
            true => 2 * regrown_bytes(n, std::mem::size_of::<Slot>()),
            false => 0,
        };
        let bytes = self.bytes.len() + o.bytes.len();
        doubled(bytes, self.bytes.capacity(), 1)
            + doubled(n, self.ends.capacity(), std::mem::size_of::<usize>())
            + slots
    }

    /// Entry `at` as [`ValueTable::take_entry`] reads it.
    pub(crate) fn put_entry(&self, e: &mut Encoder, at: usize) {
        e.put_bytes(self.entry(at));
    }

    /// Append an entry written by [`ValueTable::put_entry`]; `None` if it is
    /// held already.
    pub(crate) fn take_entry(
        &mut self,
        d: &mut Decoder<'_>,
        room: &mut Room<'_>,
    ) -> Result<Option<usize>> {
        let bad = || Error::corruption("held values", "not an entry");
        let e = d.get_bytes(d.remaining())?;
        let (tag, bytes) = e.split_first().ok_or_else(bad)?;
        let key = Key::from_bytes(*tag, bytes);
        let whole = *tag >= STR || bytes.len() == if *tag == 0 { 1 } else { 8 };
        if key.tag() != *tag || !whole {
            return Err(bad());
        }
        let hash = key.hash();
        if self.find(key, hash).is_some() {
            return Ok(None);
        }
        self.push(key, hash, room).map(Some)
    }

    /// Append `key`, which [`ValueTable::find`] did not find.
    pub(crate) fn push(&mut self, key: Key<'_>, hash: u64, room: &mut Room<'_>) -> Result<usize> {
        let at = u32::try_from(self.ends.len())
            .map_err(|_| Error::limit_exceeded("more than 4294967296 different values"))?;
        let len = 1 + key.with_bytes(<[u8]>::len);
        let bytes = grown_capacity(&self.bytes, len);
        let ends = grown_capacity(&self.ends, 1);
        let mut need = bytes.unwrap_or(0)
            + ends
                .unwrap_or(0)
                .saturating_mul(std::mem::size_of::<usize>());
        if self.slots.len() == self.slots.capacity() {
            need = need.saturating_add(regrown_bytes(
                self.slots.capacity(),
                std::mem::size_of::<Slot>(),
            ));
        }
        if need > 0 {
            room(need)?;
        }
        if let Some(c) = bytes {
            self.bytes.reserve_exact(c - self.bytes.len());
        }
        if let Some(c) = ends {
            self.ends.reserve_exact(c - self.ends.len());
        }
        self.bytes.push(key.tag());
        key.with_bytes(|b| self.bytes.extend_from_slice(b));
        self.ends.push(self.bytes.len());
        self.index(at, hash as u32);
        Ok(at as usize)
    }

    fn index(&mut self, at: u32, hash: u32) {
        self.slots
            .insert_unique(Slot::spread(hash), Slot { hash, at }, |s| {
                Slot::spread(s.hash)
            });
    }

    /// Keep only the entries `keep` (ascending), renumbered in that order.
    /// Allocates nothing and gives nothing back.
    pub(crate) fn retain(&mut self, keep: &[u32]) {
        let mut end = 0;
        for (n, &at) in keep.iter().enumerate() {
            let from = self.span(at as usize);
            let len = from.len();
            self.bytes.copy_within(from, end);
            end += len;
            // `n <= at`, so no later span starts from an overwritten end
            // other than its own new one.
            self.ends[n] = end;
        }
        self.bytes.truncate(end);
        self.ends.truncate(keep.len());
        self.slots.clear();
        for n in 0..keep.len() {
            let e = self.entry(n);
            let hash = hash_parts(e[0], &e[1..]) as u32;
            self.index(n as u32, hash);
        }
    }
}

/// `count(DISTINCT x)`: every different value, once.
#[derive(Debug, Clone, Default)]
pub(crate) struct DistinctSet {
    /// The integers: most ids and codes, in 9 bytes a slot.
    ints: HashTable<i64>,
    others: Option<Box<ValueTable>>,
}

impl DistinctSet {
    pub(crate) fn count(&self) -> u64 {
        (self.ints.len() + self.others.as_ref().map_or(0, |o| o.len())) as u64
    }

    pub(crate) fn heap_bytes(&self) -> usize {
        self.ints.allocation_size()
            + self
                .others
                .as_ref()
                .map_or(0, |o| std::mem::size_of::<ValueTable>() + o.heap_bytes())
    }

    /// Add `key` (`hash` from [`Key::hash`]); returns the heap growth.
    #[inline]
    pub(crate) fn insert(&mut self, key: Key<'_>, hash: u64, room: &mut Room<'_>) -> Result<usize> {
        if let Key::Int(i) = key {
            if self.ints.find(hash, |x| *x == i).is_some() {
                return Ok(0);
            }
            let before = self.ints.allocation_size();
            if self.ints.len() == self.ints.capacity() {
                room(regrown_bytes(
                    self.ints.capacity(),
                    std::mem::size_of::<i64>(),
                ))?;
            }
            self.ints.insert_unique(hash, i, |x| Key::Int(*x).hash());
            return Ok(self.ints.allocation_size() - before);
        }
        let Some(others) = &mut self.others else {
            // Asked for as one: what is asked for covers all that is held.
            let table = std::mem::size_of::<ValueTable>();
            let mut first = ValueTable::default();
            first.push(key, hash, &mut |n| room(table + n))?;
            let grown = table + first.heap_bytes();
            self.others = Some(Box::new(first));
            return Ok(grown);
        };
        if others.find(key, hash).is_some() {
            return Ok(0);
        }
        let before = others.heap_bytes();
        others.push(key, hash, room)?;
        Ok(others.heap_bytes() - before)
    }

    /// Make room at once for the integers of `other` that are new. They come in
    /// the order of their hashes: a table growing step by step under them is
    /// always overfull at one end, and the larger the sets are, the longer every
    /// insert searches for a free slot there. Returns the heap growth.
    fn reserve_ints(&mut self, other: &DistinctSet, room: &mut Room<'_>) -> Result<usize> {
        let free = self.ints.capacity() - self.ints.len();
        if other.ints.len() <= free {
            return Ok(0);
        }
        let is_new = |i: &&i64| self.ints.find(Key::Int(**i).hash(), |x| x == *i).is_none();
        let new = other.ints.iter().filter(is_new).count();
        if new <= free {
            return Ok(0);
        }
        let before = self.ints.allocation_size();
        room(regrown_bytes(
            self.ints.len() + new - 1,
            std::mem::size_of::<i64>(),
        ))?;
        self.ints.reserve(new, |x| Key::Int(*x).hash());
        Ok(self.ints.allocation_size() - before)
    }

    /// Add every value of `other`.
    pub(crate) fn merge(&mut self, other: &DistinctSet, room: &mut Room<'_>) -> Result<()> {
        let mut grown = self.reserve_ints(other, room)?;
        let mut add = |key: Key<'_>| -> Result<()> {
            let so_far = grown;
            grown += self.insert(key, key.hash(), &mut |n| room(so_far + n))?;
            Ok(())
        };
        other.ints.iter().try_for_each(|i| add(Key::Int(*i)))?;
        match &other.others {
            Some(o) => (0..o.len()).try_for_each(|at| add(o.key(at))),
            None => Ok(()),
        }
    }

    /// Upper bound of what [`DistinctSet::merge`] asks for.
    pub(crate) fn merge_room(&self, other: &DistinctSet) -> usize {
        let n = self.ints.len() + other.ints.len();
        let ints = match n > self.ints.capacity() {
            true => 2 * regrown_bytes(n, std::mem::size_of::<i64>()),
            false => 0,
        };
        let others = match (&self.others, &other.others) {
            (_, None) => 0,
            (None, Some(o)) => {
                std::mem::size_of::<ValueTable>() + ValueTable::default().merge_room(o)
            }
            (Some(a), Some(o)) => a.merge_room(o),
        };
        ints + others
    }

    /// Write the values, for a temporary file (ADR-0066).
    pub(crate) fn encode(&self, e: &mut Encoder) {
        e.put_uvarint(self.ints.len() as u64);
        self.ints.iter().for_each(|i| e.put_ivarint(*i));
        let others = self.others.as_deref();
        e.put_uvarint(others.map_or(0, ValueTable::len) as u64);
        if let Some(o) = others {
            (0..o.len()).for_each(|at| o.put_entry(e, at));
        }
    }

    /// The set [`DistinctSet::encode`] wrote.
    pub(crate) fn decode(d: &mut Decoder<'_>, room: &mut Room<'_>) -> Result<Self> {
        let mut s = DistinctSet::default();
        let ints = d.get_len(usize::MAX, 1)?;
        if ints > 0 {
            // At once, as in [`DistinctSet::reserve_ints`]: they come in the
            // order of their hashes here too.
            room(regrown_bytes(ints - 1, std::mem::size_of::<i64>()))?;
            s.ints.reserve(ints, |x| Key::Int(*x).hash());
        }
        let mut grown = s.ints.allocation_size();
        for _ in 0..ints {
            let (key, so_far) = (Key::Int(d.get_ivarint()?), grown);
            grown += s.insert(key, key.hash(), &mut |n| room(so_far + n))?;
        }
        let n = d.get_len(usize::MAX, 1)?;
        if n > 0 {
            let base = grown + std::mem::size_of::<ValueTable>();
            room(base)?;
            let mut t = ValueTable::default();
            for _ in 0..n {
                let so_far = base + t.heap_bytes();
                t.take_entry(d, &mut |n| room(so_far + n))?;
            }
            s.others = Some(Box::new(t));
        }
        Ok(s)
    }
}

/// What a batch already did with the codes of a dictionary column: each
/// entry's hash, and for recent (group, code) pairs the entry's mark in that
/// group's state, so that a repeated value costs no hash and no comparison.
#[derive(Debug, Default)]
pub(crate) struct CodeCache {
    /// By code; 0 = not hashed yet.
    hashes: Vec<u64>,
    /// `(group << 32 | code, mark)`, direct-mapped, a power of two long.
    pairs: Vec<(u64, u64)>,
}

impl CodeCache {
    /// For the codes `0..=entries` of a dictionary.
    pub(crate) fn new(entries: usize) -> Self {
        let pairs = (entries + 1).next_power_of_two().clamp(16, 4096);
        Self {
            hashes: vec![0; entries + 1],
            pairs: vec![(u64::MAX, 0); pairs],
        }
    }

    pub(crate) fn heap_bytes(&self) -> usize {
        self.hashes.capacity() * std::mem::size_of::<u64>()
            + self.pairs.capacity() * std::mem::size_of::<(u64, u64)>()
    }

    /// The hash of code `c`, which stands for `s`.
    #[inline]
    pub(crate) fn hash(&mut self, c: u32, s: &str) -> u64 {
        match self.hashes.get_mut(c as usize) {
            Some(h) => {
                if *h == 0 {
                    *h = Key::Str(s).hash();
                }
                *h
            }
            None => Key::Str(s).hash(),
        }
    }

    #[inline]
    fn pair(group: u32, c: u32) -> u64 {
        (u64::from(group) << 32) | u64::from(c)
    }

    #[inline]
    fn slot(&self, pair: u64) -> usize {
        let bits = self.pairs.len().trailing_zeros();
        (pair.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> (64 - bits)) as usize
    }

    #[inline]
    pub(crate) fn mark(&self, group: u32, c: u32) -> Option<u64> {
        let pair = Self::pair(group, c);
        let (p, mark) = *self.pairs.get(self.slot(pair))?;
        (p == pair).then_some(mark)
    }

    #[inline]
    pub(crate) fn set_mark(&mut self, group: u32, c: u32, mark: u64) {
        let pair = Self::pair(group, c);
        let slot = self.slot(pair);
        if let Some(p) = self.pairs.get_mut(slot) {
            *p = (pair, mark);
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)] // test code: panics are failures

    use proptest::prelude::*;

    use super::*;
    use crate::eval::sort_cmp_vals;

    fn value() -> impl Strategy<Value = Value> {
        let p53 = 1i64 << 53;
        let big = prop_oneof![
            Just(0i64),
            Just(p53),
            Just(-p53),
            Just(1 << 60),
            Just(i64::MAX - 2),
            Just(i64::MIN + 2)
        ];
        let near = (big, -2i64..=2).prop_map(|(b, d)| b + d);
        prop_oneof![
            Just(Value::Null),
            any::<bool>().prop_map(Value::Bool),
            near.clone().prop_map(Value::Int),
            near.clone().prop_map(|i| Value::Float(i as f64)),
            near.clone().prop_map(Value::Timestamp),
            (0u64..4).prop_map(Value::UInt),
            (0u64..4).prop_map(|d| Value::UInt((1 << 63) - 2 + d)),
            (0u64..4).prop_map(|d| Value::UInt(u64::MAX - d)),
            prop_oneof![
                Just(-0.0),
                Just(0.5),
                Just(-1.5),
                Just(9.3e18),
                Just(1.8446744073709552e19),
                Just(1e300),
                Just(f64::INFINITY),
                Just(f64::NEG_INFINITY),
                Just(f64::NAN)
            ]
            .prop_map(Value::Float),
            "[ab]{0,2}".prop_map(Value::String),
            // The bytes of an integer and of a string are not those values.
            "[ab]{0,2}".prop_map(|s| Value::Bytes(s.into_bytes())),
            near.prop_map(|i| Value::String(format!("{i:08}"))),
            Just(Value::List(vec![Value::Int(1)])),
        ]
    }

    fn countable(v: &Value) -> bool {
        !matches!(v, Value::Null | Value::List(_) | Value::Map(_))
            && !matches!(v, Value::Float(f) if f.is_nan())
    }

    /// The different values among `vals`, by the engine's exact order.
    fn model(vals: &[Value]) -> Vec<&Value> {
        let mut v: Vec<&Value> = vals.iter().filter(|v| countable(v)).collect();
        v.sort_by(|a, b| sort_cmp_vals(Some(a), Some(b)));
        v.dedup_by(|a, b| sort_cmp_vals(Some(a), Some(b)).is_eq());
        v
    }

    fn add(s: &mut DistinctSet, v: &Value) {
        let Some(key) = Key::of(v) else { return };
        let before = s.heap_bytes();
        let mut asked = 0;
        let grown = s
            .insert(key, key.hash(), &mut |n| {
                asked = n;
                Ok(())
            })
            .unwrap();
        assert_eq!(s.heap_bytes(), before + grown, "every byte is reported");
        assert!(asked >= grown, "asked for {asked}, grew {grown}");
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(512))]

        /// Keys are equal, ordered and turned back into values as the
        /// engine's exact order of values says.
        #[test]
        fn keys_follow_the_exact_order(a in value(), b in value()) {
            prop_assert_eq!(Key::of(&a).is_some(), countable(&a));
            let (Some(x), Some(y)) = (Key::of(&a), Key::of(&b)) else { return Ok(()) };
            let order = sort_cmp_vals(Some(&a), Some(&b));
            prop_assert_eq!(x.order(y), order, "{:?} {:?}", a, b);
            let mut t = ValueTable::default();
            for k in [x, y] {
                t.push(k, k.hash(), &mut |_| Ok(())).unwrap();
            }
            prop_assert_eq!(entry_order(t.entry(0), t.entry(1)), order);
            let same = x.tag() == y.tag() && x.with_bytes(|p| y.with_bytes(|q| p == q));
            prop_assert_eq!(same, order.is_eq());
            if same {
                prop_assert_eq!(x.hash(), y.hash());
            }
            let back = x.to_value();
            prop_assert!(sort_cmp_vals(Some(&back), Some(&a)).is_eq());
            // `=` agrees wherever it does not round an integer to a float.
            let int = |v: &Value| matches!(v, Value::Int(_) | Value::UInt(_));
            if int(&a) == int(&b) {
                prop_assert_eq!(
                    crate::eval::compare_ref(Some(&a), Some(&b)) == Some(Ordering::Equal),
                    same
                );
            }
        }

        /// The first value beside the integers brings its table, which is
        /// asked for as well.
        #[test]
        fn a_merge_asks_for_all_it_holds(
            ints in proptest::collection::vec(0i64..50, 0..20),
            texts in proptest::collection::vec("[a-d]{0,40}", 1..4),
        ) {
            let mut acc = DistinctSet::default();
            for p in [
                ints.into_iter().map(Value::Int).collect::<Vec<_>>(),
                texts.into_iter().map(Value::String).collect(),
            ] {
                let mut part = DistinctSet::default();
                p.iter().for_each(|v| add(&mut part, v));
                let (before, most, mut asked) = (acc.heap_bytes(), acc.merge_room(&part), 0);
                acc.merge(&part, &mut |n| {
                    asked = asked.max(n);
                    Ok(())
                })
                .unwrap();
                let grown = acc.heap_bytes() - before;
                prop_assert!(grown <= asked && asked <= most, "{} {} {}", grown, asked, most);
            }
        }

        /// Any split into parts, merged in any order, counts what the model
        /// counts.
        #[test]
        fn sets_equal_the_model(
            vals in proptest::collection::vec(value(), 0..300),
            wide in proptest::collection::vec(0i64..400, 0..300),
            cuts in proptest::collection::vec(0usize..600, 0..5),
            rev in any::<bool>(),
        ) {
            let vals: Vec<Value> = vals
                .into_iter()
                .chain(wide.iter().map(|i| Value::Int(*i)))
                .chain(wide.iter().map(|i| Value::String(format!("v{i}"))))
                .collect();
            let want = model(&vals).len() as u64;
            let mut whole = DistinctSet::default();
            vals.iter().for_each(|v| add(&mut whole, v));
            prop_assert_eq!(whole.count(), want);
            let mut bounds: Vec<usize> = cuts.into_iter().map(|c| c.min(vals.len())).collect();
            bounds.extend([0, vals.len()]);
            bounds.sort_unstable();
            let mut parts: Vec<DistinctSet> = bounds
                .windows(2)
                .map(|w| {
                    let mut s = DistinctSet::default();
                    vals[w[0]..w[1]].iter().for_each(|v| add(&mut s, v));
                    s
                })
                .collect();
            if rev {
                parts.reverse();
            }
            let mut acc = DistinctSet::default();
            for p in &parts {
                let (before, most, mut asked) = (acc.heap_bytes(), acc.merge_room(p), 0);
                acc.merge(p, &mut |n| {
                    asked = asked.max(n);
                    Ok(())
                })
                .unwrap();
                let grown = acc.heap_bytes() - before;
                prop_assert!(grown <= asked && asked <= most, "{} {} {}", grown, asked, most);
            }
            prop_assert_eq!(acc.count(), want);
            // Written and read back, it is the same set, and it goes on.
            let mut e = Encoder::new();
            acc.encode(&mut e);
            let b = e.into_inner();
            let mut asked = 0;
            let mut back = DistinctSet::decode(&mut Decoder::new(&b, "set"), &mut |n| {
                asked = asked.max(n);
                Ok(())
            })
            .unwrap();
            prop_assert_eq!(back.count(), want);
            prop_assert!(asked >= back.heap_bytes());
            vals.iter().for_each(|v| add(&mut back, v));
            prop_assert_eq!(back.count(), want);
            for cut in [0, b.len() / 2, b.len() - 1] {
                let mut d = Decoder::new(&b[..cut], "set");
                prop_assert!(DistinctSet::decode(&mut d, &mut |_| Ok(())).is_err());
            }
        }

        /// `retain` keeps exactly the entries asked for, findable under their
        /// new numbers, and allocates nothing.
        #[test]
        fn retained_values_are_found(n in 0usize..80, pick in any::<u128>()) {
            let mut t = ValueTable::default();
            let vals: Vec<Value> = (0..n)
                .map(|i| match i % 3 {
                    0 => Value::Int(i as i64),
                    1 => Value::String("x".repeat(i)),
                    _ => Value::Float(i as f64 + 0.5),
                })
                .collect();
            for v in &vals {
                let key = Key::of(v).unwrap();
                t.push(key, key.hash(), &mut |_| Ok(())).unwrap();
            }
            let held = t.heap_bytes();
            let keep: Vec<u32> = (0..n as u32).filter(|i| pick >> i & 1 == 1).collect();
            t.retain(&keep);
            prop_assert_eq!(t.len(), keep.len());
            prop_assert_eq!(t.heap_bytes(), held);
            for (at, v) in vals.iter().enumerate() {
                let key = Key::of(v).unwrap();
                let now = keep.iter().position(|k| *k == at as u32);
                prop_assert_eq!(t.find(key, key.hash()), now);
            }
        }
    }

    /// Values whose hashes all collide are still told apart.
    #[test]
    fn colliding_hashes_do_not_merge_values() {
        let mut s = DistinctSet::default();
        for i in 0..300i64 {
            for v in [
                Value::Int(i),
                Value::String(i.to_string()),
                Value::Float(i as f64 + 0.25),
            ] {
                for _ in 0..2 {
                    s.insert(Key::of(&v).unwrap(), 7, &mut |_| Ok(())).unwrap();
                }
            }
        }
        // (Growing the integers' table hashes them for real: insert those
        // again only through their own hash.)
        assert_eq!(s.others.as_ref().unwrap().len(), 600);
        let mut ints = DistinctSet::default();
        for i in 0..3i64 {
            for _ in 0..2 {
                ints.insert(Key::Int(i), 7, &mut |_| Ok(())).unwrap();
            }
        }
        assert_eq!(ints.count(), 3);
    }

    #[test]
    fn entries_that_are_no_values_are_refused() {
        for bad in [&[][..], &[1, 0], &[0, 1, 1], &[STR, 0xff], &[9, 0]] {
            let mut e = Encoder::new();
            e.put_bytes(bad);
            let b = e.into_inner();
            let mut t = ValueTable::default();
            let r = t.take_entry(&mut Decoder::new(&b, "entry"), &mut |_| Ok(()));
            assert!(r.is_err(), "{bad:?}");
        }
    }

    /// A merge grows the table of integers at most once, to the size that
    /// inserting them one by one reaches.
    #[test]
    fn merging_integers_grows_their_table_once() {
        let set = |r: std::ops::Range<i64>| {
            let mut s = DistinctSet::default();
            r.for_each(|i| add(&mut s, &Value::Int(i)));
            s
        };
        for (a, b, asks) in [
            (0..100, 50..20_000, 1),
            (0..0, 0..5000, 1),
            (0..5000, 0..5000, 0),
            (0..3600, 3000..7168, 0), // 7168 values fill 8192 buckets
            (0..3600, 3000..7169, 1),
        ] {
            let (mut s, other, all) = (set(a.clone()), set(b.clone()), set(a.start..b.end));
            let mut asked = 0;
            s.merge(&other, &mut |_| {
                asked += 1;
                Ok(())
            })
            .unwrap();
            assert_eq!(asked, asks, "{a:?} {b:?}");
            assert_eq!(s.count(), all.count());
            assert_eq!(s.heap_bytes(), all.heap_bytes(), "{a:?} {b:?}");
        }
        // Reading one back from disk does the same (ADR-0066).
        let all = set(0..5000);
        let mut e = Encoder::new();
        all.encode(&mut e);
        let (b, mut asked) = (e.into_inner(), 0);
        let back = DistinctSet::decode(&mut Decoder::new(&b, "set"), &mut |_| {
            asked += 1;
            Ok(())
        })
        .unwrap();
        assert_eq!((asked, back.count()), (1, 5000));
        assert_eq!(back.heap_bytes(), all.heap_bytes());
        let mut s = set(0..100);
        let refused = s.merge(&set(0..5000), &mut |_| Err(Error::limit_exceeded("full")));
        assert!(refused.is_err());
        assert_eq!(s.heap_bytes(), set(0..100).heap_bytes());
    }

    /// A refused reservation leaves the set as it was.
    #[test]
    fn a_refused_reservation_adds_nothing() {
        for v in [Value::Int(1000), Value::String("new".into())] {
            let mut s = DistinctSet::default();
            for i in 0..1000 {
                add(&mut s, &Value::Int(i));
                add(&mut s, &Value::String(format!("s{i}")));
            }
            // Fill up to the next growth.
            let mut i = 0;
            loop {
                let more = match v {
                    Value::Int(_) => Value::Int(1_000_000 + i),
                    _ => Value::String(format!("t{i}")),
                };
                let (n, held) = (s.count(), s.heap_bytes());
                let key = Key::of(&more).unwrap();
                let r = s.insert(key, key.hash(), &mut |_| Err(Error::limit_exceeded("full")));
                assert_eq!(s.heap_bytes(), held);
                if r.is_err() {
                    assert_eq!(s.count(), n);
                    break;
                }
                assert_eq!(s.count(), n + 1);
                i += 1;
            }
            let n = s.count();
            add(&mut s, &v);
            assert_eq!(s.count(), n + 1);
        }
    }

    #[test]
    fn codes_are_hashed_once_and_pairs_remembered() {
        let mut c = CodeCache::new(5);
        let h = c.hash(3, "abc");
        assert_eq!(h, Key::Str("abc").hash());
        // Not hashed again: the string is not even looked at.
        assert_eq!(c.hash(3, "other"), h);
        assert_eq!(c.mark(0, 3), None);
        c.set_mark(0, 3, 9);
        assert_eq!(c.mark(0, 3), Some(9));
        assert_eq!(c.mark(1, 3), None);
        assert_eq!(c.mark(3, 0), None);
        assert!(c.heap_bytes() >= 6 * 8 + 16 * 16);
        // Without a cache nothing is remembered, and hashing works.
        let mut none = CodeCache::default();
        none.set_mark(0, 0, 1);
        assert_eq!(none.mark(0, 0), None);
        assert_eq!(none.hash(3, "abc"), h);
    }

    /// The states of every other aggregate do not pay for these.
    #[test]
    fn aggregate_states_did_not_grow() {
        assert!(std::mem::size_of::<DistinctSet>() <= 40);
        assert!(std::mem::size_of::<crate::exec::AggState>() <= 48);
        // Documented in ADR-0064: a group with one short string.
        let mut s = DistinctSet::default();
        assert_eq!(s.heap_bytes(), 0);
        add(&mut s, &Value::String("0123456789".into()));
        assert!(s.heap_bytes() <= 200, "{}", s.heap_bytes());
    }
}
