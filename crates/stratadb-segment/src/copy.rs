//! Moving a segment to another data key without touching its contents
//! (ADR-0070): the stored bytes are copied, not decoded and built again, so
//! rows, sequence numbers, idempotency keys, filters and statistics stay
//! exactly as they are, whatever the current settings would build.

use super::*;

/// What [`SegmentReader::copy_sealed`] wrote.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CopiedSegment {
    pub file_bytes: u64,
    pub footer_crc: u32,
}

impl SegmentReader {
    /// The data key this file is sealed with; `None` for a plaintext one.
    pub fn data_key(&self) -> Option<u32> {
        match &self.file {
            Source::Plain(_) => None,
            Source::Sealed(s) => Some(s.header().dek_id),
        }
    }

    /// Write this segment to `path` as segment `segment_id`, sealed with the
    /// active data key of `keys`, as durably as [`write_segment`]. Only the id
    /// (the first field of the footer in every format version) and the footer's
    /// checksum differ from the source. The format version stays the same too.
    ///
    /// The segment is held in memory twice meanwhile.
    pub fn copy_sealed(
        &self,
        io: &dyn stratadb_common::io::IoEngine,
        path: &Path,
        segment_id: u64,
        keys: &stratadb_crypto::Keyring,
    ) -> Result<CopiedSegment> {
        let len =
            usize::try_from(self.file_len).map_err(|_| Error::internal("segment too large"))?;
        let mut bytes = self.file.read_vec(0, len)?;
        // Opening checked the trailer; a plaintext file may have changed since.
        let changed = || Error::corruption(self.loc(), "file changed while it was copied");
        let trailer = len - TRAILER_LEN;
        let word = |at: usize| -> [u8; 4] { std::array::from_fn(|i| bytes[at + i]) };
        let footer_len = u32::from_le_bytes(word(trailer)) as usize;
        let footer = trailer
            .checked_sub(footer_len)
            .filter(|at| *at >= HEADER_LEN && footer_len >= 8)
            .ok_or_else(changed)?;
        if crc32c(&bytes[footer..trailer]) != self.footer_crc {
            return Err(changed());
        }
        bytes[footer..footer + 8].copy_from_slice(&segment_id.to_le_bytes());
        let footer_crc = crc32c(&bytes[footer..trailer]);
        bytes[trailer + 4..trailer + 8].copy_from_slice(&footer_crc.to_le_bytes());
        let sealed = stratadb_crypto::container::seal(
            keys,
            stratadb_crypto::container::KIND_SEGMENT,
            &bytes,
        )?;
        drop(bytes);
        stratadb_common::io::atomic_write(io, path, &sealed, "segment_copy")?;
        Ok(CopiedSegment {
            file_bytes: sealed.len() as u64,
            footer_crc,
        })
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use crate::bloom::EXT_BLOOM;

    fn keys(dir: &Path) -> stratadb_crypto::Keyring {
        let key = stratadb_crypto::SecretKey::from_bytes([3; 32]);
        stratadb_crypto::Keyring::create(dir, &stratadb_crypto::StaticKeyProvider(key)).unwrap()
    }

    /// Every byte but the id and the footer checksum is the source's, also
    /// for what this build would not write (an unknown extension), and from a
    /// plaintext source as well as from one under an older key.
    #[test]
    fn only_the_id_and_the_checksum_change() {
        let d = tempfile::tempdir().unwrap();
        let mut ring = keys(d.path());
        let io = stratadb_common::io::default_io();
        let tenant = TenantId::new("t").unwrap();
        let events: Vec<Event> = (0..5000)
            .map(|i| {
                let mut e = Event::new(tenant.clone(), i, i);
                e.body = Some(Value::from(format!("row {i} {}", i * 7919)));
                e
            })
            .collect();
        let mut plain = None;
        for sealed in [false, true] {
            let mut rows: Vec<RowRef<'_>> = events
                .iter()
                .enumerate()
                .map(|(i, e)| RowRef {
                    seq: i as u64,
                    idx: 0,
                    event: e.into(),
                })
                .collect();
            let odd = Extension {
                tag: 60_000,
                required: false,
                data: b"from a newer version".to_vec(),
            };
            let from = d.path().join(segment_file_name(7 + u64::from(sealed)));
            write_segment_sealed(
                &from,
                7,
                &tenant,
                &mut rows,
                123,
                vec![odd],
                &WriteOptions::default(),
                sealed.then_some(&ring),
            )
            .unwrap();
            let old = SegmentReader::open_with(&from, Some(&ring)).unwrap();
            assert_eq!(old.data_key(), sealed.then_some(ring.active().0));
            ring.rotate_dek(d.path()).unwrap();
            let to = d.path().join(segment_file_name(20 + u64::from(sealed)));
            let c = old.copy_sealed(&*io, &to, 20, &ring).unwrap();
            assert_eq!(std::fs::metadata(&to).unwrap().len(), c.file_bytes);

            let new = SegmentReader::open_with(&to, Some(&ring)).unwrap();
            new.verify().unwrap();
            assert_eq!(new.data_key(), Some(ring.active().0));
            assert_eq!(new.footer_crc(), c.footer_crc);
            let mut want = old.footer().clone();
            want.segment_id = 20;
            assert_eq!(new.footer(), &want);
            assert!(want.extension(60_000).is_some() && want.extension(EXT_BLOOM).is_none());
            let read = |r: &SegmentReader| r.file.read_vec(0, r.file_len() as usize).unwrap();
            let (a, b) = (read(&old), read(&new));
            assert_eq!(a.len(), b.len());
            let differ = a.iter().zip(&b).filter(|(x, y)| x != y).count();
            assert!((1..=12).contains(&differ), "{differ} bytes differ");
            // The key makes no difference to what is stored.
            assert_eq!(plain.get_or_insert(b.clone()), &b);
        }
    }
}
