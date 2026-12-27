//! How aggregate states, aggregate arguments and rows are written to
//! temporary files. Not a storage format: written and read by one query.
//!
//! **Adding an aggregate:** one arm each in [`supported`], [`put_state`] and
//! [`get_state`]. An aggregate that is not supported keeps its queries in
//! memory, where they fail at the memory limit as before.

use stratadb_common::codec::{Decoder, Encoder};
use stratadb_common::{Error, Result};
use stratadb_schema::codec::{decode_value, encode_string_value, encode_value, DecodeLimits};
use stratadb_schema::Value;

use super::super::{AggState, Row};
use crate::args::ArgRef;
use crate::ast::AggFunc;
use crate::eval::Datum;
use crate::plan::{OutputSource, Plan, SortSource};
use crate::values::Room;

/// Whether states of `f` can be written to disk.
pub(super) fn supported(f: AggFunc) -> bool {
    match f {
        AggFunc::Count
        | AggFunc::Sum
        | AggFunc::Avg
        | AggFunc::Min
        | AggFunc::Max
        | AggFunc::ApproxCountDistinct
        | AggFunc::ApproxQuantile(_)
        | AggFunc::CountDistinct
        | AggFunc::ApproxTopK(_) => true,
    }
}

pub(super) fn put_state(e: &mut Encoder, s: &AggState) {
    match s {
        AggState::Count(n) => e.put_uvarint(*n),
        AggState::Sum {
            int,
            float,
            saw_float,
            any,
        } => {
            let small = i64::try_from(*int);
            e.put_u8(u8::from(*any) | u8::from(*saw_float) << 1 | u8::from(small.is_err()) << 2);
            match small {
                Ok(v) => e.put_ivarint(v),
                Err(_) => e.put_raw(&int.to_le_bytes()),
            }
            if *saw_float {
                e.put_f64(*float);
            }
        }
        AggState::Avg { sum, n } => {
            e.put_uvarint(*n);
            e.put_f64(*sum);
        }
        AggState::Min(d) | AggState::Max(d) => put_datum(e, d),
        AggState::Distinct(s) => s.encode(e),
        AggState::Quantile(_, s) => s.encode(e),
        AggState::Values(s) => s.encode(e),
        AggState::TopK(s) => s.encode(e),
    }
}

/// `room` is asked before a state that holds values is built.
pub(super) fn get_state(d: &mut Decoder<'_>, f: AggFunc, room: &mut Room<'_>) -> Result<AggState> {
    Ok(match f {
        AggFunc::Count => AggState::Count(d.get_uvarint()?),
        AggFunc::Sum => {
            let flags = d.get_u8()?;
            let int = if flags & 4 == 0 {
                i128::from(d.get_ivarint()?)
            } else {
                let mut b = [0u8; 16];
                b.copy_from_slice(d.get_raw(16)?);
                i128::from_le_bytes(b)
            };
            let saw_float = flags & 2 != 0;
            AggState::Sum {
                int,
                float: if saw_float { d.get_f64()? } else { 0.0 },
                saw_float,
                any: flags & 1 != 0,
            }
        }
        AggFunc::Avg => {
            let n = d.get_uvarint()?;
            AggState::Avg {
                sum: d.get_f64()?,
                n,
            }
        }
        AggFunc::Min => AggState::Min(get_datum(d)?),
        AggFunc::Max => AggState::Max(get_datum(d)?),
        AggFunc::ApproxCountDistinct => {
            AggState::Distinct(crate::distinct::DistinctSketch::decode(d)?)
        }
        AggFunc::ApproxQuantile(q) => {
            AggState::Quantile(q.get(), crate::quantile::QuantileSketch::decode(d)?)
        }
        AggFunc::CountDistinct => AggState::Values(crate::values::DistinctSet::decode(d, room)?),
        AggFunc::ApproxTopK(k) => AggState::TopK(crate::topk::TopK::decode(d, k, room)?),
    })
}

