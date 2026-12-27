#![allow(clippy::disallowed_methods)] // tests read and corrupt files on purpose, bypassing the I/O engine
use std::fs;

use super::*;
use proptest::prelude::*;
use stratadb_common::ErrorKind;

fn opts(d: Durability) -> WalOptions {
    WalOptions {
        durability: d,
        segment_max_bytes: 4096,
        max_record_bytes: 1 << 20,
        recovery: RecoveryPolicy::TruncateTornTail,
        keys: None,
        adaptive_group_delay: true,
        group_bytes: 1 << 20,
        io: None,
        format_version: format::FORMAT_VERSION,
        closed_cleanly: false,
    }
}

type Collected = (Wal, Vec<(u64, Vec<u8>)>, RecoveryReport);

fn collect(dir: &Path, o: WalOptions, after: u64) -> Result<Collected> {
    let mut out = Vec::new();
    let (wal, rep) = Wal::open(dir, o, after, |seq, t, p| {
        assert_eq!(t, RecordType::EventBatch);
        out.push((seq, p.to_vec()));
        Ok(())
    })?;
    Ok((wal, out, rep))
}

fn payload(i: u64) -> Vec<u8> {
    format!("record-{i}-{}", "x".repeat((i % 50) as usize)).into_bytes()
}

fn segment_files(dir: &Path) -> Vec<PathBuf> {
    fsutil::list_files(dir)
        .unwrap()
        .into_iter()
        .filter(|p| p.extension().is_some_and(|e| e == "log"))
        .collect()
}

#[test]
fn append_and_replay_in_order() {
    let dir = tempfile::tempdir().unwrap();
    let (wal, recs, _) = collect(dir.path(), opts(Durability::Sync), 0).unwrap();
    assert!(recs.is_empty());
    for i in 1..=20 {
        assert_eq!(wal.append(RecordType::EventBatch, &payload(i)).unwrap(), i);
    }
    assert_eq!(wal.durable_seq(), 20);
    drop(wal);
    let (wal, recs, rep) = collect(dir.path(), opts(Durability::Sync), 0).unwrap();
    assert_eq!(recs.len(), 20);
    for (i, (seq, p)) in recs.iter().enumerate() {
        assert_eq!(*seq, i as u64 + 1);
        assert_eq!(p, &payload(*seq));
    }
    assert_eq!(rep.last_seq, 20);
    assert_eq!(wal.append(RecordType::EventBatch, b"next").unwrap(), 21);
}

#[test]
fn replay_after_skips_flushed_records() {
    let dir = tempfile::tempdir().unwrap();
    let (wal, _, _) = collect(dir.path(), opts(Durability::Sync), 0).unwrap();
    for i in 1..=10 {
        wal.append(RecordType::EventBatch, &payload(i)).unwrap();
    }
    drop(wal);
    let (_, recs, rep) = collect(dir.path(), opts(Durability::Sync), 6).unwrap();
    assert_eq!(
        recs.iter().map(|r| r.0).collect::<Vec<_>>(),
        vec![7, 8, 9, 10]
    );
    assert_eq!(rep.records_skipped, 6);
}

#[test]
fn rotation_and_reclamation() {
    let dir = tempfile::tempdir().unwrap();
    let (wal, _, _) = collect(dir.path(), opts(Durability::Async), 0).unwrap();
    for i in 1..=200 {
        wal.append(RecordType::EventBatch, &payload(i)).unwrap();
    }
    let segs = segment_files(dir.path()).len();
    assert!(segs >= 3, "expected rotation, got {segs} segments");
    // Nothing reclaimable below the first segment's end.
    assert_eq!(wal.reclaim_through(0).unwrap(), 0);
    let removed = wal.reclaim_through(100).unwrap();
    assert!(removed > 0);
    assert_eq!(segment_files(dir.path()).len(), segs - removed);
    // Reclaiming everything never removes the active segment.
    wal.reclaim_through(u64::MAX).unwrap();
    assert_eq!(segment_files(dir.path()).len(), 1);
    wal.sync().unwrap();
    drop(wal);
    let (_, recs, _) = collect(dir.path(), opts(Durability::Async), 200).unwrap();
    assert!(recs.is_empty());
}

#[test]
fn reopen_after_partial_reclaim_replays_unflushed() {
    let dir = tempfile::tempdir().unwrap();
    let (wal, _, _) = collect(dir.path(), opts(Durability::Sync), 0).unwrap();
    for i in 1..=150 {
        wal.append(RecordType::EventBatch, &payload(i)).unwrap();
    }
    wal.reclaim_through(90).unwrap();
    drop(wal);
    let (_, recs, _) = collect(dir.path(), opts(Durability::Sync), 90).unwrap();
    assert_eq!(recs.first().unwrap().0, 91);
    assert_eq!(recs.last().unwrap().0, 150);
    // Opening with an older manifest boundary must detect the missing range.
    let err = collect(dir.path(), opts(Durability::Sync), 10).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Corruption, "{err}");
}

fn write_n(dir: &Path, n: u64) {
    let (wal, _, _) = collect(dir, opts(Durability::Sync), 0).unwrap();
    for i in 1..=n {
        wal.append(RecordType::EventBatch, &payload(i)).unwrap();
    }
}

fn last_segment(dir: &Path) -> PathBuf {
    segment_files(dir).pop().unwrap()
}

#[test]
fn torn_tail_at_every_offset_recovers_exact_prefix() {
    let src = tempfile::tempdir().unwrap();
    write_n(src.path(), 5);
    let seg = last_segment(src.path());
    let full = fs::read(&seg).unwrap();
    // Frame boundaries.
    let mut bounds = vec![HEADER_LEN];
    let mut pos = HEADER_LEN;
    while pos < full.len() {
        pos += format::parse_frame(&full[pos..], format::FORMAT_VERSION)
            .unwrap()
            .encoded_len();
        bounds.push(pos);
    }
    for cut in HEADER_LEN..full.len() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(seg.file_name().unwrap());
        fs::write(&p, &full[..cut]).unwrap();
        let (wal, recs, rep) = collect(dir.path(), opts(Durability::Sync), 0).unwrap();
        let complete = bounds.iter().filter(|&&b| b <= cut).count() as u64 - 1;
        assert_eq!(recs.len() as u64, complete, "cut at {cut}");
        assert_eq!(
            rep.truncation.is_some(),
            !bounds.contains(&cut),
            "cut at {cut}"
        );
        // Appends continue with the next dense sequence number.
        assert_eq!(
            wal.append(RecordType::EventBatch, b"after").unwrap(),
            complete + 1
        );
        drop(wal);
        let (_, recs2, rep2) = collect(dir.path(), opts(Durability::Sync), 0).unwrap();
        assert_eq!(recs2.len() as u64, complete + 1);
        assert!(rep2.truncation.is_none());
    }
}

