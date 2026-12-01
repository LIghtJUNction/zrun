//! Task ownership, join results, cancellation, and the task RawWaker.
//!
//! Atomic scheduling state grants the unique poll or shutdown reservation.
//! A poll owner exclusively accesses the pinned future across inline repolls
//! and releases it before publishing Idle or Queued.

#![forbid(unsafe_op_in_unsafe_fn)]

use std::any::Any;
use std::cell::UnsafeCell;
use std::fmt;
use std::future::Future;
use std::mem::MaybeUninit;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::pin::Pin;
use std::ptr::{self, NonNull};
use std::sync::Weak;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
#[cfg(all(test, not(loom)))]
use std::sync::{Mutex, MutexGuard};
use std::task::{Context, Poll, Waker};

mod allocation;
mod references;
mod schedule;
mod slot;

pub use allocation::TaskRef;
use allocation::{JoinOwner, Operations, poll_waker};
use references::References;
use slot::{Claim, FutureSlot, Suspend};

#[cfg(all(test, not(loom)))]
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poison| poison.into_inner())
}

/// A task ended without a successful output.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum JoinError {
    Cancelled,
    Panicked(String),
    Shutdown,
}

impl JoinError {
    pub fn is_cancelled(&self) -> bool {
        matches!(self, Self::Cancelled)
    }
    pub fn is_panicked(&self) -> bool {
        matches!(self, Self::Panicked(_))
    }
    pub fn is_shutdown(&self) -> bool {
        matches!(self, Self::Shutdown)
    }
}

impl fmt::Display for JoinError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled => f.write_str("task was cancelled"),
            Self::Panicked(message) => write!(f, "task panicked: {message}"),
            Self::Shutdown => f.write_str("runtime shut down before task completion"),
        }
    }
}

impl std::error::Error for JoinError {}

/// Await a task's single result. Dropping this handle detaches the wait.
pub struct JoinHandle<T> {
    owner: JoinOwner,
    result: NonNull<JoinCell<T>>,
}

// SAFETY: the join reservation keeps the cell live across transfers. The
// atomic join state synchronizes access to T, and cancellation upgrades atomically.
unsafe impl<T: Send> Send for JoinHandle<T> {}
// SAFETY: sharing a handle permits only synchronized cell reads and abort.
unsafe impl<T: Send> Sync for JoinHandle<T> {}

impl<T> JoinHandle<T> {
    /// Request cancellation. The driver processes it on its next task turn.
    ///
    /// Cancellation cannot interrupt a poll that does not return. If that poll
    /// completes, its already-produced result wins over the abort request.
    pub fn abort(&self) {
        if let Some(task) = self.owner.upgrade() {
            task.request_abort();
        }
    }

    pub fn is_finished(&self) -> bool {
        self.result().is_finished()
    }

    fn result(&self) -> &JoinCell<T> {
        // SAFETY: the join owner anchors the typed field for this borrow.
        unsafe { self.result.as_ref() }
    }
}

// The result sits in the task allocation. Pinning its handle never pins T.
impl<T> Unpin for JoinHandle<T> {}

impl<T> Future for JoinHandle<T> {
    type Output = Result<T, JoinError>;

    #[inline]
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if let Some(result) = self.result().take_ready() {
            return Poll::Ready(result);
        }
        // Waker cloning may call user code, so finish does it outside JOIN_LOCKED.
        let incoming = cx.waker().clone();
        match self.result().poll_waiting(incoming) {
            JoinPoll::Pending(old) => {
                drop(old);
                Poll::Pending
            }
            JoinPoll::Ready(result) => Poll::Ready(result),
        }
    }
}

impl<T> Drop for JoinHandle<T> {
    fn drop(&mut self) {
        self.result().detach();
    }
}

const JOIN_EMPTY: u8 = 0;
const JOIN_WAITING: u8 = 1;
const JOIN_LOCKED: u8 = 2;
const JOIN_READY: u8 = 3;
const JOIN_TAKEN: u8 = 4;
const JOIN_DETACHED: u8 = 5;

struct JoinCell<T> {
    state: AtomicU8,
    result: UnsafeCell<MaybeUninit<Result<T, JoinError>>>,
    waker: UnsafeCell<Option<Waker>>,
}

// SAFETY: state publishes exclusive access to the waker and result. READY is
// terminal for the producer; a JoinHandle uniquely consumes or detaches it.
unsafe impl<T: Send> Sync for JoinCell<T> {}

impl<T> JoinCell<T> {
    #[inline]
    fn is_finished(&self) -> bool {
        matches!(self.state.load(Ordering::Acquire), JOIN_READY | JOIN_TAKEN)
    }

    #[inline]
    fn take_ready(&self) -> Option<Result<T, JoinError>> {
        if self.state.load(Ordering::Acquire) != JOIN_READY {
            return None;
        }
        // SAFETY: READY publishes one initialized result and the producer never
        // touches it again. The JoinHandle is the unique consumer.
        let result = unsafe { ptr::read(self.result.get()).assume_init() };
        self.state.store(JOIN_TAKEN, Ordering::Relaxed);
        Some(result)
    }

