//! Grouping by codes (STRATA-SYS-09-008), a chunk of rows at a time: the
//! rows' keys become one code each, key column by key column, and a dense
//! array maps the codes to groups. Only a code's first row of a batch builds
//! its key bytes.

use super::{held_group, Batch, Ctx, KeySrc, Selected};
use stratadb_common::Result;

/// Adds the codes of one key column to the combined codes `out` of `rows`:
/// `out = out * domain + code`, or `code` for the first column. False if a
/// code is outside `0..domain`.
fn add_codes<T: Copy + Into<u32>>(
    codes: &[T],
    domain: u32,
    rows: &Selected<'_>,
    first: bool,
    out: &mut Vec<u32>,
) -> bool {
    let mut inside = true;
    match rows {
        Selected::Dense(run) => add(codes[run.clone()].iter(), domain, first, out, &mut inside),
        Selected::Rows(rows) => {
            let codes = rows.clone().map(|i| &codes[*i as usize]);
            add(codes, domain, first, out, &mut inside);
        }
    }
    inside
}

#[inline]
fn add<'c, T: Copy + Into<u32> + 'c>(
    codes: impl Iterator<Item = &'c T>,
    domain: u32,
    first: bool,
    out: &mut Vec<u32>,
    inside: &mut bool,
) {
    let mut checked = codes.map(|c| {
        let c: u32 = (*c).into();
        *inside &= c < domain;
        c
    });
    if first {
        out.extend(checked);
    } else {
        for (o, c) in out.iter_mut().zip(&mut checked) {
            *o = o.wrapping_mul(domain).wrapping_add(c);
        }
    }
}

