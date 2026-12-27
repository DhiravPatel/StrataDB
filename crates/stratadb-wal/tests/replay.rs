//! `Wal::open_with`: records are decoded on several threads and applied in
//! sequence (ADR-0072).

#![allow(clippy::unwrap_used, clippy::expect_used)] // test code: panics are failures
#![allow(clippy::disallowed_methods)] // damages raw files on purpose

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};

use stratadb_common::{Error, Result};
use stratadb_wal::{Durability, RecordType, Wal, WalOptions};

const RECORD: usize = 100_000;

fn opts() -> WalOptions {
    WalOptions {
        durability: Durability::Async,
        segment_max_bytes: 15_000_000,
        ..WalOptions::default()
    }
}

/// `n` records of [`RECORD`] bytes that start with their sequence number.
fn write(dir: &Path, n: u64) {
    let (w, _) = Wal::open(dir, opts(), 0, |_, _, _| Ok(())).unwrap();
    for seq in 1..=n {
        let mut p = vec![seq as u8; RECORD];
        p[..8].copy_from_slice(&seq.to_le_bytes());
        assert_eq!(w.append(RecordType::EventBatch, &p).unwrap(), seq);
        if seq == 95 {
            // The frames after it say that it is durable.
            w.sync().unwrap();
        }
    }
    w.sync().unwrap();
}

fn number(p: &[u8]) -> u64 {
    u64::from_le_bytes(p[..8].try_into().unwrap())
}

#[test]
fn records_are_applied_in_sequence_and_decoded_a_bounded_way_ahead() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), 400); // 40 MB in three segments
    for after in [0, 1, 260] {
        let decoded = AtomicUsize::new(0);
        let mut applied = Vec::new();
        let mut ahead = 0;
        let (_, r) = Wal::open_with(
            dir.path(),
            opts(),
            after,
            |seq, t, p| {
                decoded.fetch_add(1, Ordering::Relaxed);
                assert_eq!(
                    (t, p.len(), number(p)),
                    (RecordType::EventBatch, RECORD, seq)
                );
                Ok(number(p))
            },
            |seq, n| {
                assert_eq!(seq, n);
                applied.push(n);
                ahead = ahead.max(decoded.load(Ordering::Relaxed) - applied.len());
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(applied, (after + 1..=400).collect::<Vec<_>>());
        assert_eq!((r.segments_scanned, r.last_seq), (3, 400));
        assert_eq!(
            (r.records_replayed, r.records_skipped),
            (400 - after, after)
        );
        // 4 MiB, rounded up to whole records.
        assert!(ahead <= 4 * 1024 * 1024 / RECORD, "{ahead}");
    }
}

fn damage(intact: &[u8], records_behind: usize, frame: usize) -> Vec<u8> {
    let mut b = intact.to_vec();
    b[intact.len() - records_behind * frame - 5] ^= 1;
    b
}

/// The error, and what was applied before it, are those of a replay record by
/// record, whichever thread fails first.
#[test]
fn the_first_bad_record_is_reported() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), 100);
    let open = |decode: &(dyn Fn(u64) -> Result<u64> + Sync)| {
        Wal::open_with(
            dir.path(),
            opts(),
            0,
            |seq, _, _| decode(seq),
            |_, _| Ok(()),
        )
        .map(|(_, r)| r.last_seq)
        .map_err(|e| e.to_string())
    };
    let bad = |seq| Err(Error::internal(format!("bad {seq}")));
    for _ in 0..20 {
        // 57 fails late.
        let e = open(&|seq| match seq {
            57 => {
                std::thread::sleep(std::time::Duration::from_millis(2));
                bad(seq)
            }
            58..=70 | 99 => bad(seq),
            _ => Ok(seq),
        });
        assert!(e.as_ref().unwrap_err().contains("bad 57"), "{e:?}");
    }
    // Damage that ends reading at record 90, with valid frames behind it: a
    // bad record before it comes first, a later one is never read.
    let path = dir.path().join("wal-00000000000000000001.log");
    let intact = std::fs::read(&path).unwrap();
    let frame = (intact.len() - 32) / 100;
    let b = damage(&intact, 10, frame);
    std::fs::write(&path, &b).unwrap();
    let e = open(&|seq| if seq == 89 { bad(seq) } else { Ok(seq) });
    assert!(e.as_ref().unwrap_err().contains("bad 89"), "{e:?}");
    let e = open(&|seq| if seq >= 90 { bad(seq) } else { Ok(seq) });
    assert!(
        e.as_ref().unwrap_err().contains("refusing to truncate"),
        "{e:?}"
    );
    assert_eq!(std::fs::read(&path).unwrap(), b, "nothing was modified");
    // An error while applying ends it too.
    std::fs::write(&path, &intact).unwrap();
    let mut n = 0;
    let e = Wal::open_with(
        dir.path(),
        opts(),
        0,
        |_, _, _| Ok(()),
        |seq, ()| {
            n += 1;
            if seq == 60 {
                bad(seq).map(|_: u64| ())
            } else {
                Ok(())
            }
        },
    )
    .map(|_| ())
    .unwrap_err();
    assert!(e.to_string().contains("bad 60"), "{e}");
    assert_eq!(n, 60);
}

/// Damage in a segment that is not the last ends the replay at once, but not
/// before the records in front of it had their turn.
#[test]
fn a_bad_record_comes_before_the_damage_behind_it() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), 160);
    let path = dir.path().join("wal-00000000000000000001.log");
    let intact = std::fs::read(&path).unwrap();
    assert!(dir.path().join("wal-00000000000000000150.log").exists());
    let frame = (intact.len() - 32) / 149;
    std::fs::write(&path, damage(&intact, 59, frame)).unwrap(); // record 90
    let open = |bad: u64| {
        let mut applied = 0;
        let e = Wal::open_with(
            dir.path(),
            opts(),
            0,
            |seq, _, _| match seq == bad {
                true => Err(Error::internal(format!("bad {seq}"))),
                false => Ok(()),
            },
            |seq, ()| {
                applied = seq;
                Ok(())
            },
        )
        .map(|_| ())
        .unwrap_err();
        (e.to_string(), applied)
    };
    let (e, _) = open(89);
    assert!(e.contains("bad 89"), "{e}");
    let (e, applied) = open(90);
    assert!(e.contains("in a non-final WAL segment"), "{e}");
    assert_eq!(applied, 89);
}
