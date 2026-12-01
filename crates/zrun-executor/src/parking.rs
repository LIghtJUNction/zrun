//! Notification handshake shared by the native executor and its Loom models.

#[cfg(all(test, loom))]
use loom::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
#[cfg(not(all(test, loom)))]
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

const SEARCH_UNIT: usize = 1;
const PARKED_UNIT: usize = 1 << 9;
const WORKER_MASK: usize = PARKED_UNIT - 1;

#[derive(Default)]
pub(super) struct ParkingFlag {
    waiting: AtomicBool,
}

/// Packed counts for the pool's sleep/search handshake.
///
/// Nine bits hold each count (the pool allows at most 256 workers). Moving from
/// search to park is one linearized transition. A notifier observes either the
/// search (the worker still performs its final queue check) or the park (and
/// claims an armed wait), so coalescing cannot lose a publication.
#[repr(align(128))]
#[derive(Default)]
pub(super) struct WorkerState {
    value: AtomicUsize,
}

impl WorkerState {
    pub(super) fn enter_search(&self) -> bool {
        let mut state = self.value.load(Ordering::SeqCst);
        loop {
            if state & WORKER_MASK != 0 {
                return false;
            }
            match self.value.compare_exchange_weak(
                state,
                state + SEARCH_UNIT,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => return true,
                Err(current) => state = current,
            }
        }
    }

    /// Stop searching and report whether this was the final active searcher.
    pub(super) fn leave_search(&self) -> bool {
        let state = self.value.fetch_sub(SEARCH_UNIT, Ordering::SeqCst);
        debug_assert_ne!(state & WORKER_MASK, 0);
        state & WORKER_MASK == SEARCH_UNIT
    }

    /// Publish the transition from search to park as one atomic operation.
    pub(super) fn prepare_park(&self) {
        let mut state = self.value.load(Ordering::SeqCst);
        loop {
            debug_assert_ne!(state & WORKER_MASK, 0);
            let next = state - SEARCH_UNIT + PARKED_UNIT;
            match self
                .value
                .compare_exchange_weak(state, next, Ordering::SeqCst, Ordering::SeqCst)
            {
                Ok(_) => return,
                Err(current) => state = current,
            }
        }
    }

    pub(super) fn enter_park(&self) {
        self.value.fetch_add(PARKED_UNIT, Ordering::SeqCst);
    }

    pub(super) fn leave_park(&self) {
        let parked = self.value.fetch_sub(PARKED_UNIT, Ordering::SeqCst);
        debug_assert_ne!((parked / PARKED_UNIT) & WORKER_MASK, 0);
    }

    /// Coalesce a notification behind an active search. Otherwise tell the
    /// caller to wake one armed waiter if at least one worker is parked.
    pub(super) fn request_wake(&self) -> bool {
        let state = self.value.load(Ordering::SeqCst);
        state & WORKER_MASK == 0 && (state / PARKED_UNIT) & WORKER_MASK != 0
    }
}

impl ParkingFlag {
    /// Must precede the driver's root, ready-queue and timer checks.
    pub(super) fn arm(&self) {
        // All mutations are acquire/release RMWs. A notification published
        // while active is therefore acquired before the next work checks,
        // including when an intervening disarm writes the same false value.
        self.waiting.swap(true, Ordering::AcqRel);
    }

    /// Cancel the wait after finding work, waking, timing out or unwinding.
    pub(super) fn disarm(&self) {
        self.waiting.swap(false, Ordering::AcqRel);
    }

    /// A hint for choosing a peer to wake. Owners still use the RMW handshake.
    pub(super) fn is_armed(&self) -> bool {
        self.waiting.load(Ordering::Acquire)
    }

    /// The caller first publishes work, then must unpark iff this returns true.
    pub(super) fn notify(&self) -> bool {
        // Exactly one notifier claims an armed wait. Clearing the flag only
        // coalesces later notifications; the winner still owes an unpark token.
        self.waiting.swap(false, Ordering::AcqRel)
    }
}

#[cfg(all(test, loom))]
mod tests {
    use super::*;
    use loom::sync::{Arc, Mutex};
    use loom::thread;