    #[inline]
    fn finish(&self, value: Result<T, JoinError>) {
        // SAFETY: EMPTY readers never access result. Publish it with the
        // winning CAS; a losing racer may still own JOIN_LOCKED but accesses
        // only the distinct waker field until this slot is read back.
        unsafe { (*self.result.get()).write(value) };
        if self
            .state
            .compare_exchange(JOIN_EMPTY, JOIN_READY, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            return;
        }

        // SAFETY: the failed CAS means this producer did not publish READY.
        // LOCKED and DETACHED transitions exclude result access, so recover the
        // one value written above before either returning or locking a waiter.
        let mut value = Some(unsafe { ptr::read(self.result.get()).assume_init() });
        loop {
            let state = self.state.load(Ordering::Acquire);
            match state {
                JOIN_WAITING => {
                    if self
                        .state
                        .compare_exchange_weak(
                            JOIN_WAITING,
                            JOIN_LOCKED,
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        )
                        .is_ok()
                    {
                        // SAFETY: JOIN_LOCKED grants exclusive waker access
                        // and the result remains private to the producer.
                        unsafe {
                            (*self.result.get())
                                .write(value.take().expect("completion has one result"))
                        };
                        let waker = unsafe { &mut *self.waker.get() }.take();
                        self.state.store(JOIN_READY, Ordering::Release);
                        if let Some(waker) = waker {
                            waker.wake();
                        }
                        return;
                    }
                }
                JOIN_LOCKED => std::hint::spin_loop(),
                JOIN_DETACHED => {
                    drop(value);
                    return;
                }
                JOIN_EMPTY => unreachable!("join transitioned backwards to empty"),
                JOIN_READY | JOIN_TAKEN => unreachable!("completion delivered twice"),
                _ => unreachable!("invalid join state"),
            }
        }
    }

    #[inline]
    fn poll_waiting(&self, incoming: Waker) -> JoinPoll<T> {
        loop {
            let state = self.state.load(Ordering::Acquire);
            match state {
                JOIN_EMPTY | JOIN_WAITING => {
                    if self
                        .state
                        .compare_exchange_weak(
                            state,
                            JOIN_LOCKED,
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        )
                        .is_ok()
                    {
                        // SAFETY: JOIN_LOCKED grants exclusive waker access.
                        let slot = unsafe { &mut *self.waker.get() };
                        let old = if slot
                            .as_ref()
                            .is_some_and(|waker| waker.will_wake(&incoming))
                        {
                            None
                        } else {
                            slot.replace(incoming)
                        };
                        self.state.store(JOIN_WAITING, Ordering::Release);
                        return JoinPoll::Pending(old);
                    }
                }
                JOIN_READY => {
                    return JoinPoll::Ready(
                        self.take_ready()
                            .expect("READY owns the join result until taken"),
                    );
                }
                JOIN_LOCKED => std::hint::spin_loop(),
                JOIN_TAKEN | JOIN_DETACHED => panic!("join handle polled after completion"),
                _ => unreachable!("invalid join state"),
            }
        }
    }

    #[inline]
    fn detach(&self) {
        loop {
            let state = self.state.load(Ordering::Acquire);
            match state {
                JOIN_EMPTY => {
                    if self
                        .state
                        .compare_exchange_weak(
                            state,
                            JOIN_DETACHED,
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        )
                        .is_ok()
                    {
                        return;
                    }
                }
                JOIN_WAITING => {
                    if self
                        .state
                        .compare_exchange_weak(
                            state,
                            JOIN_LOCKED,
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        )
                        .is_ok()
                    {
                        // SAFETY: JOIN_LOCKED grants exclusive waker access.
                        let waiter = unsafe { &mut *self.waker.get() }.take();
                        self.state.store(JOIN_DETACHED, Ordering::Release);
                        drop(waiter);
                        return;
                    }
                }
                JOIN_READY => {
                    // SAFETY: READY publishes this result once, and the
                    // detached handle exclusively owns its consumption.
                    let result = unsafe { ptr::read(self.result.get()).assume_init() };
                    self.state.store(JOIN_DETACHED, Ordering::Relaxed);
                    drop(result);
                    return;
                }
                JOIN_LOCKED => std::hint::spin_loop(),
                JOIN_TAKEN | JOIN_DETACHED => return,
                _ => unreachable!("invalid join state"),
            }
        }
    }
}

enum JoinPoll<T> {
    Pending(Option<Waker>),
    Ready(Result<T, JoinError>),
}

/// Internal executor integration. Implementations must not poll in enqueue.
#[doc(hidden)]
pub trait Scheduler: Send + Sync {
    fn enqueue(&self, task: TaskRef);
    fn finished(&self, task: &Task);
}

/// The type-erased header of a task allocation.
#[doc(hidden)]
pub struct Task {
    runnable: FutureSlot<()>,
    future_live: AtomicBool,
    references: References,
    registry_index: AtomicUsize,
    id: u64,
    scheduler: Weak<dyn Scheduler>,
    operations: &'static Operations,
}

