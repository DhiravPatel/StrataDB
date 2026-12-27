//! `approx_top_k(x, k)` state (ADR-0065): the most frequent values with
//! their counts.
//!
//! - **Counters:** Space-Saving, with evictions in batches. Up to
//!   [`capacity`]`(k)` different values each have a counter, and the counts
//!   are exact. When one more value comes, the [`kept`]`(k)` values with the
//!   highest counts stay, and the *floor* rises to the highest count dropped.
//!   A value without a counter occurred at most `floor` times, so a new
//!   counter starts at `floor` with `error = floor`.
//! - **Bounds:** for every value reported, `count - error ≤ true count ≤
//!   count`. Raising the floor by `d` takes `d` from each of at least
//!   `kept + 1` counters, whose sum above the floor is at most the values
//!   counted. So `error ≤ floor ≤ n / (kept + 1)` for `n` values, and every
//!   value that occurs more often than that has a counter.
//! - **Merging:** counters of one value add up; a value that one side does
//!   not hold occurred there at most that side's floor times, which counts as
//!   error. The floors add up, and evicting works as above. The sums of the
//!   argument above add up too, so the same bound holds.
//! - **Determinism:** exactness depends only on the set of values. Beyond
//!   it, the state depends on the order of values and merges, so the
//!   executor fixes that order: one state per segment, merged in segment
//!   order, whatever the parallelism and the caches. Ties are broken by the
//!   value.
//! - **Memory:** at most `capacity(k)` values with 24 bytes and two table
//!   slots each, announced before they are allocated.

use std::cmp::Ordering;
use std::collections::BTreeMap;

use stratadb_common::codec::{Decoder, Encoder};
use stratadb_common::{Error, Result};
use stratadb_schema::Value;

use crate::ast::TopKSize;
use crate::values::{entry_order, Key, Room, ValueTable};

/// Different values counted exactly for a small `k`.
pub const MIN_CAPACITY: usize = 1024;

/// Different values with a counter, at most: up to here counts are exact.
pub fn capacity(k: TopKSize) -> usize {
    (4 * k.get()).max(MIN_CAPACITY)
}