/// The combined codes of `rows` into `out`. False when the keys are not all
/// codes, or one is outside its key's space (left to the regular path).
/// `domains`' product fits `u32`.
pub(super) fn combine(
    key_srcs: &[KeySrc<'_>],
    domains: &[usize],
    rows: &Selected<'_>,
    out: &mut Vec<u32>,
) -> bool {
    out.clear();
    key_srcs
        .iter()
        .zip(domains)
        .enumerate()
        .all(|(k, (src, domain))| {
            let Ok(domain) = u32::try_from(*domain) else {
                return false;
            };
            match src {
                KeySrc::Dict(_, codes) => add_codes(codes, domain, rows, k == 0, out),
                KeySrc::Byte(_, codes) => add_codes(codes, domain, rows, k == 0, out),
                KeySrc::Bucket(b) => add_codes(&b.codes, domain, rows, k == 0, out),
                _ => false,
            }
        })
}

/// Counts the codes that have a group, up to the first that has none:
/// returns how many. A function of its own, so that its few variables stay
/// in registers: this loop is all that `count(*)` does per row.
#[inline(never)]
fn count_known(codes: &[u32], groups: &[u32], counts: &mut [u64]) -> usize {
    for (n, c) in codes.iter().enumerate() {
        let c = *c as usize;
        if groups[c] == u32::MAX {
            return n;
        }
        counts[c] += 1;
    }
    codes.len()
}

/// Writes the groups of the codes to `at`, up to the first code that has
/// none: returns how many.
#[inline(never)]
fn place_known(codes: &[u32], groups: &[u32], at: &mut Vec<(u32, u32)>) -> usize {
    for (n, c) in codes.iter().enumerate() {
        let group = groups[*c as usize];
        if group == u32::MAX {
            return n;
        }
        at.push((0, group));
    }
    codes.len()
}

impl Ctx<'_> {
    /// The groups of `rows`, whose combined codes are `codes`: counted per
    /// code when `dense_count` is there (only `count(*)` is asked for), else
    /// written to `at` as `(row, group)`. A code's group is found, or
    /// created, at the first row that has the code, so groups keep their
    /// first-seen order. Rows of groups that are not held any more (ADR-0066)
    /// are left out: every row of such a code asks again.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn group_codes(
        &mut self,
        b: &Batch<'_>,
        key_srcs: &[KeySrc<'_>],
        rows: &Selected<'_>,
        codes: &[u32],
        dense_group: &mut [u32],
        dense_count: &mut [u64],
        at: &mut Vec<(u32, u32)>,
    ) -> Result<()> {
        let matched = self.stats.rows_matched;
        let counting = !dense_count.is_empty();
        if !counting {
            at.reserve(codes.len());
        }
        let mut put_aside = false;
        let mut n = 0;
        loop {
            n += if counting {
                count_known(&codes[n..], dense_group, dense_count)
            } else {
                place_known(&codes[n..], dense_group, at)
            };
            let Some(c) = codes.get(n) else {
                break;
            };
            // The row's number, by which its group is ranked if the row is
            // put aside for the disk.
            self.stats.rows_matched = matched + n as u64 + 1;
            if let Some(g) = held_group(self.group_index(b, rows.row(n), key_srcs)?)? {
                // This row is the first that the next round takes.
                dense_group[*c as usize] = g;
                continue;
            }
            put_aside = true;
            if !counting {
                at.push((0, u32::MAX));
            }
            n += 1;
        }
        if !counting {
            match rows {
                Selected::Dense(run) => at
                    .iter_mut()
                    .zip(run.clone())
                    .for_each(|(a, i)| a.0 = i as u32),
                Selected::Rows(rows) => at.iter_mut().zip(rows.clone()).for_each(|(a, i)| a.0 = *i),
            }
            if put_aside {
                at.retain(|(_, g)| *g != u32::MAX);
            }
        }
        self.stats.rows_matched = matched + codes.len() as u64;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)] // test code: panics are failures

    use proptest::prelude::*;

    use super::*;

    proptest! {
        /// Column by column, the codes are those of one row after the other,
        /// and a code outside its key's space is reported.
        #[test]
        fn combined_codes_equal_row_by_row(
            rows in prop::collection::vec((0u32..5, 0u8..4), 1..60),
            mask in prop::option::of(prop::collection::vec(any::<bool>(), 60)),
            domains in (4usize..6, 3usize..5),
            from in 0usize..4,
        ) {
            let dict: Vec<u32> = rows.iter().map(|r| r.0).collect();
            let bytes: Vec<u8> = rows.iter().map(|r| r.1).collect();
            let srcs = [KeySrc::Dict(Vec::new(), &dict), KeySrc::Byte(&[], &bytes)];
            let picked: Vec<u32> = match &mask {
                Some(m) => (0..rows.len() as u32).filter(|i| m[*i as usize]).collect(),
                None => (from.min(rows.len()) as u32..rows.len() as u32).collect(),
            };
            let selected = match &mask {
                Some(_) => Selected::Rows(picked.iter()),
                None => Selected::Dense(from.min(rows.len())..rows.len()),
            };
            let want: Option<Vec<u32>> = picked
                .iter()
                .map(|i| {
                    let (a, b) = (dict[*i as usize] as usize, usize::from(bytes[*i as usize]));
                    (a < domains.0 && b < domains.1).then_some((a * domains.1 + b) as u32)
                })
                .collect();
            let mut out = vec![1, 2, 3];
            let inside = combine(&srcs, &[domains.0, domains.1], &selected, &mut out);
            prop_assert_eq!(inside, want.is_some());
            if let Some(want) = want {
                prop_assert_eq!(out, want);
            }
            for (n, i) in picked.iter().enumerate() {
                prop_assert_eq!(selected.row(n), *i as usize);
            }
        }
    }

    #[test]
    fn known_codes_stop_at_the_first_code_without_a_group() {
        let groups = [4, u32::MAX, 0];
        let (mut counts, mut at) = ([0u64; 3], Vec::new());
        assert_eq!(count_known(&[2, 0, 2, 1, 0], &groups, &mut counts), 3);
        assert_eq!(counts, [1, 0, 2]);
        assert_eq!(place_known(&[2, 0, 2, 1, 0], &groups, &mut at), 3);
        assert_eq!(at, [(0, 0), (0, 4), (0, 0)]);
        assert_eq!(count_known(&[1], &groups, &mut counts), 0);
        assert_eq!(place_known(&[], &groups, &mut at), 0);
        assert_eq!((counts, at.len()), ([1, 0, 2], 3));
    }

    #[test]
    fn keys_without_codes_are_not_combined() {
        let mut out = Vec::new();
        assert!(!combine(
            &[KeySrc::Values(&[])],
            &[1],
            &Selected::Dense(0..0),
            &mut out
        ));
    }
}