#[test]
fn mid_log_corruption_fails_closed_unless_forced() {
    let dir = tempfile::tempdir().unwrap();
    write_n(dir.path(), 5);
    let seg = last_segment(dir.path());
    let mut data = fs::read(&seg).unwrap();
    data[HEADER_LEN + FRAME_HEADER_LEN + 2] ^= 0xff; // damage record 1's payload
    fs::write(&seg, &data).unwrap();
    let err = collect(dir.path(), opts(Durability::Sync), 0).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Corruption);
    assert!(
        err.to_string().contains("followed by valid frames"),
        "{err}"
    );
    // The file must be untouched by the failed recovery.
    assert_eq!(fs::read(&seg).unwrap(), data);

    let mut o = opts(Durability::Sync);
    o.recovery = RecoveryPolicy::ForceTruncate;
    let (_, recs, rep) = collect(dir.path(), o, 0).unwrap();
    assert!(recs.is_empty());
    assert!(rep.truncation.unwrap().discarded_valid_frames);
}

#[test]
fn corruption_in_non_final_segment_is_fatal() {
    let dir = tempfile::tempdir().unwrap();
    let (wal, _, _) = collect(dir.path(), opts(Durability::Async), 0).unwrap();
    for i in 1..=200 {
        wal.append(RecordType::EventBatch, &payload(i)).unwrap();
    }
    drop(wal);
    let first = segment_files(dir.path()).remove(0);
    let mut data = fs::read(&first).unwrap();
    let n = data.len();
    data[n - 1] ^= 1;
    fs::write(&first, &data).unwrap();
    let err = collect(dir.path(), opts(Durability::Async), 0).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Corruption);
}

#[test]
fn missing_middle_segment_is_detected() {
    let dir = tempfile::tempdir().unwrap();
    let (wal, _, _) = collect(dir.path(), opts(Durability::Async), 0).unwrap();
    for i in 1..=200 {
        wal.append(RecordType::EventBatch, &payload(i)).unwrap();
    }
    drop(wal);
    let segs = segment_files(dir.path());
    fs::remove_file(&segs[1]).unwrap();
    let err = collect(dir.path(), opts(Durability::Async), 0).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Corruption);
    assert!(err.to_string().contains("gap"), "{err}");
}

#[test]
fn header_corruption_is_fatal() {
    let dir = tempfile::tempdir().unwrap();
    write_n(dir.path(), 3);
    let seg = last_segment(dir.path());
    let mut data = fs::read(&seg).unwrap();
    data[3] ^= 1;
    fs::write(&seg, &data).unwrap();
    assert_eq!(
        collect(dir.path(), opts(Durability::Sync), 0)
            .unwrap_err()
            .kind(),
        ErrorKind::Corruption
    );
}

#[test]
fn wal_behind_manifest_starts_new_segment() {
    // Models an Async-mode power loss where the WAL tail vanished after its
    // records were already flushed to segments (manifest covers through 50).
    let dir = tempfile::tempdir().unwrap();
    write_n(dir.path(), 10);
    let (wal, recs, _) = collect(dir.path(), opts(Durability::Sync), 50).unwrap();
    assert!(recs.is_empty());
    assert_eq!(wal.append(RecordType::EventBatch, b"x").unwrap(), 51);
    drop(wal);
    let (_, recs, _) = collect(dir.path(), opts(Durability::Sync), 50).unwrap();
    assert_eq!(recs.iter().map(|r| r.0).collect::<Vec<_>>(), vec![51]);
    // Later, with a newer manifest boundary, the layout still recovers.
    let (_, recs, _) = collect(dir.path(), opts(Durability::Sync), 51).unwrap();
    assert!(recs.is_empty());
}

#[test]
fn stale_tmp_files_are_removed() {
    let dir = tempfile::tempdir().unwrap();
    write_n(dir.path(), 2);
    fs::write(dir.path().join("wal-00000000000000000099.log.tmp"), b"junk").unwrap();
    let (_, recs, rep) = collect(dir.path(), opts(Durability::Sync), 0).unwrap();
    assert_eq!(recs.len(), 2);
    assert_eq!(rep.removed_tmp_files, 1);
}

#[test]
fn oversized_record_rejected_without_side_effects() {
    let dir = tempfile::tempdir().unwrap();
    let mut o = opts(Durability::Sync);
    o.max_record_bytes = 16;
    let (wal, _, _) = collect(dir.path(), o, 0).unwrap();
    let err = wal.append(RecordType::EventBatch, &[0u8; 17]).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidInput);
    assert_eq!(wal.append(RecordType::EventBatch, b"ok").unwrap(), 1);
}

fn concurrent(d: Durability) {
    let dir = tempfile::tempdir().unwrap();
    let (wal, _, _) = collect(dir.path(), opts(d), 0).unwrap();
    let wal = Arc::new(wal);
    let threads = 8;
    let per = 50u64;
    let handles: Vec<_> = (0..threads)
        .map(|t| {
            let wal = Arc::clone(&wal);
            std::thread::spawn(move || {
                (0..per)
                    .map(|i| {
                        let p = format!("t{t}-{i}");
                        let seq = wal.append(RecordType::EventBatch, p.as_bytes()).unwrap();
                        // Acknowledged => durable under Sync/GroupCommit.
                        assert!(wal.durable_seq() >= seq);
                        (seq, p)
                    })
                    .collect::<Vec<_>>()
            })
        })
        .collect();
    let mut acked: Vec<(u64, String)> = handles
        .into_iter()
        .flat_map(|h| h.join().unwrap())
        .collect();
    acked.sort();
    let total = threads * per;
    assert_eq!(acked.len() as u64, total);
    assert!(acked
        .iter()
        .enumerate()
        .all(|(i, (s, _))| *s == i as u64 + 1));
    drop(wal);
    let (_, recs, _) = collect(dir.path(), opts(d), 0).unwrap();
    let recs: Vec<(u64, String)> = recs
        .into_iter()
        .map(|(s, p)| (s, String::from_utf8(p).unwrap()))
        .collect();
    assert_eq!(recs, acked);
}

