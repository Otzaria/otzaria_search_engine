//! Native indexing measurements; reset only while no batch is running.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

static BUFFERED: AtomicU64 = AtomicU64::new(0);
static PEAK_BUFFERED: AtomicU64 = AtomicU64::new(0);
static SPILLED: AtomicU64 = AtomicU64::new(0);
static LOCK_WAIT: AtomicU64 = AtomicU64::new(0);
static LOCK_HOLD: AtomicU64 = AtomicU64::new(0);
static SOURCE_READ: AtomicU64 = AtomicU64::new(0);
static PREPARE: AtomicU64 = AtomicU64::new(0);
static ACTIVE_PREPARATIONS: AtomicU64 = AtomicU64::new(0);
static PEAK_PREPARATIONS: AtomicU64 = AtomicU64::new(0);
static RESERVED: AtomicU64 = AtomicU64::new(0);
static PEAK_RESERVED: AtomicU64 = AtomicU64::new(0);
static SOURCE_OPENS: AtomicU64 = AtomicU64::new(0);
static SOURCE_OPEN: AtomicU64 = AtomicU64::new(0);
static SOURCE_REUSES: AtomicU64 = AtomicU64::new(0);
static STREAMED_BOOKS: AtomicU64 = AtomicU64::new(0);
static PRESSURE_BOOKS: AtomicU64 = AtomicU64::new(0);
static PREPARATION_ROOM: AtomicU64 = AtomicU64::new(0);

/// A process-local library-preparation/enqueue reservation hint for scheduling.
/// Excludes reservation gaps, final commit and background writer work. A positive
/// value can include I/O waits and can change after the load.
pub(crate) fn has_library_preparation_reservations() -> bool {
    RESERVED.load(Ordering::Relaxed) != 0
}

#[derive(Debug, Clone, Copy)]
pub struct IndexingDiagnostics {
    pub buffered_bytes: u64,
    /// Source capacities plus prepared-document upper bounds rounded up to 64 KiB.
    /// Excludes SQLite, normalized line windows and the writer; not process RSS.
    pub peak_buffered_bytes: u64,
    pub spilled_bytes: u64,
    pub source_lock_wait_micros: u64,
    pub source_lock_hold_micros: u64,
    pub source_read_micros: u64,
    pub prepare_micros: u64,
    pub active_preparations: u64,
    pub peak_active_preparations: u64,
    /// Admission reservations plus each read book's estimated transient copies and SQLite
    /// connection, including completed books waiting to enqueue. This is a capacity
    /// bound, not the bytes actually allocated.
    pub reserved_bytes: u64,
    pub peak_reserved_bytes: u64,
    /// Scan connections opened for whole-book reads, and the time their setup took.
    pub source_opens: u64,
    pub source_open_micros: u64,
    /// Scan connections reused from a batch's pool instead of opened.
    pub source_reuses: u64,
    /// Books that fit the whole-book path but streamed because their copies did not fit.
    pub streamed_books: u64,
    /// Books admitted with the streaming policy because available memory fell mid-batch.
    pub pressure_books: u64,
    /// The last sampled preparation room in bytes; 0 when memory is unknown.
    pub preparation_room_bytes: u64,
}

pub fn snapshot() -> IndexingDiagnostics {
    IndexingDiagnostics {
        buffered_bytes: BUFFERED.load(Ordering::Relaxed),
        peak_buffered_bytes: PEAK_BUFFERED.load(Ordering::Relaxed),
        spilled_bytes: SPILLED.load(Ordering::Relaxed),
        source_lock_wait_micros: LOCK_WAIT.load(Ordering::Relaxed) / 1000,
        source_lock_hold_micros: LOCK_HOLD.load(Ordering::Relaxed) / 1000,
        source_read_micros: SOURCE_READ.load(Ordering::Relaxed),
        prepare_micros: PREPARE.load(Ordering::Relaxed),
        active_preparations: ACTIVE_PREPARATIONS.load(Ordering::Relaxed),
        peak_active_preparations: PEAK_PREPARATIONS.load(Ordering::Relaxed),
        reserved_bytes: RESERVED.load(Ordering::Relaxed),
        peak_reserved_bytes: PEAK_RESERVED.load(Ordering::Relaxed),
        source_opens: SOURCE_OPENS.load(Ordering::Relaxed),
        source_open_micros: SOURCE_OPEN.load(Ordering::Relaxed),
        source_reuses: SOURCE_REUSES.load(Ordering::Relaxed),
        streamed_books: STREAMED_BOOKS.load(Ordering::Relaxed),
        pressure_books: PRESSURE_BOOKS.load(Ordering::Relaxed),
        preparation_room_bytes: PREPARATION_ROOM.load(Ordering::Relaxed),
    }
}