/// Values that keep their counters when others are evicted.
pub fn kept(k: TopKSize) -> usize {
    capacity(k) / 2
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Counter {
    /// The value occurred at most this often,
    count: u64,
    /// and at least `count - error` times.
    error: u64,
}

#[derive(Debug, Clone, Default)]
struct Counters {
    values: ValueTable,
    /// By entry of `values`.
    counts: Vec<Counter>,
    /// A value without a counter occurred at most this often.
    floor: u64,
    /// Times entries were renumbered (marks of older ones are void).
    evictions: u32,
}

/// See the module docs.
#[derive(Debug, Clone)]
pub(crate) struct TopK {
    k: TopKSize,
    counters: Option<Box<Counters>>,
}

/// More frequent first; then the smaller error; then the smaller value (an
/// entry of a [`ValueTable`]).
fn rank(a: (Counter, &[u8]), b: (Counter, &[u8])) -> Ordering {
    b.0.count
        .cmp(&a.0.count)
        .then(a.0.error.cmp(&b.0.error))
        .then_with(|| entry_order(a.1, b.1))
}

/// Heap bytes of one `{count, error, value}` object besides the value's own:
/// a map node (room for 11 entries), its three keys, and the list's slot.
const OBJECT_BYTES: usize = 11 * (std::mem::size_of::<String>() + std::mem::size_of::<Value>())
    + 16
    + 3 * 16
    + std::mem::size_of::<Value>();

impl TopK {
    pub(crate) fn new(k: TopKSize) -> Self {
        TopK { k, counters: None }
    }

    pub(crate) fn heap_bytes(&self) -> usize {
        self.counters
            .as_ref()
            .map_or(0, |c| std::mem::size_of::<Counters>() + c.heap_bytes())
    }

    /// Count one `key` (`hash` from [`Key::hash`]). Returns the heap growth
    /// and a mark for [`TopK::repeat`].
    pub(crate) fn insert(
        &mut self,
        key: Key<'_>,
        hash: u64,
        room: &mut Room<'_>,
    ) -> Result<(usize, u64)> {
        if let Some(c) = &mut self.counters {
            if let Some(at) = c.values.find(key, hash) {
                c.counts[at].count += 1;
                return Ok((0, c.mark(at)));
            }
        }
        let before = self.heap_bytes();
        let mut new_box = 0;
        let c = match &mut self.counters {
            Some(c) => c,
            none => {
                new_box = std::mem::size_of::<Counters>();
                room(new_box)?;
                none.insert(Box::default())
            }
        };
        if c.values.len() >= capacity(self.k) {
            c.evict(kept(self.k), room)?;
        }
        let new = Counter {
            count: c.floor + 1,
            error: c.floor,
        };
        let at = c.push(key, hash, new, &mut |n| room(new_box + n))?;
        let mark = c.mark(at);
        Ok((self.heap_bytes().saturating_sub(before), mark))
    }

    /// Count the value `mark` was given for once more. `false` when the mark
    /// is out of date: [`TopK::insert`] the value then.
    #[inline]
    pub(crate) fn repeat(&mut self, mark: u64) -> bool {
        let Some(c) = &mut self.counters else {
            return false;
        };
        if mark >> 32 != u64::from(c.evictions) {
            return false;
        }
        match c.counts.get_mut(mark as u32 as usize) {
            Some(n) => {
                n.count += 1;
                true
            }
            None => false,
        }
    }

    /// Add the counts of `other`, a state of the same `k`.
    pub(crate) fn merge(&mut self, other: &TopK, room: &mut Room<'_>) -> Result<()> {
        let Some(o) = &other.counters else {
            return Ok(());
        };
        match &mut self.counters {
            Some(c) => c.merge(o, self.k, room),
            none => {
                room(other.heap_bytes())?;
                *none = Some(o.clone());
                Ok(())
            }
        }
    }

    /// Upper bound of what [`TopK::merge`] asks for.
    pub(crate) fn merge_room(&self, other: &TopK) -> usize {
        match (&self.counters, &other.counters) {
            (_, None) => 0,
            (None, Some(_)) => other.heap_bytes(),
            (Some(c), Some(o)) => {
                let n = c.counts.len() + o.counts.len();
                let counts = match n > c.counts.capacity() {
                    true => (3 * n + 4) * std::mem::size_of::<Counter>(),
                    false => 0,
                };
                c.merge_scratch(o) + counts + c.values.merge_room(&o.values)
            }
        }
    }

    /// Write the counters, for a temporary file (ADR-0066).
    pub(crate) fn encode(&self, e: &mut Encoder) {
        let Some(c) = &self.counters else {
            e.put_u8(0);
            return;
        };
        e.put_u8(1);
        e.put_uvarint(c.floor);
        e.put_uvarint(c.counts.len() as u64);
        for (at, n) in c.counts.iter().enumerate() {
            e.put_uvarint(n.count);
            e.put_uvarint(n.error);
            c.values.put_entry(e, at);
        }
    }

    /// The state of size `k` that [`TopK::encode`] wrote. (What it does next
    /// does not depend on the order of its entries.)
    pub(crate) fn decode(d: &mut Decoder<'_>, k: TopKSize, room: &mut Room<'_>) -> Result<Self> {
        let bad = || Error::corruption("approx_top_k state", "not a set of counters");
        match d.get_u8()? {
            0 => return Ok(TopK::new(k)),
            1 => {}
            _ => return Err(bad()),
        }
        room(std::mem::size_of::<Counters>())?;
        let mut c = Box::new(Counters {
            floor: d.get_uvarint()?,
            ..Counters::default()
        });
        let n = d.get_len(capacity(k), 3)?;
        let fixed = std::mem::size_of::<Counters>() + n * std::mem::size_of::<Counter>();
        room(fixed)?;
        c.counts.reserve_exact(n);
        for _ in 0..n {
            let (count, error) = (d.get_uvarint()?, d.get_uvarint()?);
            let so_far = fixed + c.values.heap_bytes();
            let at = c.values.take_entry(d, &mut |n| room(so_far + n))?;
            if at.is_none() || error > count {
                return Err(bad());
            }
            c.counts.push(Counter { count, error });
        }
        Ok(TopK {
            k,
            counters: Some(c),
        })
    }

    /// Values were evicted: counts and the choice of values are estimates.
    pub(crate) fn is_estimate(&self) -> bool {
        self.counters.as_ref().is_some_and(|c| c.floor > 0)
    }

    /// Upper bound of the heap bytes of [`TopK::finish`]'s value.
    pub(crate) fn result_bytes(&self) -> usize {
        self.counters.as_ref().map_or(0, |c| {
            c.values.len().min(self.k.get()) * OBJECT_BYTES + c.values.value_bytes()
        })
    }

    /// The `k` most frequent values, most frequent first, as a list of
    /// `{count, error, value}` maps.
    pub(crate) fn finish(&self) -> Value {
        let Some(c) = &self.counters else {
            return Value::List(Vec::new());
        };
        let int = |n: u64| Value::Int(i64::try_from(n).unwrap_or(i64::MAX));
        let mut best = c.ranked(self.k.get());
        best.sort_unstable_by(|a, b| c.rank(*a, *b));
        let object = |at: u32| {
            let n = c.counts[at as usize];
            Value::Map(BTreeMap::from([
                ("count".to_owned(), int(n.count)),
                ("error".to_owned(), int(n.error)),
                ("value".to_owned(), c.values.key(at as usize).to_value()),
            ]))
        };
        Value::List(best.into_iter().map(object).collect())
    }
}

impl Counters {
    fn mark(&self, at: usize) -> u64 {
        (u64::from(self.evictions) << 32) | at as u64
    }

    fn rank(&self, a: u32, b: u32) -> Ordering {
        let of = |at: u32| (self.counts[at as usize], self.values.entry(at as usize));
        rank(of(a), of(b))
    }

    fn heap_bytes(&self) -> usize {
        self.values.heap_bytes() + self.counts.capacity() * std::mem::size_of::<Counter>()
    }

    /// The best `n` entries, in no particular order.
    fn ranked(&self, n: usize) -> Vec<u32> {
        let mut all: Vec<u32> = (0..self.counts.len() as u32).collect();
        if n < all.len() {
            all.select_nth_unstable_by(n, |a, b| self.rank(*a, *b));
            all.truncate(n);
        }
        all
    }

    /// Give `key` a counter.
    fn push(
        &mut self,
        key: Key<'_>,
        hash: u64,
        counter: Counter,
        room: &mut Room<'_>,
    ) -> Result<usize> {
        let mut grown = 0;
        if self.counts.len() == self.counts.capacity() {
            let more = self.counts.len().max(4);
            grown = 2 * more * std::mem::size_of::<Counter>();
            room(grown)?;
            self.counts.reserve_exact(more);
        }
        let at = self.values.push(key, hash, &mut |n| room(grown + n))?;
        self.counts.push(counter);
        Ok(at)
    }

    /// Keep the best `n` of the more than `n` counters.
    fn evict(&mut self, n: usize, room: &mut Room<'_>) -> Result<()> {
        room(self.counts.len() * std::mem::size_of::<u32>())?;
        let mut all: Vec<u32> = (0..self.counts.len() as u32).collect();
        let (_, best_dropped, _) = all.select_nth_unstable_by(n, |a, b| self.rank(*a, *b));
        self.floor = self.counts[*best_dropped as usize].count;
        all.truncate(n);
        self.retain(all);
        Ok(())
    }

    /// Keep only the entries `keep`.
    fn retain(&mut self, mut keep: Vec<u32>) {
        keep.sort_unstable();
        for (n, at) in keep.iter().enumerate() {
            self.counts[n] = self.counts[*at as usize];
        }
        self.counts.truncate(keep.len());
        self.values.retain(&keep);
        self.evictions += 1;
    }

    /// Working memory of [`Counters::merge`]: two lists of the counters only
    /// `o` has, one of all.
    fn merge_scratch(&self, o: &Counters) -> usize {
        2 * o.counts.len() * std::mem::size_of::<(u32, Counter)>()
            + (self.counts.len() + o.counts.len()) * std::mem::size_of::<u32>()
    }

    fn merge(&mut self, o: &Counters, k: TopKSize, room: &mut Room<'_>) -> Result<()> {
        // Held on top of whatever the counters grow by.
        let scratch = self.merge_scratch(o);
        let room: &mut Room<'_> = &mut |n| room(scratch + n);
        room(0)?;
        // The values only `o` holds, with their merged counters.
        let mut theirs: Vec<(u32, Counter)> = Vec::with_capacity(o.counts.len());
        if o.floor > 0 {
            for c in &mut self.counts {
                c.count += o.floor;
                c.error += o.floor;
            }
        }
        for (at, c) in o.counts.iter().enumerate() {
            let key = o.values.key(at);
            match self.values.find(key, key.hash()) {
                Some(mine) => {
                    // `o.floor` was added for a value `o` does not hold.
                    let mine = &mut self.counts[mine];
                    mine.count = mine.count - o.floor + c.count;
                    mine.error = mine.error - o.floor + c.error;
                }
                None => theirs.push((
                    at as u32,
                    Counter {
                        count: c.count + self.floor,
                        error: c.error + self.floor,
                    },
                )),
            }
        }
        self.floor += o.floor;
        let mine = self.counts.len();
        let total = mine + theirs.len();
        if total > capacity(k) {
            let n = kept(k);
            // `0..mine` are this state's entries, the rest index `theirs`.
            let of = |x: u32| match (x as usize).checked_sub(mine) {
                None => (self.counts[x as usize], self.values.entry(x as usize)),
                Some(t) => (theirs[t].1, o.values.entry(theirs[t].0 as usize)),
            };
            let mut all: Vec<u32> = (0..total as u32).collect();
            let (_, best_dropped, _) = all.select_nth_unstable_by(n, |a, b| rank(of(*a), of(*b)));
            let floor = of(*best_dropped).0.count;
            all.truncate(n);
            all.sort_unstable();
            let split = all.partition_point(|x| (*x as usize) < mine);
            theirs = all[split..]
                .iter()
                .map(|x| theirs[*x as usize - mine])
                .collect();
            all.truncate(split);
            self.floor = floor;
            self.retain(all);
        }
        let before = self.heap_bytes();
        for (at, c) in theirs {
            let key = o.values.key(at as usize);
            let grown = self.heap_bytes() - before;
            self.push(key, key.hash(), c, &mut |n| room(grown + n))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)] // test code: panics are failures

    use std::collections::HashMap;

    use proptest::prelude::*;

    use super::*;

    fn k(n: i64) -> TopKSize {
        TopKSize::new(n).unwrap()
    }

    fn mix(mut z: u64) -> u64 {
        z = z.wrapping_add(0x9E37_79B9_7F4A_7C15);
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Value `v`: a string or a number.
    fn value(v: u64) -> Value {
        if v.is_multiple_of(3) {
            Value::Int(v as i64)
        } else {
            Value::String(format!("v{v}"))
        }
    }

    /// Checks what every insert and merge reports about memory.
    struct Checked(TopK, usize);

    impl Checked {
        fn add(&mut self, v: &Value) -> u64 {
            let key = Key::of(v).unwrap();
            let before = self.0.heap_bytes();
            let mut most = 0;
            let (grown, mark) = self
                .0
                .insert(key, key.hash(), &mut |n| {
                    most = n;
                    Ok(())
                })
                .unwrap();
            assert_eq!(self.0.heap_bytes(), before + grown);
            assert!(most >= grown);
            self.1 += grown;
            mark
        }
    }

    fn of(stream: &[u64], k: TopKSize) -> TopK {
        let mut s = Checked(TopK::new(k), 0);
        for v in stream {
            s.add(&value(*v));
        }
        assert_eq!(s.0.heap_bytes(), s.1, "the state never shrinks");
        s.0
    }

    fn list(v: &Value) -> Vec<(Value, u64, u64)> {
        let Value::List(l) = v else { panic!("{v:?}") };
        l.iter()
            .map(|o| {
                let Value::Map(m) = o else { panic!("{o:?}") };
                let int = |k: &str| match m[k] {
                    Value::Int(i) => i as u64,
                    ref v => panic!("{v:?}"),
                };
                assert_eq!(m.len(), 3);
                (m["value"].clone(), int("count"), int("error"))
            })
            .collect()
    }

    /// The bounds the module documents, against the true counts.
    fn check(s: &TopK, stream: &[u64]) {
        let mut truth: HashMap<u64, u64> = HashMap::new();
        for v in stream {
            *truth.entry(*v).or_default() += 1;
        }
        let n = stream.len() as u64;
        let Some(c) = &s.counters else {
            assert_eq!(n, 0);
            return;
        };
        assert_eq!(c.values.len(), c.counts.len());
        assert!(c.values.len() <= capacity(s.k));
        assert!(c.floor <= n / (kept(s.k) as u64 + 1), "{} of {n}", c.floor);
        assert_eq!(c.floor > 0, truth.len() > capacity(s.k), "estimated");
        for (v, t) in &truth {
            let val = value(*v);
            let key = Key::of(&val).unwrap();
            match c.values.find(key, key.hash()) {
                Some(at) => {
                    let got = c.counts[at];
                    assert!(got.error <= c.floor);
                    assert!(
                        got.count >= *t && got.count - got.error <= *t,
                        "{got:?} {t}"
                    );
                }
                None => assert!(*t <= c.floor, "{val:?} occurs {t} times"),
            }
        }
        // The list is the best k, most frequent first, ties by value.
        let got = list(&s.finish());
        assert_eq!(got.len(), truth.len().min(s.k.get()));
        for w in got.windows(2) {
            assert!(w[0].1 >= w[1].1);
        }
        if c.floor == 0 {
            let mut want: Vec<(Value, u64, u64)> =
                truth.iter().map(|(v, t)| (value(*v), *t, 0)).collect();
            want.sort_by(|a, b| {
                b.1.cmp(&a.1)
                    .then_with(|| crate::eval::sort_cmp_vals(Some(&a.0), Some(&b.0)))
            });
            want.truncate(s.k.get());
            assert_eq!(got, want);
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(48))]

        /// Random skewed streams, cut and merged at random: every bound holds,
        /// and few different values are counted exactly.
        #[test]
        fn counts_stay_within_their_error(
            seed in any::<u64>(),
            n in 0usize..12_000,
            distinct in prop_oneof![1u64..50, 1000u64..1100, 1000u64..20_000],
            skew in 1i32..6,
            size in prop_oneof![Just(1i64), Just(10), Just(256), Just(300), Just(1000)],
            cuts in proptest::collection::vec(0usize..12_000, 0..5),
        ) {
            let mut r = seed;
            let stream: Vec<u64> = (0..n)
                .map(|_| {
                    r = mix(r);
                    let u = (r >> 11) as f64 / (1u64 << 53) as f64;
                    (distinct as f64 * u.powi(skew)) as u64
                })
                .collect();
            check(&of(&stream, k(size)), &stream);
            let mut bounds: Vec<usize> = cuts.into_iter().map(|c| c.min(n)).collect();
            bounds.extend([0, n]);
            bounds.sort_unstable();
            let mut acc = TopK::new(k(size));
            for w in bounds.windows(2) {
                let before = acc.heap_bytes();
                let mut asked = 0;
                acc.merge(&of(&stream[w[0]..w[1]], k(size)), &mut |n| {
                    asked = n;
                    Ok(())
                })
                .unwrap();
                prop_assert!(acc.heap_bytes() <= before + asked);
            }
            check(&acc, &stream);
            // Rows after a merge (the memtable's) keep the bounds too.
            let mut acc = Checked(acc, 0);
            for v in &stream {
                acc.add(&value(*v));
            }
            let acc = acc.0;
            let twice: Vec<u64> = stream.iter().chain(&stream).copied().collect();
            check(&acc, &twice);
        }

        /// Counting by marks equals counting by value.
        #[test]
        fn marks_equal_inserts(seed in any::<u64>(), distinct in 1u64..3000) {
            let mut r = seed;
            let stream: Vec<u64> = (0..6000).map(|_| { r = mix(r); r % distinct }).collect();
            let mut s = Checked(TopK::new(k(5)), 0);
            let mut marks: HashMap<u64, u64> = HashMap::new();
            for v in &stream {
                let known = marks.get(v).copied();
                if !known.is_some_and(|m| s.0.repeat(m)) {
                    let m = s.add(&value(*v));
                    marks.insert(*v, m);
                }
            }
            prop_assert_eq!(s.0.finish(), of(&stream, k(5)).finish());
        }
    }

    /// Many merges of full states: the counters stay bounded and so does the
    /// error, which would grow with every merge if errors simply added up.
    #[test]
    fn errors_do_not_pile_up_over_merges() {
        let mut acc = TopK::new(k(10));
        let mut all = Vec::new();
        for part in 0..30u64 {
            let mut r = part;
            let stream: Vec<u64> = (0..3000)
                .map(|i| {
                    r = mix(r);
                    if i % 4 == 0 {
                        r % 5
                    } else {
                        10 + r % 1_000_000
                    }
                })
                .collect();
            acc.merge(&of(&stream, k(10)), &mut |_| Ok(())).unwrap();
            all.extend(stream);
        }
        check(&acc, &all);
        assert!(acc.is_estimate());
        // The five frequent values are the first five.
        let mut first: Vec<Value> = list(&acc.finish())[..5]
            .iter()
            .map(|x| x.0.clone())
            .collect();
        first.sort_by(|a, b| crate::eval::sort_cmp_vals(Some(a), Some(b)));
        let mut want: Vec<Value> = (0..5).map(value).collect();
        want.sort_by(|a, b| crate::eval::sort_cmp_vals(Some(a), Some(b)));
        assert_eq!(first, want);
        // No room for growth beyond a full state (2x slack for doubling).
        let entry = 24 + 8 + 9 * 4 + 2 * 12;
        assert!(
            acc.heap_bytes() < 2 * capacity(k(10)) * entry,
            "{}",
            acc.heap_bytes()
        );
    }

    #[test]
    fn sizes_and_empty_states() {
        assert_eq!((capacity(k(1)), kept(k(1))), (1024, 512));
        assert_eq!((capacity(k(256)), capacity(k(1000))), (1024, 4000));
        assert!(kept(k(1000)) >= 2 * 1000);
        for bad in [0, -1, 1001, i64::MAX] {
            assert!(TopKSize::new(bad).is_none(), "{bad}");
        }
        let mut a = TopK::new(k(3));
        assert_eq!(a.finish(), Value::List(Vec::new()));
        assert!(!a.is_estimate() && !a.repeat(0));
        assert_eq!((a.heap_bytes(), a.result_bytes()), (0, 0));
        let b = of(&[1, 1, 2], k(3));
        a.merge(&b, &mut |_| Ok(())).unwrap();
        a.merge(&TopK::new(k(3)), &mut |_| Ok(())).unwrap();
        assert_eq!(a.finish(), b.finish());
        assert_eq!(list(&a.finish()).len(), 2);
    }
}