impl Task {
    /// Create an initially queued task. The caller must atomically register it
    /// and insert exactly one initial runnable before exposing the join handle.
    pub fn allocate<F>(
        id: u64,
        future: F,
        scheduler: Weak<dyn Scheduler>,
    ) -> (TaskRef, JoinHandle<F::Output>)
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        allocation::new(id, future, scheduler)
    }

    pub fn id(&self) -> u64 {
        self.id
    }

    /// A scheduler-owned lookup hint, not the task's identity. The scheduler
    /// reads and changes it under its registry lock and checks the allocation
    /// at that index before removal or enqueue. Moving a registry entry never
    /// moves this Task allocation or changes its assigned id.
    pub fn registry_index(&self) -> usize {
        self.registry_index.load(Ordering::Relaxed)
    }

    /// Update the hint while holding the owning scheduler's registry lock.
    /// That lock publishes entries and moves; this atomic only makes storage
    /// thread-safe and does not synchronize future ownership or scheduling.
    pub fn set_registry_index(&self, index: usize) {
        self.registry_index.store(index, Ordering::Relaxed);
    }

    /// Whether the task's unique terminal transition has been published.
    #[doc(hidden)]
    pub fn is_complete(&self) -> bool {
        self.runnable.is_complete()
    }

    #[inline]
    fn finished(&self) {
        if let Some(scheduler) = self.scheduler.upgrade() {
            scheduler.finished(self);
        }
    }

    #[inline(always)]
    fn schedule(&self) {
        if self.runnable.wake()
            && let Some(scheduler) = self.scheduler.upgrade()
        {
            self.references.retain_task();
            scheduler.enqueue(TaskRef(NonNull::from(self)));
        }
    }

    #[inline(always)]
    fn enqueue(&self) {
        if let Some(scheduler) = self.scheduler.upgrade() {
            self.references.retain_task();
            scheduler.enqueue(TaskRef(NonNull::from(self)));
        }
    }
}

impl TaskRef {
    #[inline(always)]
    fn schedule(&self) {
        Task::schedule(self);
    }

    #[inline(always)]
    fn enqueue(&self) {
        Task::enqueue(self);
    }

    fn request_abort(&self) {
        if self.runnable.abort() {
            self.enqueue();
        }
    }

    /// Run at most one poll. Repeated or stale runnable entries are harmless;
    /// only the Queued -> Running transition can extract the future.
    #[inline(always)]
    pub fn run_once(&self) {
        self.run_budget(0);
    }

    /// Poll and immediately drive a bounded number of notifications observed
    /// during those polls. The driver keeps the future and its waker across
    /// the inline polls. When the budget expires, it publishes one runnable.
    #[inline(always)]
    pub fn run_budget(&self, inline_repolls: usize) {
        if self.poll_budget(inline_repolls) {
            self.enqueue();
        }
    }

    /// Drive an owned runnable taken from its scheduler. When another runnable
    /// is due, `requeue` must return it to that scheduler unless it has closed.
    /// The callback owns the only publication for this transition.
    #[inline(always)]
    pub fn run_owned(self, inline_repolls: usize, requeue: impl FnOnce(Self)) {
        self.run_owned_with(inline_repolls, requeue, Task::finished);
    }

    /// Drive an owned runnable while the caller retains its scheduler.
    ///
    /// `on_finish` is called exactly once for a terminal task and receives a
    /// borrowed header so schedulers already held by the driver need not
    /// upgrade the weak scheduler reference.
    #[inline(always)]
    pub fn run_owned_with(
        self,
        inline_repolls: usize,
        requeue: impl FnOnce(Self),
        on_finish: impl FnOnce(&Task),
    ) {
        if self.poll_budget_with(inline_repolls, on_finish) {
            requeue(self);
        }
    }

    #[inline(always)]
    fn poll_budget(&self, inline_repolls: usize) -> bool {
        self.poll_budget_with(inline_repolls, Task::finished)
    }

    #[inline(always)]
    fn poll_budget_with(&self, mut inline_repolls: usize, on_finish: impl FnOnce(&Task)) -> bool {
        let owner = match self.runnable.begin() {
            Claim::Skip => return false,
            Claim::Poll(owner) => owner,
            Claim::Cancel((), reason) => {
                self.finish_failure_with(reason.error(), on_finish);
                return false;
            }
        };

        let waker = poll_waker(self);
        let mut cx = Context::from_waker(&waker);
        loop {
            let result = catch_unwind(AssertUnwindSafe(|| {
                // SAFETY: owner holds the exclusive running reservation,
                // and self keeps the allocation alive.
                unsafe { (self.operations.poll)(self.pointer(), &mut cx) }
            }));
            match result {
                Ok(Poll::Pending) => {
                    if inline_repolls != 0 && owner.try_repoll() {
                        inline_repolls -= 1;
                        continue;
                    }
                    match owner.pending() {
                        Suspend::Idle => return false,
                        Suspend::Requeue => return true,
                        Suspend::Cancel((), reason) => {
                            self.finish_failure_with(reason.error(), on_finish);
                            return false;
                        }
                    }
                }
                Ok(Poll::Ready(())) => {
                    // The poll destroyed the future before publishing success.
                    owner.complete();
                    on_finish(self);
                    return false;
                }
                Err(payload) => {
                    owner.complete();
                    self.finish_failure_with(
                        JoinError::Panicked(panic_message(payload)),
                        on_finish,
                    );
                    return false;
                }
            }
        }
    }