pub fn reset() {
    for counter in [
        &PEAK_BUFFERED,
        &SPILLED,
        &LOCK_WAIT,
        &LOCK_HOLD,
        &SOURCE_READ,
        &PREPARE,
        &SOURCE_OPENS,
        &SOURCE_OPEN,
        &SOURCE_REUSES,
        &STREAMED_BOOKS,
        &PRESSURE_BOOKS,
    ] {
        counter.store(0, Ordering::Relaxed);
    }
    PEAK_BUFFERED.store(BUFFERED.load(Ordering::Relaxed), Ordering::Relaxed);
    PEAK_PREPARATIONS.store(
        ACTIVE_PREPARATIONS.load(Ordering::Relaxed),
        Ordering::Relaxed,
    );
    PEAK_RESERVED.store(RESERVED.load(Ordering::Relaxed), Ordering::Relaxed);
}

pub(crate) struct ActivePreparation;

impl ActivePreparation {
    pub(crate) fn start() -> Self {
        let active = ACTIVE_PREPARATIONS.fetch_add(1, Ordering::Relaxed) + 1;
        PEAK_PREPARATIONS.fetch_max(active, Ordering::Relaxed);
        Self
    }
}

impl Drop for ActivePreparation {
    fn drop(&mut self) {
        ACTIVE_PREPARATIONS.fetch_sub(1, Ordering::Relaxed);
    }
}

pub(crate) fn reserve(bytes: usize) {
    let current = RESERVED.fetch_add(bytes as u64, Ordering::Relaxed) + bytes as u64;
    PEAK_RESERVED.fetch_max(current, Ordering::Relaxed);
}

pub(crate) fn release(bytes: usize) {
    RESERVED.fetch_sub(bytes as u64, Ordering::Relaxed);
}

#[derive(Default, Debug)]
pub(crate) struct BufferedBytes(u64);

impl BufferedBytes {
    /// Keep diagnostic atomics out of the document-per-line hot path. The exact
    /// local byte count still enforces spilling; diagnostics conservatively charge
    /// complete 64 KiB slabs, including the current partial slab.
    pub(crate) fn set_document_bytes(&mut self, bytes: usize) {
        const SLAB: usize = 64 << 10;
        self.set(bytes.saturating_add(SLAB - 1) / SLAB * SLAB);
    }

    pub(crate) fn set(&mut self, bytes: usize) {
        let bytes = bytes as u64;
        if bytes == self.0 {
            return;
        }
        if bytes >= self.0 {
            let current = BUFFERED.fetch_add(bytes - self.0, Ordering::Relaxed) + bytes - self.0;
            PEAK_BUFFERED.fetch_max(current, Ordering::Relaxed);
        } else {
            BUFFERED.fetch_sub(self.0 - bytes, Ordering::Relaxed);
        }
        self.0 = bytes;
    }
}

impl Drop for BufferedBytes {
    fn drop(&mut self) {
        BUFFERED.fetch_sub(self.0, Ordering::Relaxed);
    }
}

pub(crate) fn spilled(bytes: u64) {
    SPILLED.fetch_add(bytes, Ordering::Relaxed);
}
pub(crate) fn source_read(duration: Duration) {
    SOURCE_READ.fetch_add(duration.as_micros() as u64, Ordering::Relaxed);
}
pub(crate) fn prepare(duration: Duration) {
    PREPARE.fetch_add(duration.as_micros() as u64, Ordering::Relaxed);
}
pub(crate) fn source_open(duration: Duration) {
    SOURCE_OPENS.fetch_add(1, Ordering::Relaxed);
    SOURCE_OPEN.fetch_add(duration.as_micros() as u64, Ordering::Relaxed);
}
pub(crate) fn source_reuse() {
    SOURCE_REUSES.fetch_add(1, Ordering::Relaxed);
}
pub(crate) fn streamed_book() {
    STREAMED_BOOKS.fetch_add(1, Ordering::Relaxed);
}
pub(crate) fn pressure_book() {
    PRESSURE_BOOKS.fetch_add(1, Ordering::Relaxed);
}
pub(crate) fn preparation_room(room: Option<usize>) {
    PREPARATION_ROOM.store(room.map_or(0, |room| room as u64), Ordering::Relaxed);
}
pub(crate) fn source_lock(wait: Duration, hold: Duration) {
    LOCK_WAIT.fetch_add(wait.as_nanos() as u64, Ordering::Relaxed);
    LOCK_HOLD.fetch_add(hold.as_nanos() as u64, Ordering::Relaxed);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn document_accounting_reserves_partial_slabs_and_releases_them() {
        let mut tracked = BufferedBytes::default();
        tracked.set_document_bytes(1);
        assert_eq!(tracked.0, 64 << 10);
        tracked.set_document_bytes((64 << 10) - 1);
        assert_eq!(tracked.0, 64 << 10);
        tracked.set_document_bytes((64 << 10) + 1);
        assert_eq!(tracked.0, 128 << 10);
        tracked.set_document_bytes(64 << 20);
        assert_eq!(tracked.0, 64 << 20);
        tracked.set_document_bytes(0);
        assert_eq!(tracked.0, 0);
    }
}