#[test]
fn concurrent_sync_appends() {
    concurrent(Durability::Sync);
}

#[test]
fn concurrent_group_commit_appends() {
    concurrent(Durability::GroupCommit {
        max_delay: Duration::from_millis(1),
    });
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(32))]
    #[test]
    fn random_truncation_recovers_prefix(
        payloads in proptest::collection::vec(proptest::collection::vec(any::<u8>(), 0..300), 1..12),
        cut_frac in 0.0f64..1.0,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let mut o = opts(Durability::Async);
        o.segment_max_bytes = 1 << 20;
        let (wal, _, _) = collect(dir.path(), o.clone(), 0).unwrap();
        for p in &payloads {
            wal.append(RecordType::EventBatch, p).unwrap();
        }
        wal.sync().unwrap();
        drop(wal);
        let seg = last_segment(dir.path());
        let data = fs::read(&seg).unwrap();
        let cut = HEADER_LEN + ((data.len() - HEADER_LEN) as f64 * cut_frac) as usize;
        fs::write(&seg, &data[..cut]).unwrap();
        let (_, recs, _) = collect(dir.path(), o, 0).unwrap();
        prop_assert!(recs.len() <= payloads.len());
        for (i, (seq, p)) in recs.iter().enumerate() {
            prop_assert_eq!(*seq, i as u64 + 1);
            prop_assert_eq!(p, &payloads[i]);
        }
    }
}

/// Power loss with out-of-order persistence (WAL v2): an un-synced frame is
/// lost while a later un-synced frame survives. Recovery must truncate (no
/// acknowledged record can be affected), not fail closed.
#[test]
fn reordered_unsynced_tail_is_truncated() {
    let dir = tempfile::tempdir().unwrap();
    let (wal, _, _) = collect(dir.path(), opts(Durability::Sync), 0).unwrap();
    for i in 1..=3 {
        wal.append(RecordType::EventBatch, &payload(i)).unwrap(); // synced
    }
    drop(wal);
    // Simulate two more async appends that were never fsynced.
    let mut o = opts(Durability::Async);
    o.segment_max_bytes = 1 << 20;
    let (wal, _, _) = collect(dir.path(), o.clone(), 0).unwrap();
    wal.append(RecordType::EventBatch, &payload(4)).unwrap();
    wal.append(RecordType::EventBatch, &payload(5)).unwrap();
    std::mem::forget(wal); // no close-time sync
    let seg = last_segment(dir.path());
    let mut data = fs::read(&seg).unwrap();
    // Locate frame 4 and zero it (lost sector); frame 5 survives.
    let mut pos = HEADER_LEN;
    for _ in 1..=3 {
        pos += format::parse_frame(&data[pos..], 2).unwrap().encoded_len();
    }
    let f4 = format::parse_frame(&data[pos..], 2).unwrap();
    assert_eq!((f4.seq, f4.synced_through), (4, Some(3)));
    let len4 = f4.encoded_len();
    data[pos..pos + len4].fill(0);
    fs::write(&seg, &data).unwrap();

    let (_, recs, rep) = collect(dir.path(), opts(Durability::Sync), 0).unwrap();
    assert_eq!(recs.iter().map(|r| r.0).collect::<Vec<_>>(), vec![1, 2, 3]);
    let t = rep.truncation.unwrap();
    assert_eq!(t.kind, format::InvalidTail::UnsyncedReordered);
    assert!(t.discarded_valid_frames);
}

/// A v1 segment written by an older release is replayed, never appended to:
/// new records go to a fresh v2 segment; damage followed by valid frames in a
/// v1 segment still fails closed (v1 cannot prove the frames were un-synced).
#[test]
fn v1_segments_are_read_and_not_appended_to() {
    let dir = tempfile::tempdir().unwrap();
    let v1 = |frames: &[(u64, &[u8])]| {
        let mut b = format::encode_header(&format::SegmentHeader {
            base_seq: 1,
            created_ms: 0,
            version: 1,
            encryption: None,
        });
        for (seq, p) in frames {
            b.extend(format::encode_frame_v1(RecordType::EventBatch, *seq, p));
        }
        b
    };
    let seg = dir.path().join(format::segment_file_name(1));
    fs::write(&seg, v1(&[(1, b"a"), (2, b"b")])).unwrap();
    let (wal, recs, _) = collect(dir.path(), opts(Durability::Sync), 0).unwrap();
    assert_eq!(recs, vec![(1, b"a".to_vec()), (2, b"b".to_vec())]);
    assert_eq!(wal.append(RecordType::EventBatch, b"c").unwrap(), 3);
    drop(wal);
    let files = segment_files(dir.path());
    assert_eq!(files.len(), 2, "{files:?}");
    let new = fs::read(&files[1]).unwrap();
    assert_eq!(
        format::decode_header(&new, "t").unwrap().version,
        format::FORMAT_VERSION
    );
    let (_, recs, _) = collect(dir.path(), opts(Durability::Sync), 0).unwrap();
    assert_eq!(recs.len(), 3);

    let dir = tempfile::tempdir().unwrap();
    let mut data = v1(&[(1, b"a"), (2, b"b"), (3, b"c")]);
    data[HEADER_LEN + 17] ^= 0xff; // damage record 1's payload
    fs::write(dir.path().join(format::segment_file_name(1)), &data).unwrap();
    let err = collect(dir.path(), opts(Durability::Sync), 0).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Corruption);
}

fn fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/wal-v2")
}

fn fixture_payload(i: u64) -> Vec<u8> {
    format!("wal-v2 fixture record {i}").into_bytes()
}

