//! Work a search may start once it has its first hit: preparing a first page's
//! highlights beside the rest of the index pass, never for a page without hits.

use std::sync::{Arc, Condvar, Mutex};
use std::thread::{Scope, ScopedJoinHandle};

use tantivy::collector::{Collector, SegmentCollector};
use tantivy::{DocId, Score, SegmentOrdinal, SegmentReader};

#[derive(Default)]
struct State {
    hit: bool,
    abandoned: bool,
}

/// Opened by the first hit of a pass, or abandoned when the pass ends without one.
#[derive(Default)]
pub(crate) struct HitGate {
    state: Mutex<State>,
    changed: Condvar,
}

impl HitGate {
    fn hit(&self) {
        let mut state = self.state.lock().unwrap();
        if !state.hit {
            state.hit = true;
            self.changed.notify_all();
        }
    }

    fn abandon(&self) {
        self.state.lock().unwrap().abandoned = true;
        self.changed.notify_all();
    }

    /// Waits for the first hit: `false` when the search ended without one.
    fn wait_for_hit(&self) -> bool {
        let mut state = self.state.lock().unwrap();
        while !state.hit && !state.abandoned {
            state = self.changed.wait(state).unwrap();
        }
        state.hit
    }
}

/// Opens `HitGate` at the first document a pass collects.
pub(crate) struct HitSignal(pub(crate) Arc<HitGate>);

pub(crate) struct HitSignalSegment {
    gate: Option<Arc<HitGate>>,
}

impl Collector for HitSignal {
    type Fruit = ();
    type Child = HitSignalSegment;

    fn for_segment(&self, _: SegmentOrdinal, _: &SegmentReader) -> tantivy::Result<Self::Child> {
        Ok(HitSignalSegment {
            gate: Some(Arc::clone(&self.0)),
        })
    }

    fn requires_scoring(&self) -> bool {
        false
    }

    fn merge_fruits(&self, _: Vec<()>) -> tantivy::Result<()> {
        Ok(())
    }
}

impl SegmentCollector for HitSignalSegment {
    type Fruit = ();

    fn collect(&mut self, _: DocId, _: Score) {
        if let Some(gate) = self.gate.take() {
            gate.hit();
        }
    }

    fn harvest(self) {}
}

/// `work` on a scoped thread from the first hit on. Dropped unjoined, it is abandoned:
/// work that has not started never does, and the drop waits only for work that has.
pub(crate) struct Speculative<'scope, T> {
    gate: Arc<HitGate>,
    handle: Option<ScopedJoinHandle<'scope, Option<T>>>,
}

impl<'scope, T: Send + 'scope> Speculative<'scope, T> {
    pub(crate) fn spawn<'env>(
        scope: &'scope Scope<'scope, 'env>,
        gate: &Arc<HitGate>,
        work: impl FnOnce() -> T + Send + 'scope,
    ) -> Self {
        let waiting = Arc::clone(gate);
        let handle = scope.spawn(move || waiting.wait_for_hit().then(work));
        Self {
            gate: Arc::clone(gate),
            handle: Some(handle),
        }
    }

    /// The work's result; `None` when the pass had no hit.
    pub(crate) fn join(mut self) -> Option<T> {
        let handle = self.handle.take().expect("joined once");
        handle
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    }
}

impl<T> Drop for Speculative<'_, T> {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            self.gate.abandon();
            // The caller is returning its own result: a panic here must not replace it.
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn work_runs_after_the_first_hit_and_never_without_one() {
        let ran = AtomicBool::new(false);
        std::thread::scope(|scope| {
            let gate = Arc::new(HitGate::default());
            let work = Speculative::spawn(scope, &gate, || ran.store(true, Ordering::SeqCst));
            drop(work);
        });
        assert!(!ran.load(Ordering::SeqCst));
        let result = std::thread::scope(|scope| {
            let gate = Arc::new(HitGate::default());
            let work = Speculative::spawn(scope, &gate, || 7);
            gate.hit();
            work.join()
        });
        assert_eq!(result, Some(7));
    }

    #[test]
    fn dropping_started_work_swallows_its_panic() {
        std::thread::scope(|scope| {
            let gate = Arc::new(HitGate::default());
            let work = Speculative::spawn(scope, &gate, || panic!("prepared badly"));
            gate.hit();
            drop(work);
        });
    }
}