/// What one row adds to one aggregate.
#[derive(Debug, PartialEq)]
pub(super) enum Arg {
    /// Nothing: missing or null.
    None,
    /// One more row (`count`).
    One,
    /// The value's hash (`approx_count_distinct`).
    Hash(u64),
    Value(Value),
}

const ARG_NONE: u8 = 0;
const ARG_ONE: u8 = 1;
const ARG_HASH: u8 = 2;
const ARG_VALUE: u8 = 3;

pub(super) fn put_one(e: &mut Encoder, counted: bool) {
    e.put_u8(if counted { ARG_ONE } else { ARG_NONE });
}

pub(super) fn put_hash(e: &mut Encoder, h: Option<u64>) {
    match h {
        Some(h) => {
            e.put_u8(ARG_HASH);
            e.put_u64(h);
        }
        None => e.put_u8(ARG_NONE),
    }
}

/// The argument value of a function other than `count`.
pub(super) fn put_arg(e: &mut Encoder, a: &ArgRef<'_>) {
    match a {
        a if !a.present() => e.put_u8(ARG_NONE),
        ArgRef::Str(s) => {
            e.put_u8(ARG_VALUE);
            encode_string_value(e, s);
        }
        a => {
            e.put_u8(ARG_VALUE);
            encode_value(e, a.value().unwrap_or(&Value::Null));
        }
    }
}

pub(super) fn get_arg(d: &mut Decoder<'_>) -> Result<Arg> {
    Ok(match d.get_u8()? {
        ARG_NONE => Arg::None,
        ARG_ONE => Arg::One,
        ARG_HASH => Arg::Hash(d.get_u64()?),
        ARG_VALUE => Arg::Value(get_value(d)?),
        _ => return Err(Error::corruption("spill block", "unknown argument tag")),
    })
}

fn get_value(d: &mut Decoder<'_>) -> Result<Value> {
    // Written by this query from values in memory: bounded by the block,
    // not by the limits of stored events.
    let lim = DecodeLimits {
        max_depth: usize::from(u16::MAX),
        max_string_bytes: d.remaining(),
        max_items: d.remaining(),
    };
    decode_value(d, &lim)
}

fn put_datum(e: &mut Encoder, d: &Datum) {
    match d {
        None => e.put_u8(0),
        Some(v) => {
            e.put_u8(1);
            encode_value(e, v);
        }
    }
}

fn get_datum(d: &mut Decoder<'_>) -> Result<Datum> {
    match d.get_u8()? {
        0 => Ok(None),
        1 => get_value(d).map(Some),
        _ => Err(Error::corruption("spill block", "unknown value tag")),
    }
}

/// A result row. Sort keys that repeat an output are not written.
pub(super) fn put_row(e: &mut Encoder, plan: &Plan, r: &Row) {
    e.put_uvarint(r.id.0);
    e.put_uvarint(u64::from(r.id.1));
    r.out.iter().for_each(|d| put_datum(e, d));
    for ((s, _), k) in plan.order.iter().zip(&r.keys) {
        if matches!(s, SortSource::Hidden(_)) {
            put_datum(e, k);
        }
    }
}