    #[inline]
    fn finish_failure(&self, error: JoinError) {
        self.finish_failure_with(error, Task::finished);
    }

    #[inline]
    fn finish_failure_with(&self, error: JoinError, on_finish: impl FnOnce(&Task)) {
        // A panicking destructor is caught after the future has been removed
        // from task state. Cancellation/shutdown retain their original reason.
        // SAFETY: all callers won a terminal transition. A prior panic may
        // have already emptied the slot, which the allocation tracks.
        unsafe { self.discard_future() };
        // A foreign join waker may panic. Lifecycle cleanup still has to retire
        // the task; delivery already consumed the channel's unique sender.
        self.fail_join(error);
        on_finish(self);
    }

    /// Terminate an unpolled/idle task on the driver thread. A concurrent poll
    /// keeps its ownership and observes Shutdown when it next returns Pending.
    pub fn shutdown(&self) {
        if let Some(((), reason)) = self.runnable.shutdown() {
            self.finish_failure(reason.error());
        }
    }

    fn finalize_unregistered(&self) {
        if let Some(((), reason)) = self.runnable.shutdown() {
            self.fail_join(reason.error());
            // SAFETY: the last execution reference still holds the finalizer
            // and claimed this live future with the shutdown transition.
            unsafe { self.discard_future() };
        }
    }

    fn fail_join(&self, error: JoinError) {
        let _ = catch_unwind(AssertUnwindSafe(|| {
            // SAFETY: an execution reference or the finalizer protects the
            // allocation, and the result cell uses an atomic publication state.
            unsafe { (self.operations.fail)(self.pointer(), error) };
        }));
    }

    /// The caller must hold the exclusive reservation for the future slot.
    unsafe fn discard_future(&self) {
        let _ = catch_unwind(AssertUnwindSafe(|| {
            // SAFETY: the caller owns the only terminal future reservation.
            unsafe { (self.operations.drop_future)(self.pointer()) };
        }));
    }
}

fn panic_message(payload: Box<dyn Any + Send>) -> String {
    if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_owned()
    } else {
        "non-string panic payload".to_owned()
    }
}

/// Cooperatively return to the executor once.
pub fn yield_now() -> impl Future<Output = ()> + Send {
    YieldNow(false)
}

struct YieldNow(bool);

impl Future for YieldNow {
    type Output = ();

    #[inline(always)]
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        if self.0 {
            Poll::Ready(())
        } else {
            self.0 = true;
            cx.waker().wake_by_ref();
            Poll::Pending
        }
    }
}

#[cfg(all(test, loom))]
mod join_model {
    use super::{JOIN_DETACHED, JOIN_EMPTY, JOIN_LOCKED, JOIN_READY, JOIN_TAKEN, JOIN_WAITING};
    use loom::cell::UnsafeCell;
    use loom::sync::Arc;
    use loom::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
    use loom::thread;

    struct Value(Arc<AtomicUsize>);

    impl Drop for Value {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Mirrors JoinCell's state transitions while using Loom's cell model for
    /// the result slot. A poll and detach never run concurrently, as required
    /// by the unique mutable JoinHandle.
    struct Cell {
        state: AtomicU8,
        result: UnsafeCell<Option<Value>>,
    }

    impl Cell {
        fn new() -> Self {
            Self {
                state: AtomicU8::new(JOIN_EMPTY),
                result: UnsafeCell::new(None),
            }
        }

        fn take_ready(&self) -> Option<Value> {
            if self.state.load(Ordering::Acquire) != JOIN_READY {
                return None;
            }
            let value = self.result.with_mut(|slot| {
                // SAFETY: with_mut models exclusive access granted by READY.
                unsafe { &mut *slot }.take()
            });
            self.state.store(JOIN_TAKEN, Ordering::Relaxed);
            value
        }

        fn poll(&self) -> Option<Value> {
            if let Some(value) = self.take_ready() {
                return Some(value);
            }
            loop {
                let state = self.state.load(Ordering::Acquire);
                match state {
                    JOIN_EMPTY | JOIN_WAITING => {
                        if self
                            .state
                            .compare_exchange_weak(
                                state,
                                JOIN_LOCKED,
                                Ordering::AcqRel,
                                Ordering::Acquire,
                            )
                            .is_ok()
                        {
                            self.state.store(JOIN_WAITING, Ordering::Release);
                            return None;
                        }
                    }
                    JOIN_READY => return self.take_ready(),
                    JOIN_LOCKED => loom::thread::yield_now(),
                    _ => panic!("terminal join was polled"),
                }
            }
        }