/// Golden WAL v2 directory: one segment, records 1..=4 with `synced_through`
/// 0, 1, 2, 3 (written under `sync`). Never regenerate to fix a failure.
#[test]
fn reads_wal_v2_fixture() {
    let src = fixture_dir();
    let dir = tempfile::tempdir().unwrap();
    for f in fs::read_dir(&src).unwrap() {
        let f = f.unwrap();
        fs::copy(f.path(), dir.path().join(f.file_name())).unwrap();
    }
    let seg = dir.path().join(format::segment_file_name(1));
    let data = fs::read(&seg).unwrap();
    let h = format::decode_header(&data, "fixture").unwrap();
    assert_eq!((h.base_seq, h.version), (1, 2));
    let mut pos = HEADER_LEN;
    for i in 1..=4u64 {
        let f = format::parse_frame(&data[pos..], 2).unwrap();
        assert_eq!((f.seq, f.synced_through), (i, Some(i - 1)));
        assert_eq!(f.payload, fixture_payload(i).as_slice());
        pos += f.encoded_len();
    }
    assert_eq!(pos, data.len());
    let (_, recs, rep) = collect(dir.path(), opts(Durability::Sync), 0).unwrap();
    assert_eq!(
        recs,
        (1..=4).map(|i| (i, fixture_payload(i))).collect::<Vec<_>>()
    );
    assert!(rep.truncation.is_none());
}

/// One-off generator for `tests/fixtures/wal-v2` (refuses to overwrite).
#[test]
#[ignore = "writes tests/fixtures/wal-v2; run once when introducing the format"]
fn generate_wal_v2_fixture() {
    let out = fixture_dir();
    assert!(!out.exists(), "fixture exists; never regenerate it");
    let tmp = tempfile::tempdir().unwrap();
    let o = WalOptions {
        format_version: 2,
        ..opts(Durability::Sync)
    };
    let (wal, _, _) = collect(tmp.path(), o, 0).unwrap();
    for i in 1..=4 {
        wal.append(RecordType::EventBatch, &fixture_payload(i))
            .unwrap();
    }
    drop(wal);
    fs::create_dir_all(&out).unwrap();
    fs::copy(
        tmp.path().join(format::segment_file_name(1)),
        out.join(format::segment_file_name(1)),
    )
    .unwrap();
}

/// Records of any type, for the v3 tests.
type TypedRecords = Vec<(u64, RecordType, Vec<u8>)>;

fn collect_typed(dir: &Path, o: WalOptions) -> Result<(Wal, TypedRecords)> {
    let mut out = Vec::new();
    let (wal, _) = Wal::open(dir, o, 0, |seq, t, p| {
        out.push((seq, t, p.to_vec()));
        Ok(())
    })?;
    Ok((wal, out))
}

fn v3_fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/wal-v3")
}

/// Records of the v3 fixture: one of each record type.
fn v3_fixture_records() -> TypedRecords {
    [
        RecordType::EventBatch,
        RecordType::IdempotentEventBatch,
        RecordType::ColumnarEventBatch,
        RecordType::IdempotentColumnarEventBatch,
    ]
    .into_iter()
    .zip(1u64..)
    .map(|(t, i)| (i, t, format!("wal-v3 fixture record {i}").into_bytes()))
    .collect()
}

/// Golden WAL v3 directory: one segment, records 1..=4 of types 1..=4,
/// `synced_through` 0..=3. Never regenerate to fix a failure.
#[test]
fn reads_wal_v3_fixture() {
    let dir = tempfile::tempdir().unwrap();
    for f in fs::read_dir(v3_fixture_dir()).unwrap() {
        let f = f.unwrap();
        fs::copy(f.path(), dir.path().join(f.file_name())).unwrap();
    }
    let data = fs::read(dir.path().join(format::segment_file_name(1))).unwrap();
    assert_eq!(format::decode_header(&data, "fixture").unwrap().version, 3);
    let (_, recs) = collect_typed(dir.path(), opts(Durability::Sync)).unwrap();
    assert_eq!(recs, v3_fixture_records());
}

/// One-off generator for `tests/fixtures/wal-v3` (refuses to overwrite).
#[test]
#[ignore = "writes tests/fixtures/wal-v3; run once when introducing the format"]
fn generate_wal_v3_fixture() {
    let out = v3_fixture_dir();
    assert!(!out.exists(), "fixture exists; never regenerate it");
    let tmp = tempfile::tempdir().unwrap();
    let o = WalOptions {
        format_version: 3,
        ..opts(Durability::Sync)
    };
    let (wal, _) = collect_typed(tmp.path(), o).unwrap();
    for (_, t, p) in v3_fixture_records() {
        wal.append(t, &p).unwrap();
    }
    drop(wal);
    fs::create_dir_all(&out).unwrap();
    fs::copy(
        tmp.path().join(format::segment_file_name(1)),
        out.join(format::segment_file_name(1)),
    )
    .unwrap();
}

/// Writing v2 (rollback window): only v2 record types, v2 segments. Switching
/// to v3 starts a new segment; both are read back in order.
#[test]
fn format_version_2_rollback_window_and_upgrade() {
    let dir = tempfile::tempdir().unwrap();
    let v2 = WalOptions {
        format_version: 2,
        ..opts(Durability::Sync)
    };
    let (wal, _) = collect_typed(dir.path(), v2.clone()).unwrap();
    wal.append(RecordType::EventBatch, b"one").unwrap();
    let err = wal
        .append(RecordType::ColumnarEventBatch, b"x")
        .unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidInput, "{err}");
    drop(wal);
    let files = segment_files(dir.path());
    assert_eq!(
        format::decode_header(&fs::read(&files[0]).unwrap(), "t")
            .unwrap()
            .version,
        2
    );
    // Upgrade: v3 is written to a new segment.
    let (wal, recs) = collect_typed(dir.path(), opts(Durability::Sync)).unwrap();
    assert_eq!(recs.len(), 1);
    assert_eq!(
        wal.append(RecordType::ColumnarEventBatch, b"two").unwrap(),
        2
    );
    drop(wal);
    let files = segment_files(dir.path());
    assert_eq!(files.len(), 2);
    assert_eq!(
        format::decode_header(&fs::read(&files[1]).unwrap(), "t")
            .unwrap()
            .version,
        3
    );
    // A v2-only reader configuration still reads everything (reading is not
    // limited by the write version) but appends to a new v2 segment.
    let (wal, recs) = collect_typed(dir.path(), v2).unwrap();
    assert_eq!(
        recs.iter().map(|r| (r.0, r.1)).collect::<Vec<_>>(),
        vec![
            (1, RecordType::EventBatch),
            (2, RecordType::ColumnarEventBatch)
        ]
    );
    assert_eq!(wal.append(RecordType::EventBatch, b"three").unwrap(), 3);
    drop(wal);
    assert_eq!(segment_files(dir.path()).len(), 3);
    // Out-of-range write versions are refused.
    for bad in [1, 4] {
        let o = WalOptions {
            format_version: bad,
            ..opts(Durability::Sync)
        };
        assert!(collect_typed(dir.path(), o).is_err(), "{bad}");
    }
}