pub(super) fn get_row(d: &mut Decoder<'_>, plan: &Plan) -> Result<Row> {
    let id = (d.get_uvarint()?, d.get_uvarint()?);
    let id = (
        id.0,
        u32::try_from(id.1).map_err(|_| Error::corruption("spill block", "row id"))?,
    );
    let out: Vec<Datum> = plan
        .outputs
        .iter()
        .map(|_: &OutputSource| get_datum(d))
        .collect::<Result<_>>()?;
    let keys = plan
        .order
        .iter()
        .map(|(s, _)| match s {
            SortSource::Output(j) => Ok(out[*j].clone()),
            SortSource::Hidden(_) => get_datum(d),
        })
        .collect::<Result<_>>()?;
    Ok(Row { out, keys, id })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)] // test code: panics are failures

    use super::*;
    use crate::ast::{Quantile, TopKSize};

    fn round_trip(f: AggFunc, values: &[Value]) {
        let mut s = AggState::new(f);
        for v in values {
            s.update_ref(ArgRef::Val(v)).unwrap();
        }
        let mut e = Encoder::new();
        put_state(&mut e, &s);
        let b = e.into_inner();
        let mut d = Decoder::new(&b, "state");
        let mut back = get_state(&mut d, f, &mut |_| Ok(())).unwrap();
        assert!(d.is_empty());
        if matches!(f, AggFunc::CountDistinct | AggFunc::ApproxTopK(_)) {
            // Entries may lie in another order: nothing depends on it.
            for v in values.iter().rev().chain(&[Value::Int(-77)]) {
                assert_eq!(back.finish(), s.finish());
                s.update_ref(ArgRef::Val(v)).unwrap();
                back.update_ref(ArgRef::Val(v)).unwrap();
            }
        } else {
            // `Debug` shows every field, NaN and -0.0 included.
            assert_eq!(format!("{back:?}"), format!("{s:?}"));
        }
        for cut in 0..b.len().min(40) {
            let mut d = Decoder::new(&b[..cut], "state");
            let r = get_state(&mut d, f, &mut |_| Ok(()));
            assert!(r.is_err(), "{f:?} cut at {cut}");
        }
    }

    #[test]
    fn every_state_survives_a_round_trip() {
        let ints: Vec<Value> = [0, 1, -5, i64::MAX, i64::MAX, i64::MIN]
            .map(Value::Int)
            .into();
        let big: Vec<Value> = (0..9).map(|_| Value::UInt(u64::MAX)).collect();
        let floats: Vec<Value> = [0.1, -0.0, f64::NAN, f64::INFINITY]
            .map(Value::Float)
            .into();
        let many: Vec<Value> = (0..700).map(|i| Value::Float(f64::from(i) * 1.5)).collect();
        let q = AggFunc::ApproxQuantile(Quantile::new(0.9).unwrap());
        for f in [
            AggFunc::Count,
            AggFunc::Sum,
            AggFunc::Avg,
            AggFunc::ApproxCountDistinct,
            AggFunc::CountDistinct,
            AggFunc::ApproxTopK(TopKSize::new(3).unwrap()),
            q,
        ] {
            assert!(supported(f));
            // Past what `approx_top_k` counts exactly.
            let most: Vec<Value> = (0..1500).map(|i| Value::Int(i % 1300)).collect();
            for v in [&[][..], &ints, &big, &floats, &many, &most] {
                round_trip(f, v);
            }
        }
        for f in [AggFunc::Min, AggFunc::Max] {
            for v in [&[][..], &ints, &big, &many] {
                round_trip(f, v);
            }
            round_trip(f, &[Value::String("b".into()), Value::String("a".into())]);
        }
    }

    #[test]
    fn arguments_survive_a_round_trip() {
        let mut e = Encoder::new();
        put_one(&mut e, true);
        put_one(&mut e, false);
        put_hash(&mut e, Some(7));
        put_hash(&mut e, None);
        put_arg(&mut e, &ArgRef::Str("x"));
        put_arg(&mut e, &ArgRef::Missing);
        put_arg(&mut e, &ArgRef::Val(&Value::Null));
        put_arg(&mut e, &ArgRef::Owned(Value::Int(-3)));
        let b = e.into_inner();
        let mut d = Decoder::new(&b, "args");
        let got: Vec<Arg> = (0..8).map(|_| get_arg(&mut d).unwrap()).collect();
        assert_eq!(
            got,
            [
                Arg::One,
                Arg::None,
                Arg::Hash(7),
                Arg::None,
                Arg::Value(Value::String("x".into())),
                Arg::None,
                Arg::None,
                Arg::Value(Value::Int(-3)),
            ]
        );
        assert!(get_arg(&mut Decoder::new(&[9], "args")).is_err());
    }
}
