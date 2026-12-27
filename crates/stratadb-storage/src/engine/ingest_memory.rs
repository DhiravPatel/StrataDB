//! Memory of an ingest request before it is a batch (ADR-0073): its body and
//! the events mapped from it, reserved in the ingest region before they are
//! allocated. The write then passes the reservation on to the memtable.

use std::time::Duration;

use stratadb_common::memory::{Accountant, MemoryTracker, Reservation as MemoryReservation};
use stratadb_schema::budget::MemoryBudget;

use super::*;

/// Reserved ahead, so that the shared counters are touched once per so many
/// bytes.
const AHEAD: u64 = 256 << 10;

/// What one request holds on the ingest region. Without a region (no
/// [`EngineOptions::memory`]) nothing is refused.
pub struct IngestBudget {
    shared: Arc<Shared>,
    held: Accountant,
    /// Bytes the caller holds besides the mapping ([`IngestBudget::hold_body`]).
    body: u64,
    mapping: u64,
    shortage: Option<Shortage>,
}

impl std::fmt::Debug for IngestBudget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IngestBudget")
            .field("body", &self.body)
            .field("mapping", &self.mapping)
            .finish_non_exhaustive()
    }
}

/// The region was full for a request that fits it: see [`IngestBudget::shortage`].
#[derive(Clone)]
pub struct Shortage {
    shared: Arc<Shared>,
    need: u64,
}

impl std::fmt::Debug for Shortage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Shortage")
            .field("need", &self.need)
            .finish_non_exhaustive()
    }
}

impl MemoryBudget for IngestBudget {
    fn hold(&mut self, bytes: usize) -> Result<usize> {
        self.mapping = bytes as u64;
        self.cover()?;
        Ok(if self.shared.ingest.tracker.is_some() {
            let more = self.held.reserved().saturating_sub(self.body);
            usize::try_from(more).unwrap_or(usize::MAX)
        } else {
            usize::MAX
        })
    }
}

impl IngestBudget {
    pub(super) fn new(shared: &Arc<Shared>) -> Self {
        Self {
            shared: Arc::clone(shared),
            held: Accountant::new(shared.ingest.tracker.clone(), AHEAD, Duration::ZERO),
            body: 0,
            mapping: 0,
            shortage: None,
        }
    }

    /// The caller holds `bytes` of request body from now on (more or less than
    /// before).
    pub fn hold_body(&mut self, bytes: usize) -> Result<()> {
        self.body = bytes as u64;
        self.cover()
    }

    fn cover(&mut self) -> Result<()> {
        let need = self.body + self.mapping;
        self.held.set_usage(need).map_err(|e| {
            self.shared.stage_refused(need, &e, || {
                self.shortage = Some(Shortage {
                    shared: Arc::clone(&self.shared),
                    need,
                });
            })
        })
    }

    /// Set after a refusal that is not for good: the region is only full now.
    pub fn shortage(&self) -> Option<Shortage> {
        self.shortage.clone()
    }

    /// Everything held, for [`Engine::write_batch_reserved`].
    pub fn into_reservation(self) -> Option<MemoryReservation> {
        self.held.into_reservation(self.body + self.mapping)
    }
}

impl Shortage {
    /// Whether there is room for the request now. If not, asks for a flush when
    /// that would make it; what other requests hold ends with them.
    pub fn is_over(&self) -> bool {
        let Some(t) = &self.shared.ingest.tracker else {
            return true;
        };
        if t.fits(self.need) {
            return true;
        }
        self.shared.flush_for(t, self.need);
        false
    }

    /// Expect the next attempt to need twice as much: it ends where the
    /// request got to, not at what it needs in all.
    pub fn after(mut self, previous: Option<&Self>) -> Self {
        if let (Some(p), Some(t)) = (previous, &self.shared.ingest.tracker) {
            let limit = t.lowest_limit().unwrap_or(u64::MAX);
            self.need = self.need.max(p.need.saturating_mul(2)).min(limit);
        }
        self
    }

    /// How long a request may wait: as long as a write may stall.
    pub fn timeout(&self) -> Duration {
        self.shared.opts.write_stall_timeout
    }

    /// The request was refused after all.
    pub fn give_up(&self) {
        self.shared
            .counters
            .rejections
            .fetch_add(1, Ordering::Relaxed);
    }
}

impl Shared {
    /// The error for a request that needs `need` bytes which were refused with
    /// `cause`; `full` runs if they fit the region, but not now.
    fn stage_refused(&self, need: u64, cause: &Error, full: impl FnOnce()) -> Error {
        let tracker = self.ingest.tracker.as_ref();
        if let Some(limit) = tracker.and_then(|t| t.lowest_limit()).filter(|l| need > *l) {
            self.counters.rejections.fetch_add(1, Ordering::Relaxed);
            return Error::limit_exceeded(format!(
                "reading the request takes more than {} of ingest memory but the limit is {}; \
                 send smaller batches",
                human(need),
                human(limit)
            ));
        }
        self.counters.stalls.fetch_add(1, Ordering::Relaxed);
        if let Some(t) = tracker {
            self.flush_for(t, need);
        }
        full();
        Error::resource_exhausted(format!(
            "ingest memory is full; retry with backoff ({})",
            cause.to_string().trim_start_matches("resource_exhausted: ")
        ))
    }

    /// Ask for a flush if what the memtables hold makes room for `need` bytes.
    fn flush_for(&self, t: &MemoryTracker, need: u64) {
        let memtables = self.ingest.held.load(Ordering::Acquire);
        if memtables > 0 && t.fits(need.saturating_sub(memtables)) {
            self.request_flush();
        }
    }
}