        fn finish(&self, value: Value) {
            self.result.with_mut(|slot| {
                // SAFETY: only finish writes before competing for publication.
                assert!(unsafe { &mut *slot }.replace(value).is_none());
            });
            if self
                .state
                .compare_exchange(JOIN_EMPTY, JOIN_READY, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                return;
            }
            let mut value = self.result.with_mut(|slot| {
                // SAFETY: publication has not succeeded and no terminal
                // transition may access the slot until the next CAS.
                unsafe { &mut *slot }.take()
            });
            loop {
                let state = self.state.load(Ordering::Acquire);
                match state {
                    JOIN_WAITING => {
                        if self
                            .state
                            .compare_exchange_weak(
                                JOIN_WAITING,
                                JOIN_LOCKED,
                                Ordering::AcqRel,
                                Ordering::Acquire,
                            )
                            .is_ok()
                        {
                            self.result.with_mut(|slot| {
                                // SAFETY: JOIN_LOCKED excludes poll and detach.
                                assert!(
                                    unsafe { &mut *slot }
                                        .replace(value.take().unwrap())
                                        .is_none()
                                )
                            });
                            self.state.store(JOIN_READY, Ordering::Release);
                            return;
                        }
                    }
                    JOIN_LOCKED => loom::thread::yield_now(),
                    JOIN_DETACHED => {
                        drop(value);
                        return;
                    }
                    _ => panic!("completion transitioned through an invalid state"),
                }
            }
        }

        fn detach(&self) {
            loop {
                let state = self.state.load(Ordering::Acquire);
                match state {
                    JOIN_EMPTY => {
                        if self
                            .state
                            .compare_exchange_weak(
                                JOIN_EMPTY,
                                JOIN_DETACHED,
                                Ordering::AcqRel,
                                Ordering::Acquire,
                            )
                            .is_ok()
                        {
                            return;
                        }
                    }
                    JOIN_WAITING => {
                        if self
                            .state
                            .compare_exchange_weak(
                                JOIN_WAITING,
                                JOIN_LOCKED,
                                Ordering::AcqRel,
                                Ordering::Acquire,
                            )
                            .is_ok()
                        {
                            self.state.store(JOIN_DETACHED, Ordering::Release);
                            return;
                        }
                    }
                    JOIN_READY => {
                        drop(self.result.with_mut(|slot| {
                            // SAFETY: READY transferred exclusive result
                            // ownership to the detached JoinHandle.
                            unsafe { &mut *slot }.take()
                        }));
                        self.state.store(JOIN_DETACHED, Ordering::Relaxed);
                        return;
                    }
                    JOIN_LOCKED => loom::thread::yield_now(),
                    JOIN_TAKEN | JOIN_DETACHED => return,
                    _ => panic!("invalid detach state"),
                }
            }
        }
    }

    #[test]
    fn model_finish_racing_detach_drops_result_once() {
        loom::model(|| {
            let drops = Arc::new(AtomicUsize::new(0));
            let cell = Arc::new(Cell::new());
            let producer = cell.clone();
            let value_drops = drops.clone();
            let finishing = thread::spawn(move || producer.finish(Value(value_drops)));
            cell.detach();
            finishing.join().unwrap();
            assert_eq!(drops.load(Ordering::Relaxed), 1);
            assert_eq!(cell.state.load(Ordering::Relaxed), JOIN_DETACHED);
        });
    }

    #[test]
    fn model_finish_racing_poll_publishes_one_result() {
        loom::model(|| {
            let drops = Arc::new(AtomicUsize::new(0));
            let cell = Arc::new(Cell::new());
            let producer = cell.clone();
            let value_drops = drops.clone();
            let finishing = thread::spawn(move || producer.finish(Value(value_drops)));
            let ready = cell.poll();
            finishing.join().unwrap();
            drop(ready.or_else(|| cell.poll()));
            assert_eq!(drops.load(Ordering::Relaxed), 1);
            assert_eq!(cell.state.load(Ordering::Relaxed), JOIN_TAKEN);
        });
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;
    use crate::allocation::task_waker;
    use crate::schedule::{Begin, CancelReason, Pending, ScheduleState};
    use std::collections::VecDeque;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::{RawWaker, RawWakerVTable};

    #[derive(Default)]
    struct TestScheduler {
        queue: Mutex<VecDeque<TaskRef>>,
        finished: AtomicUsize,
    }

    impl Scheduler for TestScheduler {
        fn enqueue(&self, task: TaskRef) {
            lock(&self.queue).push_back(task);
        }
        fn finished(&self, _task: &Task) {
            self.finished.fetch_add(1, Ordering::SeqCst);
        }
    }

    impl TestScheduler {
        fn run(&self) -> bool {
            let task = { lock(&self.queue).pop_front() };
            if let Some(task) = task {
                task.run_once();
                true
            } else {
                false
            }
        }
        fn len(&self) -> usize {
            lock(&self.queue).len()
        }
    }

    fn setup<F>(future: F) -> (Arc<TestScheduler>, TaskRef, JoinHandle<F::Output>)
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        let scheduler = Arc::new(TestScheduler::default());
        let erased: Arc<dyn Scheduler> = scheduler.clone();
        let (task, join) = Task::allocate(1, future, Arc::downgrade(&erased));
        scheduler.enqueue(task.clone());
        (scheduler, task, join)
    }