/// A checksum-valid columnar record inside a v2 segment cannot have been
/// written by StrataDB: replay fails closed.
#[test]
fn columnar_record_in_a_v2_segment_is_corruption() {
    let dir = tempfile::tempdir().unwrap();
    let mut b = format::encode_header(&format::SegmentHeader {
        base_seq: 1,
        created_ms: 0,
        version: 2,
        encryption: None,
    });
    let payload = b"columnar";
    let mut frame = vec![0u8; FRAME_HEADER_LEN];
    format::encode_frame_into(
        &mut frame,
        RecordType::ColumnarEventBatch,
        1,
        0,
        payload.len() as u32,
        crc32c(payload),
    );
    b.extend_from_slice(&frame);
    b.extend_from_slice(payload);
    fs::write(dir.path().join(format::segment_file_name(1)), b).unwrap();
    let err = collect_typed(dir.path(), opts(Durability::Sync)).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Corruption, "{err}");
    assert!(err.to_string().contains("in a v2 segment"), "{err}");
}

fn keyring(dir: &Path) -> Arc<stratadb_crypto::Keyring> {
    let p = stratadb_crypto::StaticKeyProvider(stratadb_crypto::SecretKey::from_bytes([4; 32]));
    Arc::new(stratadb_crypto::Keyring::create(dir, &p).unwrap())
}

fn enc_opts(keys: &Arc<stratadb_crypto::Keyring>) -> WalOptions {
    WalOptions {
        keys: Some(Arc::clone(keys)),
        ..opts(Durability::Sync)
    }
}

/// Encrypted WAL: payloads never appear in clear, replay decrypts them, every
/// process starts a fresh segment (fresh frame key), and a missing key or a
/// tampered ciphertext fails closed.
#[test]
fn encrypted_wal_round_trip() {
    let kdir = tempfile::tempdir().unwrap();
    let keys = keyring(kdir.path());
    let dir = tempfile::tempdir().unwrap();
    for round in 0..3u64 {
        let (wal, recs, _) = collect(dir.path(), enc_opts(&keys), 0).unwrap();
        assert_eq!(recs.len() as u64, round * 5);
        for (i, (seq, p)) in recs.iter().enumerate() {
            assert_eq!((*seq, p.clone()), (i as u64 + 1, payload(i as u64 + 1)));
        }
        for i in 1..=5 {
            wal.append(RecordType::EventBatch, &payload(round * 5 + i))
                .unwrap();
        }
    }
    let files = segment_files(dir.path());
    assert_eq!(files.len(), 3, "one new segment per process: {files:?}");
    for f in &files {
        let data = fs::read(f).unwrap();
        let h = format::decode_header(&data, "t").unwrap();
        assert!(h.encryption.is_some());
        assert!(
            !data.windows(9).any(|w| w == b"record-1-"),
            "plaintext payload on disk"
        );
    }
    // No key: refuse to open (never treat ciphertext as data).
    let err = collect(dir.path(), opts(Durability::Sync), 0).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::PermissionDenied, "{err}");
    // Another keyring (other DEKs): the DEK id may exist but authentication fails.
    let other_dir = tempfile::tempdir().unwrap();
    let other = keyring(other_dir.path());
    let err = collect(dir.path(), enc_opts(&other), 0).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Corruption, "{err}");
    // Tampering with a ciphertext byte (and fixing up the CRC) is detected.
    let seg = &files[0];
    let mut data = fs::read(seg).unwrap();
    let hl = format::decode_header(&data, "t").unwrap().len();
    let f = format::parse_frame(&data[hl..], 2).unwrap();
    let (plen, st) = (f.payload.len(), f.synced_through.unwrap());
    data[hl + FRAME_HEADER_LEN] ^= 1;
    let crc = crc32c(&data[hl + FRAME_HEADER_LEN..hl + FRAME_HEADER_LEN + plen]);
    let mut frame = data[hl..hl + FRAME_HEADER_LEN + plen].to_vec();
    format::encode_frame_into(&mut frame, RecordType::EventBatch, 1, st, plen as u32, crc);
    data[hl..hl + FRAME_HEADER_LEN].copy_from_slice(&frame[..FRAME_HEADER_LEN]);
    fs::write(seg, &data).unwrap();
    let err = collect(dir.path(), enc_opts(&keys), 0).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Corruption, "{err}");
}

/// The reordered-un-synced-tail rule (WAL v2) works on encrypted segments.
#[test]
fn encrypted_reordered_tail_is_truncated() {
    let kdir = tempfile::tempdir().unwrap();
    let keys = keyring(kdir.path());
    let dir = tempfile::tempdir().unwrap();
    let mut o = enc_opts(&keys);
    o.durability = Durability::Async;
    o.segment_max_bytes = 1 << 20;
    let (wal, _, _) = collect(dir.path(), o, 0).unwrap();
    for i in 1..=4 {
        wal.append(RecordType::EventBatch, &payload(i)).unwrap();
    }
    wal.sync().unwrap();
    wal.append(RecordType::EventBatch, &payload(5)).unwrap();
    wal.append(RecordType::EventBatch, &payload(6)).unwrap();
    std::mem::forget(wal);
    let seg = last_segment(dir.path());
    let mut data = fs::read(&seg).unwrap();
    let mut pos = format::decode_header(&data, "t").unwrap().len();
    for _ in 1..=4 {
        pos += format::parse_frame(&data[pos..], 2).unwrap().encoded_len();
    }
    let n5 = format::parse_frame(&data[pos..], 2).unwrap().encoded_len();
    data[pos..pos + n5].fill(0); // frame 5 lost, frame 6 survived
    fs::write(&seg, &data).unwrap();
    let (_, recs, rep) = collect(dir.path(), enc_opts(&keys), 0).unwrap();
    assert_eq!(
        recs.iter().map(|r| r.0).collect::<Vec<_>>(),
        vec![1, 2, 3, 4]
    );
    assert_eq!(
        rep.truncation.unwrap().kind,
        format::InvalidTail::UnsyncedReordered
    );
}

/// Group commit is adaptive (spec STRATA-SYS-07-004).
mod adaptive_group_commit {
    use super::*;
    use std::cell::Cell;
    use std::sync::atomic::AtomicBool;
    use std::sync::Barrier;