    fn model_handshake(producers: usize, cancelled_arm: bool) {
        loom::model(move || {
            let flag = Arc::new(ParkingFlag::default());
            let ready = Arc::new(AtomicBool::new(false));
            let token = Arc::new(AtomicBool::new(false));
            let mut handles = Vec::new();
            for _ in 0..producers {
                let flag = flag.clone();
                let ready = ready.clone();
                let token = token.clone();
                handles.push(thread::spawn(move || {
                    // Deliberately weaker than the real root's Release store
                    // and the scheduler/timer mutexes: the flag must acquire
                    // even this publication when it precedes arm.
                    ready.store(true, Ordering::Relaxed);
                    if flag.notify() {
                        // Model std::Thread's durable unpark token. Joining
                        // below observes delivery, even if the winner paused
                        // between claiming notification and calling unpark.
                        token.store(true, Ordering::Release);
                    }
                }));
            }
            if cancelled_arm {
                flag.arm();
                flag.disarm();
            }
            flag.arm();
            let would_park = !ready.load(Ordering::Acquire);
            for handle in handles {
                handle.join().unwrap();
            }
            if would_park {
                assert!(
                    token.load(Ordering::Acquire),
                    "published work lost its wake"
                );
            }
            flag.disarm();
        });
    }

    #[test]
    fn model_publication_before_or_after_arming_cannot_lose_wake() {
        model_handshake(1, false);
    }

    #[test]
    fn model_concurrent_notifiers_preserve_one_durable_token() {
        model_handshake(2, false);
    }

    #[test]
    fn model_cancelled_arm_preserves_notification_publication() {
        model_handshake(1, true);
    }

    #[test]
    fn model_search_notification_either_rechecks_or_wakes() {
        loom::model(|| {
            let state = Arc::new(WorkerState::default());
            let ready = Arc::new(Mutex::new(false));
            let flag = Arc::new(ParkingFlag::default());
            let token = Arc::new(AtomicBool::new(false));
            state.enter_search();

            let producer_state = state.clone();
            let producer_ready = ready.clone();
            let producer = thread::spawn(move || {
                *producer_ready.lock().unwrap() = true;
                producer_state.request_wake()
            });

            flag.arm();
            let found_before_transition = *ready.lock().unwrap();
            let parked = if found_before_transition {
                state.leave_search();
                false
            } else {
                state.prepare_park();
                true
            };
            let found_after_transition = if parked {
                // Model the final queue check between publishing the parked
                // count and entering park.
                let found = *ready.lock().unwrap();
                if found {
                    state.leave_park();
                    flag.disarm();
                }
                found
            } else {
                false
            };

            let wake = producer.join().unwrap();
            if wake && flag.notify() {
                token.store(true, Ordering::Release);
            }
            if parked && !found_after_transition && !token.load(Ordering::Acquire) {
                panic!("search/park transition lost published work");
            }
            if !parked {
                flag.disarm();
            }
        });
    }

    #[test]
    fn model_only_one_worker_enters_search() {
        loom::model(|| {
            let state = Arc::new(WorkerState::default());
            let first = state.clone();
            let second = state.clone();
            let a = thread::spawn(move || usize::from(first.enter_search()));
            let b = thread::spawn(move || usize::from(second.enter_search()));
            assert_eq!(a.join().unwrap() + b.join().unwrap(), 1);
            assert!(state.leave_search());
        });
    }

    #[test]
    fn model_ready_mask_publication_and_park_cannot_lose_work() {
        loom::model(|| {
            let state = Arc::new(WorkerState::default());
            let mask = Arc::new(AtomicU64::new(0));
            let queue = Arc::new(Mutex::new(false));
            let flag = Arc::new(ParkingFlag::default());
            let token = Arc::new(AtomicBool::new(false));
            state.enter_search();

            let producer_state = state.clone();
            let producer_mask = mask.clone();
            let producer_queue = queue.clone();
            let producer_flag = flag.clone();
            let producer_token = token.clone();
            let producer = thread::spawn(move || {
                *producer_queue.lock().unwrap() = true;
                producer_mask.fetch_or(1, Ordering::SeqCst);
                loom::sync::atomic::fence(Ordering::SeqCst);
                if producer_state.request_wake() && producer_flag.notify() {
                    producer_token.store(true, Ordering::Release);
                }
            });

            flag.arm();
            let (found, parked) = if mask.load(Ordering::SeqCst) != 0 {
                state.leave_search();
                (*queue.lock().unwrap(), false)
            } else {
                state.prepare_park();
                loom::sync::atomic::fence(Ordering::SeqCst);
                let found = mask.load(Ordering::SeqCst) != 0 && *queue.lock().unwrap();
                if found {
                    state.leave_park();
                    flag.disarm();
                }
                (found, true)
            };

            producer.join().unwrap();
            assert!(
                found || token.load(Ordering::Acquire),
                "ready-mask publication lost its search or park wake (parked={parked})"
            );
            if found {
                flag.disarm();
            }
        });
    }
}