    fn poll_join<T>(join: &mut JoinHandle<T>) -> Poll<Result<T, JoinError>> {
        Pin::new(join).poll(&mut Context::from_waker(Waker::noop()))
    }

    #[test]
    fn ready_join_does_not_clone_the_current_waker() {
        unsafe fn clone_would_panic(_: *const ()) -> RawWaker {
            panic!("READY join cloned the incoming waker");
        }
        unsafe fn no_op(_: *const ()) {}

        static VTABLE: RawWakerVTable = RawWakerVTable::new(clone_would_panic, no_op, no_op, no_op);
        let raw = RawWaker::new(std::ptr::null(), &VTABLE);
        // SAFETY: the vtable's callbacks do not access the data pointer.
        let waker = unsafe { Waker::from_raw(raw) };
        let (scheduler, _task, mut join) = setup(async { 42 });
        assert!(scheduler.run());
        assert_eq!(
            Pin::new(&mut join).poll(&mut Context::from_waker(&waker)),
            Poll::Ready(Ok(42))
        );
    }

    #[test]
    fn owned_run_uses_the_callers_terminal_callback() {
        let finishes = Arc::new(AtomicUsize::new(0));
        let callback_finishes = finishes.clone();
        let (scheduler, task, mut join) = setup(async { 9 });
        let owned = lock(&scheduler.queue).pop_front().unwrap();
        assert!(TaskRef::ptr_eq(&task, &owned));
        owned.run_owned_with(
            0,
            |_| panic!("completed task was requeued"),
            move |_| {
                callback_finishes.fetch_add(1, Ordering::Relaxed);
            },
        );
        assert_eq!(finishes.load(Ordering::Relaxed), 1);
        assert_eq!(scheduler.finished.load(Ordering::Relaxed), 0);
        assert_eq!(poll_join(&mut join), Poll::Ready(Ok(9)));
    }

    struct Tracked {
        polls: Arc<AtomicUsize>,
        drops: Arc<AtomicUsize>,
        mode: u8,
        saved: Arc<Mutex<Option<Waker>>>,
    }

    impl Future for Tracked {
        type Output = usize;
        fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<usize> {
            let number = self.polls.fetch_add(1, Ordering::SeqCst);
            *lock(&self.saved) = Some(cx.waker().clone());
            match self.mode {
                0 => Poll::Pending,
                1 if number == 0 => {
                    cx.waker().wake_by_ref();
                    cx.waker().wake_by_ref();
                    Poll::Pending
                }
                2 => panic!("task poll failure"),
                _ => Poll::Ready(42),
            }
        }
    }