    fn wal(dir: &Path, max_delay: Duration, adaptive: bool, group_bytes: u64) -> Wal {
        let o = WalOptions {
            durability: Durability::GroupCommit { max_delay },
            segment_max_bytes: 64 << 20,
            adaptive_group_delay: adaptive,
            group_bytes,
            ..opts(Durability::Sync)
        };
        collect(dir, o, 0).unwrap().0
    }

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    /// The state a leader finds, and the appends that follow.
    #[derive(Clone, Copy)]
    struct Load {
        /// Estimates: fsync latency, time between appends.
        sync: Duration,
        interarrival: Duration,
        last_group: u64,
        /// One record of `bytes` arrives every `gap`.
        gap: Duration,
        bytes: u64,
    }

    /// How long a leader waits under `load`, and how often. The clock and the
    /// appends are simulated, so the result does not depend on the machine.
    fn gather(w: &Wal, max_delay: Duration, load: Load) -> (Duration, u32) {
        let (t0, clock) = (Instant::now(), Cell::new(Duration::ZERO));
        let mut g = w.inner.lock();
        g.group = GroupStats {
            sync_ns: load.sync.as_nanos() as f64,
            interarrival_ns: load.interarrival.as_nanos() as f64,
            last_group: load.last_group,
            pending_bytes: load.bytes,
            ..GroupStats::default()
        };
        // The leader's own record is written.
        let written = std::mem::replace(&mut g.written_seq, 1);
        let mut waits = 0;
        let waited = w.gather_with(
            &mut g,
            max_delay,
            || t0 + clock.get(),
            |g, deadline| {
                assert!(g.group.gathering, "appends would not wake the leader");
                assert!(deadline <= t0 + max_delay);
                waits += 1;
                let next = clock.get() + load.gap;
                if t0 + next >= deadline {
                    clock.set(deadline - t0);
                    return true;
                }
                clock.set(next);
                g.written_seq += 1;
                g.group.pending_bytes += load.bytes;
                false
            },
        );
        assert!(!g.group.gathering);
        g.written_seq = written;
        (waited, waits)
    }

    #[test]
    fn a_leader_waits_exactly_as_long_as_its_group_is_worth() {
        let dir = tempfile::tempdir().unwrap();
        let w = wal(dir.path(), ms(5), true, 1000);
        // Many writers, a fast device, and a group that never completes.
        let busy = Load {
            sync: ms(3),
            interarrival: Duration::from_micros(100),
            last_group: 1_000_000,
            gap: ms(1),
            bytes: 1,
        };
        assert_eq!(gather(&w, ms(5), busy), (ms(3), 3), "one fsync");
        let slow = Load {
            sync: ms(20),
            ..busy
        };
        assert_eq!(gather(&w, ms(5), slow), (ms(5), 5), "at most max_delay");
        // However many appends wake it, the deadline does not move.
        let flood = Load {
            gap: Duration::from_micros(1),
            bytes: 0,
            ..slow
        };
        assert_eq!(gather(&w, ms(5), flood), (ms(5), 5000));
        // Complete: the writers of the last group are back (3 with its own).
        let back = Load {
            last_group: 3,
            ..slow
        };
        assert_eq!(gather(&w, ms(5), back), (ms(2), 2));
        // Complete: `group_bytes` are pending.
        let bytes = Load { bytes: 300, ..slow };
        assert_eq!(gather(&w, ms(5), bytes), (ms(3), 3));
        // Nothing to wait for.
        for none in [
            Load {
                interarrival: ms(21),
                ..slow
            },
            Load {
                sync: Duration::ZERO,
                ..slow
            },
            Load {
                last_group: 1,
                ..slow
            },
        ] {
            assert_eq!(gather(&w, ms(5), none), (Duration::ZERO, 0));
        }
        assert_eq!(gather(&w, Duration::ZERO, slow), (Duration::ZERO, 0));
        // The old behaviour: always the full delay.
        let dir = tempfile::tempdir().unwrap();
        let w = wal(dir.path(), ms(5), false, 1000);
        for load in [busy, slow, back, bytes] {
            assert_eq!(gather(&w, ms(5), load).0, ms(5));
        }
    }

    #[test]
    fn a_full_group_is_flushed_before_the_delay_expires() {
        let dir = tempfile::tempdir().unwrap();
        // The estimates ask for a wait of 5 s, the byte threshold for none.
        let w = wal(dir.path(), ms(5000), true, 1);
        let load = Load {
            sync: ms(5000),
            interarrival: ms(1),
            last_group: 100,
            gap: ms(1),
            bytes: 1,
        };
        assert_eq!(gather(&w, ms(5000), load), (Duration::ZERO, 0));
    }

