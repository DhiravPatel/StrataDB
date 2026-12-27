//! Memory of a payload mapping, granted before it is taken (ADR-0073).
//!
//! The size of a payload does not bound the memory its mapping takes: an event
//! of three bytes (`{}` and a line break) becomes a few hundred, and an OTLP
//! resource is copied into every one of its records. The mappings therefore
//! count what they allocate and ask a [`MemoryBudget`] before they go past what
//! it granted. Sizes are estimates of the heap, as elsewhere (ADR-0030).

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::Rc;

use stratadb_common::{Error, Result};

use crate::event::Event;
use crate::value::Value;

/// Grants the memory that mapping a payload takes.
pub trait MemoryBudget {
    /// The mapping holds up to `bytes` in all from now on (more or less than
    /// before). Returns how many it may hold before it asks again, at least
    /// `bytes`. An error, by convention of kind `ResourceExhausted`, ends the
    /// mapping; it returns that error.
    fn hold(&mut self, bytes: usize) -> Result<usize>;
}

/// Grants everything.
#[derive(Debug, Default, Clone, Copy)]
pub struct Unlimited;

impl MemoryBudget for Unlimited {
    fn hold(&mut self, _: usize) -> Result<usize> {
        Ok(usize::MAX)
    }
}

/// The budget refused; [`Meter::take_refusal`] has its error.
#[derive(Debug)]
pub(crate) struct Refused;

impl From<Refused> for Error {
    fn from(_: Refused) -> Self {
        Error::resource_exhausted("no memory for mapping the payload")
    }
}

/// Counts what one mapping holds.
pub(crate) struct Meter<'m> {
    budget: Option<RefCell<&'m mut dyn MemoryBudget>>,
    used: Cell<usize>,
    granted: Cell<usize>,
    refused: Cell<bool>,
    refusal: Cell<Option<Error>>,
}

impl std::fmt::Debug for Meter<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Meter")
            .field("used", &self.used)
            .finish_non_exhaustive()
    }
}

impl<'m> Meter<'m> {
    pub(crate) fn new(budget: &'m mut dyn MemoryBudget) -> Rc<Self> {
        Rc::new(Self {
            budget: Some(RefCell::new(budget)),
            used: Cell::new(0),
            granted: Cell::new(0),
            refused: Cell::new(false),
            refusal: Cell::new(None),
        })
    }

    pub(crate) fn unlimited() -> Self {
        Self {
            budget: None,
            used: Cell::new(0),
            granted: Cell::new(usize::MAX),
            refused: Cell::new(false),
            refusal: Cell::new(None),
        }
    }

    /// Count `bytes` about to be allocated.
    #[inline]
    pub(crate) fn add(&self, bytes: usize) -> Result<(), Refused> {
        let used = self.used.get().saturating_add(bytes);
        self.used.set(used);
        if used <= self.granted.get() {
            return Ok(());
        }
        self.ask(used)
    }

    #[inline(never)]
    fn ask(&self, used: usize) -> Result<(), Refused> {
        let Some(b) = &self.budget else {
            return Ok(());
        };
        if self.refused.get() {
            return Err(Refused);
        }
        match b.borrow_mut().hold(used) {
            Ok(granted) => {
                self.granted.set(granted);
                Ok(())
            }
            Err(e) => {
                self.refused.set(true);
                self.refusal.set(Some(e));
                Err(Refused)
            }
        }
    }

    pub(crate) fn sub(&self, bytes: usize) {
        self.used.set(self.used.get().saturating_sub(bytes));
    }

    pub(crate) fn used(&self) -> usize {
        self.used.get()
    }

    /// Go back to what [`Meter::used`] returned: what was counted since then
    /// is freed.
    pub(crate) fn reset(&self, used: usize) {
        self.used.set(used);
    }

    /// The budget refused; the mapping must end.
    pub(crate) fn refused(&self) -> bool {
        self.refused.get()
    }

    /// The error of the budget, once.
    pub(crate) fn take_refusal(&self) -> Option<Error> {
        self.refusal.take()
    }
}

/// The end of the mapping: the caller holds what is left, the events.
impl Drop for Meter<'_> {
    fn drop(&mut self) {
        let used = self.used.get();
        if let (Some(b), false) = (&mut self.budget, self.refused.get()) {
            // No more than was granted.
            let _ = b.get_mut().hold(used);
        }
    }
}

/// An event in the lists that collect them, which double when they are full.
pub(crate) const EVENT_SLOT: usize = 2 * std::mem::size_of::<Event>();

/// A leaf of a `BTreeMap<String, Value>`: 11 entries, allocated whole.
const MAP_LEAF: usize = 11 * (std::mem::size_of::<String>() + std::mem::size_of::<Value>()) + 2 * 8;

/// Heap of the nodes of an attribute map with `n` entries.
#[inline]
pub(crate) fn map_heap(n: usize) -> usize {
    match n {
        0 => 0,
        1..=11 => MAP_LEAF,
        _ => (n / 8 + 1) * MAP_LEAF,
    }
}

/// Heap of a copy of `m` with everything in it.
pub(crate) fn map_copy_heap(m: &BTreeMap<String, Value>) -> usize {
    fn value(v: &Value) -> usize {
        match v {
            Value::String(s) => s.len(),
            Value::Bytes(b) => b.len(),
            Value::List(l) => {
                std::mem::size_of_val(l.as_slice()) + l.iter().map(value).sum::<usize>()
            }
            Value::Map(m) => map_copy_heap(m),
            _ => 0,
        }
    }
    map_heap(m.len()) + m.iter().map(|(k, v)| k.len() + value(v)).sum::<usize>()
}

/// Append to a list whose memory is counted.
#[inline]
pub(crate) fn push_item(
    items: &mut Vec<Value>,
    v: Value,
    meter: &Meter<'_>,
) -> Result<(), Refused> {
    if items.len() == items.capacity() {
        let more = items.len().max(4);
        meter.add(more * std::mem::size_of::<Value>())?;
        items.reserve_exact(more);
    }
    items.push(v);
    Ok(())
}