    impl Drop for Tracked {
        fn drop(&mut self) {
            self.drops.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn tracked(mode: u8) -> (Tracked, Arc<AtomicUsize>, Arc<AtomicUsize>) {
        let polls = Arc::new(AtomicUsize::new(0));
        let drops = Arc::new(AtomicUsize::new(0));
        (
            Tracked {
                polls: polls.clone(),
                drops: drops.clone(),
                mode,
                saved: Arc::new(Mutex::new(None)),
            },
            polls,
            drops,
        )
    }

    #[test]
    fn raw_waker_counts_and_last_drop_are_miri_compatible() {
        let (future, polls, drops) = tracked(0);
        let (scheduler, task, mut join) = setup(future);
        let initial = task.references.task_count();
        let waker = task_waker(task.clone());
        assert_eq!(task.references.task_count(), initial + 1);
        let cloned = waker.clone();
        assert_eq!(task.references.task_count(), initial + 2);
        waker.wake_by_ref();
        assert_eq!(task.references.task_count(), initial + 2);
        cloned.wake();
        assert_eq!(task.references.task_count(), initial + 1);
        assert_eq!(scheduler.len(), 1);
        task.shutdown();
        assert_eq!(polls.load(Ordering::SeqCst), 0);
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        assert_eq!(poll_join(&mut join), Poll::Ready(Err(JoinError::Shutdown)));
        waker.wake_by_ref();
        assert_eq!(scheduler.len(), 1);
        assert!(scheduler.run()); // The already queued entry is now inert.
        assert!(!scheduler.run());
        drop(task);
        assert!(join.owner.upgrade().is_some());
        drop(waker); // The final owning reference is released by raw_drop.
        assert!(join.owner.upgrade().is_none());
    }

    #[test]
    fn repeated_wake_during_poll_requeues_once_and_stale_wake_is_inert() {
        let (future, polls, drops) = tracked(1);
        let saved = future.saved.clone();
        let (scheduler, task, mut join) = setup(future);
        assert!(scheduler.run());
        assert_eq!(scheduler.len(), 1);
        assert!(scheduler.run());
        assert_eq!(poll_join(&mut join), Poll::Ready(Ok(42)));
        assert_eq!(polls.load(Ordering::SeqCst), 2);
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        let stale = lock(&saved).take().unwrap();
        for _ in 0..32 {
            stale.wake_by_ref();
        }
        assert_eq!(scheduler.len(), 0);
        task.run_once();
        task.shutdown();
        assert_eq!(polls.load(Ordering::SeqCst), 2);
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        assert_eq!(scheduler.finished.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn inline_budget_publishes_a_single_runnable_when_exhausted() {
        let mut polls = 0;
        let (scheduler, task, mut join) = setup(std::future::poll_fn(move |cx| {
            polls += 1;
            if polls == 4 {
                Poll::Ready(polls)
            } else {
                cx.waker().wake_by_ref();
                cx.waker().wake_by_ref();
                Poll::Pending
            }
        }));
        assert!(TaskRef::ptr_eq(
            &lock(&scheduler.queue).pop_front().unwrap(),
            &task
        ));
        task.run_budget(2);
        assert!(poll_join(&mut join).is_pending());
        assert_eq!(scheduler.len(), 1);
        assert!(scheduler.run());
        assert_eq!(poll_join(&mut join), Poll::Ready(Ok(4)));
        assert_eq!(scheduler.len(), 0);
        assert_eq!(scheduler.finished.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn shutdown_during_an_inline_poll_stops_the_next_repoll() {
        let holder: Arc<Mutex<Option<TaskRef>>> = Arc::new(Mutex::new(None));
        let inner = holder.clone();
        let mut polls = 0;
        let (scheduler, task, mut join) = setup(std::future::poll_fn(move |cx| {
            polls += 1;
            if polls == 2 {
                let task = lock(&inner).take().unwrap();
                task.shutdown();
            }
            assert!(polls <= 2);
            cx.waker().wake_by_ref();
            Poll::<()>::Pending
        }));
        *lock(&holder) = Some(task.clone());
        assert!(TaskRef::ptr_eq(
            &lock(&scheduler.queue).pop_front().unwrap(),
            &task
        ));
        task.run_budget(8);
        assert_eq!(poll_join(&mut join), Poll::Ready(Err(JoinError::Shutdown)));
        assert_eq!(scheduler.finished.load(Ordering::SeqCst), 1);
        assert_eq!(scheduler.len(), 0);
    }

    #[test]
    fn abort_before_poll_and_abort_idle_drop_once() {
        for already_polled in [false, true] {
            let (future, polls, drops) = tracked(0);
            let saved = future.saved.clone();
            let (scheduler, _task, mut join) = setup(future);
            if already_polled {
                scheduler.run();
                assert_eq!(scheduler.len(), 0);
            }
            for _ in 0..32 {
                join.abort();
            }
            assert!(!join.is_finished());
            assert_eq!(scheduler.len(), 1);
            scheduler.run();
            assert!(join.is_finished());
            assert_eq!(poll_join(&mut join), Poll::Ready(Err(JoinError::Cancelled)));
            assert_eq!(polls.load(Ordering::SeqCst), usize::from(already_polled));
            assert_eq!(drops.load(Ordering::SeqCst), 1);
            drop(lock(&saved).take());
            assert_eq!(scheduler.finished.load(Ordering::SeqCst), 1);
        }
    }

    #[test]
    fn ready_result_wins_abort_requested_during_its_poll() {
        let holder: Arc<Mutex<Option<TaskRef>>> = Arc::new(Mutex::new(None));
        let inner = holder.clone();
        let (scheduler, task, mut join) = setup(async move {
            let task = lock(&inner).take().unwrap();
            task.request_abort();
            19
        });
        *lock(&holder) = Some(task.clone());
        scheduler.run();
        assert_eq!(poll_join(&mut join), Poll::Ready(Ok(19)));
        assert_eq!(scheduler.finished.load(Ordering::SeqCst), 1);
        assert_eq!(scheduler.len(), 0);
    }

    #[test]
    fn panic_is_reported_and_future_dropped_once() {
        let (future, polls, drops) = tracked(2);
        let saved = future.saved.clone();
        let (scheduler, _task, mut join) = setup(future);
        scheduler.run();
        let result = poll_join(&mut join);
        assert!(matches!(
            result,
            Poll::Ready(Err(JoinError::Panicked(ref text))) if text == "task poll failure"
        ));
        assert_eq!(polls.load(Ordering::SeqCst), 1);
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        assert_eq!(scheduler.finished.load(Ordering::SeqCst), 1);
        drop(lock(&saved).take());
    }

    #[test]
    fn ready_future_with_panicking_drop_reports_error_once() {
        struct PanickingDrop(Arc<AtomicUsize>);

        impl Future for PanickingDrop {
            type Output = usize;

            fn poll(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<usize> {
                Poll::Ready(42)
            }
        }

        impl Drop for PanickingDrop {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::SeqCst);
                panic!("future destructor");
            }
        }

        let drops = Arc::new(AtomicUsize::new(0));
        let (scheduler, task, mut join) = setup(PanickingDrop(drops.clone()));
        assert!(scheduler.run());
        assert!(matches!(
            poll_join(&mut join),
            Poll::Ready(Err(JoinError::Panicked(message))) if message == "future destructor"
        ));
        task.shutdown();
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        assert_eq!(scheduler.finished.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn dropping_an_unregistered_task_completes_its_join() {
        let scheduler: Arc<dyn Scheduler> = Arc::new(TestScheduler::default());
        let (task, mut join) =
            Task::allocate(1, std::future::pending::<()>(), Arc::downgrade(&scheduler));
        assert!(poll_join(&mut join).is_pending());
        drop(task);
        assert!(matches!(
            poll_join(&mut join),
            Poll::Ready(Err(JoinError::Shutdown))
        ));
    }

    #[test]
    fn detach_can_race_with_the_last_unregistered_reference() {
        let scheduler: Arc<dyn Scheduler> = Arc::new(TestScheduler::default());
        let (future, polls, drops) = tracked(0);
        let (task, join) = Task::allocate(1, future, Arc::downgrade(&scheduler));
        std::thread::scope(|scope| {
            scope.spawn(move || drop(task));
            drop(join);
        });
        assert_eq!(polls.load(Ordering::SeqCst), 0);
        assert_eq!(drops.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn inline_and_boxed_futures_keep_their_pin_and_drop_with_a_stale_waker() {
        struct Pinned<const N: usize> {
            location: std::cell::Cell<Option<usize>>,
            drops: Arc<AtomicUsize>,
            saved: Arc<Mutex<Option<Waker>>>,
            payload: [u8; N],
            _pin: std::marker::PhantomPinned,
        }

        impl<const N: usize> Future for Pinned<N> {
            type Output = usize;

            fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<usize> {
                let this = self.as_ref().get_ref();
                let address = std::ptr::from_ref(this).addr();
                if let Some(previous) = this.location.replace(Some(address)) {
                    assert_eq!(previous, address);
                    Poll::Ready(this.payload.len())
                } else {
                    *lock(&this.saved) = Some(cx.waker().clone());
                    cx.waker().wake_by_ref();
                    Poll::Pending
                }
            }
        }

        impl<const N: usize> Drop for Pinned<N> {
            fn drop(&mut self) {
                assert_eq!(self.location.get(), Some(std::ptr::from_ref(self).addr()));
                self.drops.fetch_add(1, Ordering::SeqCst);
            }
        }

        fn check<const N: usize>() {
            let drops = Arc::new(AtomicUsize::new(0));
            let saved = Arc::new(Mutex::new(None));
            let (scheduler, task, mut join) = setup(Pinned {
                location: std::cell::Cell::new(None),
                drops: drops.clone(),
                saved: saved.clone(),
                payload: [0; N],
                _pin: std::marker::PhantomPinned,
            });
            assert!(scheduler.run());
            assert!(scheduler.run());
            assert_eq!(poll_join(&mut join), Poll::Ready(Ok(N)));
            assert_eq!(drops.load(Ordering::SeqCst), 1);
            drop(task);
            drop(join);
            let stale = lock(&saved).take().unwrap();
            stale.wake();
            assert!(!scheduler.run());
            assert_eq!(drops.load(Ordering::SeqCst), 1);
        }

        check::<0>();
        check::<1024>();
    }

    #[test]
    fn detaching_does_not_cancel_and_discards_one_result() {
        struct Value(Arc<AtomicUsize>);
        impl Drop for Value {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
        let drops = Arc::new(AtomicUsize::new(0));
        let output_drops = drops.clone();
        let (scheduler, _task, join) = setup(async move {
            yield_now().await;
            Value(output_drops)
        });
        drop(join);
        assert!(scheduler.run());
        assert!(scheduler.run());
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        assert_eq!(scheduler.finished.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn actual_wake_pending_transitions_cover_both_orders() {
        // The atomic transitions serialize wake and return-Pending into
        // these two relevant orders. This is an exhaustive test of
        // the implementation's transition functions, not a claimed Loom run.
        for wake_first in [true, false] {
            let state = ScheduleState::new();
            assert_eq!(state.begin(), Begin::Poll);
            let mut enqueue_count = 0;
            if wake_first {
                enqueue_count += usize::from(state.wake());
                enqueue_count += usize::from(state.pending() == Pending::Requeue);
            } else {
                assert_eq!(state.pending(), Pending::Idle);
                enqueue_count += usize::from(state.wake());
            }
            assert_eq!(enqueue_count, 1);
            assert!(!state.wake());
            assert_eq!(state.begin(), Begin::Poll);
        }
    }

    #[test]
    fn actual_abort_pending_transitions_cover_both_orders() {
        for abort_first in [true, false] {
            let state = ScheduleState::new();
            assert_eq!(state.begin(), Begin::Poll);
            if abort_first {
                assert!(!state.abort());
                assert_eq!(state.pending(), Pending::Cancel(CancelReason::Abort));
            } else {
                assert_eq!(state.pending(), Pending::Idle);
                assert!(state.abort());
                assert_eq!(state.begin(), Begin::Cancel(CancelReason::Abort));
            }
            assert!(state.is_complete());
            assert!(!state.wake());
            assert!(!state.abort());
            assert_eq!(state.begin(), Begin::Skip);
        }
    }
}