    /// The one check that needs real time: the leader of a commit waits on the
    /// real clock and condition variable, and no longer than the configured
    /// delay. It is compared with a plain timed wait measured in turn with it.
    /// Load only makes waits longer, so one round in which the machine kept up
    /// is enough, while a leader that always waits too long never passes.
    #[test]
    fn the_real_wait_ends_at_the_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let w = wal(dir.path(), ms(5), false, 1 << 20);
        let (lock, cv) = (Mutex::new(()), Condvar::new());
        let (mut plain, mut leader) = (Duration::MAX, Duration::MAX);
        for _ in 0..500 {
            let t = Instant::now();
            assert!(cv.wait_until(&mut lock.lock(), t + ms(5)).timed_out());
            plain = plain.min(t.elapsed());
            let before = w.metrics().group_delay_seconds.sum;
            w.append(RecordType::EventBatch, b"r").unwrap();
            let waited = w.metrics().group_delay_seconds.sum - before;
            let waited = Duration::from_secs_f64(waited);
            assert!(waited >= ms(5), "{waited:?}");
            leader = leader.min(waited);
            if leader < plain + ms(2) {
                return;
            }
        }
        panic!("leader waited {leader:?} at best, a plain timed wait {plain:?}");
    }

    /// An append wakes the waiting leader, which finds its group complete.
    /// Otherwise it would sleep until the deadline, a minute later.
    #[test]
    fn an_append_ends_the_wait_of_the_leader() {
        let dir = tempfile::tempdir().unwrap();
        let w = wal(dir.path(), ms(60_000), true, 1 << 20);
        w.inner.lock().group = GroupStats {
            sync_ns: 60e9,
            interarrival_ns: 1e6,
            last_group: 2,
            ..GroupStats::default()
        };
        std::thread::scope(|s| {
            let leader = s.spawn(|| w.append(RecordType::EventBatch, b"1"));
            while !w.inner.lock().group.gathering && !leader.is_finished() {
                std::thread::sleep(Duration::from_micros(100));
            }
            w.append(RecordType::EventBatch, b"2").unwrap();
            leader.join().unwrap().unwrap();
        });
        let m = w.metrics();
        assert_eq!((m.group_size.count, m.group_size.sum), (1, 2.0));
        assert!(m.group_delay_seconds.sum < 60.0);
    }

    #[test]
    fn a_lone_writer_does_not_wait_for_a_group() {
        let delay = ms(40);
        let n = 12;
        let waited = |adaptive| {
            let dir = tempfile::tempdir().unwrap();
            let w = wal(dir.path(), delay, adaptive, 1 << 20);
            for i in 0..n {
                let seq = w
                    .append(RecordType::EventBatch, format!("r{i}").as_bytes())
                    .unwrap();
                assert!(w.durable_seq() >= seq);
            }
            let m = w.metrics().group_delay_seconds;
            assert_eq!(m.count, n);
            m.sum
        };
        // Fixed delay: every commit waits 40 ms for writers that never come.
        assert!(waited(false) >= 0.040 * n as f64);
        // Adaptive: a lone writer's appends are further apart than an fsync
        // takes, however slow the machine is, so there is no wait at all.
        assert_eq!(waited(true), 0.0);
    }

    /// Records written while an fsync runs share the next one. The test plays
    /// the leader of the running fsync, so every round has the same groups.
    #[test]
    fn records_written_during_an_fsync_share_the_next_one() {
        let dir = tempfile::tempdir().unwrap();
        let w = wal(dir.path(), ms(5), true, 1 << 20);
        let (threads, rounds) = (8, 40);
        let turn = Barrier::new(threads as usize + 1);
        // Nothing may panic between two turns: the others would wait forever.
        let failed = AtomicBool::new(false);
        let seen: Vec<_> = std::thread::scope(|s| {
            let writers: Vec<_> = (0..threads)
                .map(|t| {
                    let (w, turn, failed) = (&w, &turn, &failed);
                    s.spawn(move || {
                        let mut durable = 0;
                        for i in 0..rounds {
                            turn.wait();
                            let r = w.append(RecordType::EventBatch, format!("{t}-{i}").as_bytes());
                            let ok = r.is_ok_and(|seq| w.durable_seq() >= seq);
                            durable += u64::from(ok);
                            failed.fetch_or(!ok, Ordering::Relaxed);
                            turn.wait();
                        }
                        durable
                    })
                })
                .collect();
            let seen = (1..=rounds)
                .map(|round| {
                    w.inner.lock().syncing = true;
                    turn.wait();
                    while w.last_seq() < round * threads && !failed.load(Ordering::Relaxed) {
                        std::thread::sleep(Duration::from_micros(100));
                    }
                    let before = w.durable_seq();
                    w.inner.lock().syncing = false;
                    w.publish();
                    turn.wait();
                    let m = w.metrics().group_size;
                    (before, m.count, m.sum as u64)
                })
                .collect();
            for h in writers {
                assert_eq!(h.join().unwrap(), rounds, "acknowledged => durable");
            }
            seen
        });
        for (round, seen) in (1..).zip(seen) {
            let written = round * threads;
            assert_eq!(seen, (written - threads, round, written), "one fsync");
        }
        // The commits leave behind what the next leader decides on.
        let g = w.inner.lock();
        assert_eq!((g.group.last_group, g.group.pending_bytes), (threads, 0));
        assert!(g.group.sync_ns > 0.0 && g.group.interarrival_ns > 0.0);
    }

    /// The same with writers and leaders running freely. How they meet depends
    /// on the machine; what each of them may rely on does not.
    #[test]
    fn free_running_writers_are_durable_and_synced_once() {
        let dir = tempfile::tempdir().unwrap();
        let w = wal(dir.path(), ms(5), true, 1 << 20);
        let (threads, per) = (8, 40);
        std::thread::scope(|s| {
            for t in 0..threads {
                let w = &w;
                s.spawn(move || {
                    for i in 0..per {
                        let seq = w
                            .append(RecordType::EventBatch, format!("t{t}-{i}").as_bytes())
                            .unwrap();
                        assert!(w.durable_seq() >= seq, "acknowledged => durable");
                    }
                });
            }
        });
        let m = w.metrics();
        assert_eq!(m.group_size.sum, f64::from(threads * per), "synced once");
        assert_eq!(m.group_delay_seconds.count, m.group_size.count);
        assert_eq!(w.durable_seq(), w.last_seq());
    }
}

/// Reopening an encrypted WAL starts a new segment. The previous one is
/// fsynced first (it may hold bytes a killed process never synced), and that
/// is the only extra fsync.
#[test]
fn a_new_segment_at_open_syncs_the_previous_one_once() {
    let kdir = tempfile::tempdir().unwrap();
    let keys = keyring(kdir.path());
    let dir = tempfile::tempdir().unwrap();
    let syncs_at_open = |records: u64| {
        let io: Arc<dyn IoEngine> = Arc::new(stratadb_common::io::PreadEngine::new(16));
        let o = WalOptions {
            io: Some(Arc::clone(&io)),
            ..enc_opts(&keys)
        };
        let (wal, recs, _) = collect(dir.path(), o, 0).unwrap();
        assert_eq!(recs.len() as u64, records);
        (wal, io.stats().syncs)
    };
    let (wal, syncs) = syncs_at_open(0);
    assert_eq!(syncs, 1, "the new segment's header");
    wal.append(RecordType::EventBatch, b"one").unwrap();
    drop(wal);
    let (wal, syncs) = syncs_at_open(1);
    assert_eq!(syncs, 2, "the previous segment and the new header");
    drop(wal);
    // The last segment is empty now: it is replaced, nothing to sync.
    let (_, syncs) = syncs_at_open(1);
    assert_eq!(syncs, 1);
}

/// A WAL whose last segment is empty is reopened under a new key or format
/// version: the new segment has the same name and replaces it. Reclamation
/// must not take it for a closed one and delete the active file.
#[test]
fn reclaim_never_deletes_a_segment_that_replaced_an_empty_one() {
    let kdir = tempfile::tempdir().unwrap();
    let keys = keyring(kdir.path());
    let v2 = WalOptions {
        format_version: 2,
        ..opts(Durability::Sync)
    };
    for (first, then) in [
        (enc_opts(&keys), enc_opts(&keys)),
        (v2, opts(Durability::Sync)),
    ] {
        let dir = tempfile::tempdir().unwrap();
        drop(collect(dir.path(), first, 0).unwrap());
        let (wal, _, _) = collect(dir.path(), then.clone(), 0).unwrap();
        wal.append(RecordType::EventBatch, b"flushed").unwrap();
        wal.reclaim_through(1).unwrap();
        wal.append(RecordType::EventBatch, b"acknowledged").unwrap();
        drop(wal);
        let (_, recs, _) = collect(dir.path(), then, 1).unwrap();
        assert_eq!(recs, vec![(2, b"acknowledged".to_vec())]);
    }
}

/// A segment that cannot be deleted stays listed and is retried; the others
/// of the batch are still deleted, and the WAL reopens with the hole.
#[test]
fn reclaim_retries_a_failed_deletion_and_continues_with_the_rest() {
    let dir = tempfile::tempdir().unwrap();
    let (wal, _, _) = collect(dir.path(), opts(Durability::Async), 0).unwrap();
    for i in 1..=300 {
        wal.append(RecordType::EventBatch, &payload(i)).unwrap();
    }
    let segs = segment_files(dir.path());
    assert!(segs.len() >= 4, "{segs:?}");
    // A directory in place of the oldest segment makes its deletion fail.
    let oldest = fs::read(&segs[0]).unwrap();
    fs::remove_file(&segs[0]).unwrap();
    fs::create_dir(&segs[0]).unwrap();
    for _ in 0..2 {
        let err = wal.reclaim_through(300).unwrap_err();
        assert!(err.to_string().contains(segs[0].to_str().unwrap()), "{err}");
        assert_eq!(segment_files(dir.path()), segs[segs.len() - 1..]);
        assert_eq!(wal.stats().segments, 2, "the undeleted one and the active");
    }
    fs::remove_dir(&segs[0]).unwrap();
    fs::write(&segs[0], &oldest).unwrap();
    // Recovery accepts the oldest segment, the hole and the active one.
    wal.sync().unwrap();
    let (_, recs, _) = collect(dir.path(), opts(Durability::Async), 300).unwrap();
    assert!(recs.is_empty());
    assert_eq!(wal.reclaim_through(300).unwrap(), 1);
    assert_eq!(segment_files(dir.path()), segs[segs.len() - 1..]);
    assert_eq!(wal.stats().segments, 1);
}

/// The tail that recovery refuses to truncate can be inspected without
/// changing anything, then discarded after a copy was saved.
#[test]
fn damaged_tail_is_inspected_saved_and_discarded() {
    let dir = tempfile::tempdir().unwrap();
    write_n(dir.path(), 5);
    let keep = Wal::inspect_tail(dir.path(), None, 0).unwrap();
    assert!(keep.is_none(), "{keep:?}");
    let seg = last_segment(dir.path());
    let mut data = fs::read(&seg).unwrap();
    let mut offsets = vec![HEADER_LEN];
    for _ in 1..=5 {
        let at = offsets[offsets.len() - 1];
        let f = format::parse_frame(&data[at..], format::FORMAT_VERSION).unwrap();
        offsets.push(at + f.encoded_len());
    }
    data[offsets[2] + FRAME_HEADER_LEN] ^= 1; // record 3
    fs::write(&seg, &data).unwrap();
    let err = collect(dir.path(), opts(Durability::Sync), 0).unwrap_err();
    assert!(err.to_string().contains("strata wal truncate-damaged"));

    let t = Wal::inspect_tail(dir.path(), None, 0).unwrap().unwrap();
    assert_eq!(t.segment, seg);
    assert_eq!(t.offset, offsets[2] as u64);
    assert_eq!(t.bytes, (data.len() - offsets[2]) as u64);
    assert_eq!(t.expected_seq, 3);
    assert_eq!(t.kind, InvalidTail::PossiblyDurableDamage);
    let want: Vec<TailRecord> = [(4, 3), (5, 4)]
        .map(|(seq, i)| TailRecord {
            seq,
            offset: offsets[i] as u64,
            bytes: (offsets[i + 1] - offsets[i]) as u64,
            record_type: 1,
        })
        .into();
    assert_eq!(t.records().unwrap(), want);
    assert_eq!(fs::read(&seg).unwrap(), data, "inspection changes nothing");

    // Never overwrites a file, and then leaves the segment alone.
    let other = tempfile::tempdir().unwrap();
    let saved = other.path().join("tail");
    fs::write(&saved, b"keep").unwrap();
    assert_eq!(
        t.discard(&saved).unwrap_err().kind(),
        ErrorKind::InvalidInput
    );
    assert_eq!(fs::read(&seg).unwrap(), data);
    fs::remove_file(&saved).unwrap();

    t.discard(&saved).unwrap();
    assert_eq!(fs::read(&seg).unwrap(), data[..offsets[2]]);
    assert_eq!(fs::read(&saved).unwrap(), data[offsets[2]..]);
    let (wal, recs, rep) = collect(dir.path(), opts(Durability::Sync), 0).unwrap();
    assert_eq!(recs.iter().map(|r| r.0).collect::<Vec<_>>(), vec![1, 2]);
    assert!(rep.truncation.is_none());
    assert_eq!(wal.append(RecordType::EventBatch, b"next").unwrap(), 3);
    // The inspection is stale once the file has changed.
    assert_eq!(
        t.discard(&other.path().join("again")).unwrap_err().kind(),
        ErrorKind::Unavailable
    );
}

/// Damage outside the last segment is not a tail to discard.
#[test]
fn inspection_refuses_damage_in_a_non_final_segment() {
    let dir = tempfile::tempdir().unwrap();
    write_n(dir.path(), 200);
    let first = segment_files(dir.path()).remove(0);
    let mut data = fs::read(&first).unwrap();
    data[HEADER_LEN + FRAME_HEADER_LEN] ^= 1;
    fs::write(&first, &data).unwrap();
    let err = Wal::inspect_tail(dir.path(), None, 0).unwrap_err();
    assert!(err.to_string().contains("non-final"), "{err}");
}
