//! Multi-worker execution built on the same task ownership protocol as P0.

use std::cell::Cell;
use std::collections::VecDeque;
use std::fmt;
use std::future::Future;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, TryLockError, Weak};
use std::thread::{self, JoinHandle as WorkerThread};

use zrun_task::{JoinHandle, Scheduler, Task, TaskRef};
use zrun_time::{Driver, Timer};

use crate::parking::WorkerState;
use crate::{DEFAULT_MAX_TASKS, INLINE_REPOLLS, Parker, Runtime, RuntimeStats, SpawnError, lock};

const MAX_WORKERS: usize = 256;
const STEAL_LIMIT: usize = 8;
// A local batch trades queue-lock traffic for steal visibility. Reserve one
// shared runnable per peer before a poll that may block, then batch the rest.
const LOCAL_BATCH: usize = 32;
const SUBMISSION_CHUNK: usize = 8;
const PUBLISH_PROBES: usize = 2;
const PRODUCER_LANE_DEPTH: usize = 64;
const RETAINED_LIMIT: usize = 4;
const RETAINED_TURNS: usize = 3;
const RETIRE_BATCH: usize = 32;
const IDLE_SPINS: usize = 128;
const IDLE_YIELDS: usize = 1;

#[derive(Clone, Copy)]
enum Search {
    Local,
    LocalBeforePark,
    Opportunistic,
    BeforePark,
}

enum Arrival {
    Spawn,
    Wake,
}

static NEXT_PRODUCER: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    static PRODUCER_LANE: Cell<usize> = Cell::new(NEXT_PRODUCER.fetch_add(1, Ordering::Relaxed));
    static CURRENT_WORKER: Cell<Option<(usize, usize)>> = const { Cell::new(None) };
    static LOCAL_RETIREMENT: LocalRetirement = const { LocalRetirement {
        pool: Cell::new(0),
        lane: Cell::new(0),
        counts: [const { Cell::new(0) }; MAX_WORKERS],
        total: Cell::new(0),
    } };
}

struct LocalRetirement {
    pool: Cell<usize>,
    lane: Cell<usize>,
    counts: [Cell<usize>; MAX_WORKERS],
    total: Cell<usize>,
}

// Each worker writes its queue mutex and indices frequently. Keep neighboring
// queues on separate cache lines, including on machines with adjacent-line prefetch.
#[repr(align(128))]
#[derive(Default)]
struct Worker {
    ready: Mutex<VecDeque<TaskRef>>,
    buffered: AtomicBool,
    retained: AtomicUsize,
    parker: Arc<Parker>,
}

#[repr(align(128))]
struct ReadyMask {
    words: [AtomicU64; 4],
}

impl ReadyMask {
    fn new() -> Self {
        Self {
            words: std::array::from_fn(|_| AtomicU64::new(0)),
        }
    }

    #[inline(always)]
    fn set(&self, worker: usize) {
        self.words[worker / 64].fetch_or(1 << (worker % 64), Ordering::SeqCst);
        std::sync::atomic::fence(Ordering::SeqCst);
    }

    #[inline(always)]
    fn clear(&self, worker: usize) {
        self.words[worker / 64].fetch_and(!(1 << (worker % 64)), Ordering::Release);
    }

    #[inline(always)]
    fn is_set(&self, worker: usize, order: Ordering) -> bool {
        self.words[worker / 64].load(order) & (1 << (worker % 64)) != 0
    }

    #[inline(always)]
    fn any(&self, workers: usize, order: Ordering) -> bool {
        (0..workers.div_ceil(64)).any(|word| {
            let mask = if (word + 1) * 64 <= workers {
                u64::MAX
            } else {
                (1 << (workers % 64)) - 1
            };
            self.words[word].load(order) & mask != 0
        })
    }

    fn steal_from(
        &self,
        own: usize,
        workers: usize,
        order: Ordering,
        mut inspect: impl FnMut(usize) -> Option<TaskRef>,
    ) -> Option<TaskRef> {
        let word_count = workers.div_ceil(64);
        let start_word = own / 64;
        let words: [u64; 4] = std::array::from_fn(|word| {
            if word < word_count {
                self.words[word].load(order)
            } else {
                0
            }
        });
        for word_offset in 0..word_count {
            let word_index = (start_word + word_offset) % word_count;
            let mut mask = words[word_index];
            if (word_index + 1) * 64 > workers {
                mask &= (1 << (workers % 64)) - 1;
            }
            if word_offset == 0 {
                let next = own % 64 + 1;
                if next == 64 {
                    mask = 0;
                } else {
                    mask &= !((1 << next) - 1);
                }
            }
            while mask != 0 {
                let peer = word_index * 64 + mask.trailing_zeros() as usize;
                if peer != own
                    && let Some(task) = inspect(peer)
                {
                    return Some(task);
                }
                mask &= mask - 1;
            }
            if word_offset + 1 == word_count {
                let mut wrap = words[start_word];
                let before = own % 64;
                if before == 0 {
                    wrap = 0;
                } else {
                    wrap &= (1 << before) - 1;
                }
                while wrap != 0 {
                    let peer = start_word * 64 + wrap.trailing_zeros() as usize;
                    if let Some(task) = inspect(peer) {
                        return Some(task);
                    }
                    wrap &= wrap - 1;
                }
            }
        }
        None
    }
}

struct Active {
    next_id: u64,
    admitted: usize,
    tasks: Vec<TaskRef>,
}

#[repr(align(64))]
struct RetiredLane {
    count: AtomicUsize,
}

#[repr(align(128))]
struct RegistryShard {
    state: Mutex<Active>,
    retired: Box<[RetiredLane]>,
    capacity: usize,
    scheduler: Arc<ShardScheduler>,
}

struct ShardScheduler {
    pool: Weak<SharedPool>,
}

impl Scheduler for ShardScheduler {
    fn enqueue(&self, task: TaskRef) {
        if let Some(pool) = self.pool.upgrade() {
            pool.schedule(task, Arrival::Wake);
        }
    }

    fn finished(&self, task: &Task) {
        if let Some(pool) = self.pool.upgrade() {
            pool.retire(task.id() as u8 as usize);
        }
    }
}

struct SharedPool {
    closed: AtomicBool,
    worker_driven_io: bool,
    worker_state: WorkerState,
    route: AtomicUsize,
    limit: usize,
    active: Box<[RegistryShard]>,
    workers: Box<[Worker]>,
    ready_mask: ReadyMask,
    clock: Driver,
}

// An iterator or rejected future may panic after an earlier admission.
// Publish admitted tasks during unwinding as well as on normal return.
struct Submission<'a> {
    pool: &'a SharedPool,
    ready: &'a mut Vec<TaskRef>,
    owner: usize,
    local: bool,
}

impl Drop for Submission<'_> {
    fn drop(&mut self) {
        if !self.ready.is_empty() {
            self.pool
                .publish_tasks(self.ready.drain(..), self.owner, self.local, Arrival::Spawn);
        }
    }
}

impl SharedPool {
    fn spawn<F>(self: &Arc<Self>, future: F) -> Result<JoinHandle<F::Output>, SpawnError>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        let caller = self.local_worker();
        // Keep independent external producers on separate injection queues.
        // Peers retain the ordinary wake and bounded steal paths.
        let owner = caller.unwrap_or_else(|| {
            if self.worker_driven_io {
                self.route.fetch_add(1, Ordering::Relaxed) % self.workers.len()
            } else {
                PRODUCER_LANE
                    .try_with(Cell::get)
                    .unwrap_or_else(|_| self.route.fetch_add(1, Ordering::Relaxed))
                    % self.workers.len()
            }
        });
        let preferred = owner % self.active.len();
        let (task, join) = self.admit(preferred, future)?;
        let backlog = self.publish(task, owner, caller.is_some(), Arrival::Spawn);
        // Once the owner has a full steal batch waiting, let this producer
        // try another queue. No extra queue lock or depth counter is needed.
        let lane_depth = if self.workers.len() <= 8 {
            PRODUCER_LANE_DEPTH
        } else {
            PRODUCER_LANE_DEPTH * 64
        };
        if backlog > lane_depth && caller.is_none() && !self.worker_driven_io {
            let _ = PRODUCER_LANE.try_with(|lane| lane.set(owner + 1));
        }
        Ok(join)
    }

    fn spawn_batch<F>(
        self: &Arc<Self>,
        futures: impl IntoIterator<Item = F>,
    ) -> Vec<Result<JoinHandle<F::Output>, SpawnError>>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        let mut futures = futures.into_iter();
        let caller = self.local_worker();
        let mut results = Vec::new();
        let mut ready = Vec::with_capacity(SUBMISSION_CHUNK);
        while let Some(first) = futures.next() {
            let owner = caller
                .unwrap_or_else(|| self.route.fetch_add(1, Ordering::Relaxed) % self.workers.len());
            let preferred = owner % self.active.len();
            let submission = Submission {
                pool: self,
                ready: &mut ready,
                owner,
                local: caller.is_some(),
            };
            for future in std::iter::once(first).chain(futures.by_ref().take(SUBMISSION_CHUNK - 1))
            {
                results.push(self.admit(preferred, future).map(|(task, join)| {
                    submission.ready.push(task);
                    join
                }));
            }
        }
        results
    }

    fn admit<F>(
        self: &Arc<Self>,
        preferred: usize,
        future: F,
    ) -> Result<(TaskRef, JoinHandle<F::Output>), SpawnError>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        // Keep the future outside the guards until admission is certain. A
        // rejected future's destructor can reenter this pool.
        let mut future = Some(future);
        let (first, rest) = self.active.split_at(preferred);
        for shard in rest.iter().chain(first) {
            let mut active = lock(&shard.state);
            // Close drains this same shard before returning. An admission
            // that observes open while holding its shard is registered in
            // the shutdown snapshot.
            if self.closed.load(Ordering::Acquire) {
                return Err(SpawnError::Shutdown);
            }
            if active.admitted == shard.capacity {
                let retired = shard
                    .retired
                    .iter()
                    .map(|lane| lane.count.swap(0, Ordering::AcqRel))
                    .sum::<usize>();
                active.admitted -= retired;
                if active.admitted == shard.capacity {
                    drop(active);
                    continue;
                }
            }
            let retired = if active.tasks.len() == shard.capacity {
                self.compact_retired(&mut active)
            } else {
                Vec::new()
            };
            let result = self.register(shard, &mut active, &mut future);
            drop(active);
            // A final TaskRef can run a user result destructor. Do not let
            // such a destructor reenter the registry while its shard is locked.
            drop(retired);
            match result {
                Err(SpawnError::AtCapacity { .. }) => continue,
                result => return result,
            }
        }
        Err(SpawnError::AtCapacity {
            capacity: self.limit,
        })
    }

    fn register<F>(
        &self,
        shard: &RegistryShard,
        active: &mut Active,
        future: &mut Option<F>,
    ) -> Result<(TaskRef, JoinHandle<F::Output>), SpawnError>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        let id = active.next_id;
        // The low byte identifies the immutable registration shard, even if
        // stealing or a remote wake later runs this task on another worker.
        active.next_id = id
            .checked_add(MAX_WORKERS as u64)
            .ok_or(SpawnError::IdExhausted)?;
        let scheduler = Arc::downgrade(&shard.scheduler);
        let scheduler: Weak<dyn Scheduler> = scheduler;
        let future = future.take().expect("admission consumes the future once");
        let (task, join) = Task::allocate(id, future, scheduler);
        task.set_registry_index(active.tasks.len());
        active.tasks.push(task.clone());
        active.admitted += 1;
        Ok((task, join))
    }

    fn compact_retired(&self, active: &mut Active) -> Vec<TaskRef> {
        let mut retired = Vec::new();
        let mut index = 0;
        while index < active.tasks.len() {
            if active.tasks[index].is_complete() {
                retired.push(active.tasks.swap_remove(index));
            } else {
                index += 1;
            }
        }
        retired
    }

    fn local_worker(&self) -> Option<usize> {
        let identity = std::ptr::from_ref(self) as usize;
        CURRENT_WORKER
            .try_with(|cell| cell.get())
            .ok()
            .flatten()
            .filter(|(pool, _)| *pool == identity)
            .map(|(_, worker)| worker)
    }

    fn retire(&self, shard: usize) {
        let identity = std::ptr::from_ref(self) as usize;
        let retired = LOCAL_RETIREMENT.try_with(|local| {
            if local.pool.get() != identity {
                return None;
            }
            local.counts[shard].set(local.counts[shard].get() + 1);
            let total = local.total.get() + 1;
            local.total.set(total);
            Some(total >= RETIRE_BATCH)
        });
        if retired == Ok(Some(true)) {
            self.flush_retired();
        } else if retired != Ok(Some(false)) {
            self.active[shard].retired[self.workers.len()]
                .count
                .fetch_add(1, Ordering::Release);
        }
    }

    fn flush_retired(&self) {
        let identity = std::ptr::from_ref(self) as usize;
        let _ = LOCAL_RETIREMENT.try_with(|local| {
            if local.pool.get() != identity || local.total.get() == 0 {
                return;
            }
            for (index, count) in local.counts[..self.active.len()].iter().enumerate() {
                let count = count.replace(0);
                if count != 0 {
                    self.active[index].retired[local.lane.get()]
                        .count
                        .fetch_add(count, Ordering::Release);
                }
            }
            local.total.set(0);
        });
    }

    fn next_task(
        &self,
        own: usize,
        local: &mut VecDeque<TaskRef>,
        retained: &mut VecDeque<TaskRef>,
        retained_turns: &mut usize,
        search: Search,
    ) -> Option<TaskRef> {
        let worker = &self.workers[own];
        let mut pop_ready = || {
            if let Some(task) = local.pop_front() {
                if local.is_empty() {
                    worker.buffered.store(false, Ordering::Relaxed);
                }
                return Some(task);
            }
            let order = if matches!(search, Search::LocalBeforePark | Search::BeforePark) {
                Ordering::SeqCst
            } else {
                Ordering::Acquire
            };
            if !self.ready_mask.is_set(own, order) {
                return None;
            }
            let mut ready = lock(&worker.ready);
            let reserve = self.workers.len() - 1;
            let take = ready.len().saturating_sub(reserve).clamp(1, LOCAL_BATCH);
            let take = take.min(ready.len());
            local.extend(ready.drain(..take));
            let task = local.pop_front();
            if task.is_some() && ready.is_empty() {
                self.ready_mask.clear(own);
            }
            worker.buffered.store(!local.is_empty(), Ordering::Relaxed);
            let handoff = !self.worker_driven_io && !ready.is_empty();
            drop(ready);
            if handoff {
                self.notify_peer(own);
            }
            task
        };
        let mut pop_retained = || {
            let task = retained.pop_front();
            if task.is_some() {
                worker.retained.store(retained.len(), Ordering::Relaxed);
            }
            task
        };
        if *retained_turns != 0
            && let Some(task) = pop_retained()
        {
            *retained_turns -= 1;
            return Some(task);
        }
        *retained_turns = RETAINED_TURNS;
        let task = pop_ready().or_else(pop_retained);
        task.or_else(|| match search {
            Search::Local | Search::LocalBeforePark => None,
            Search::Opportunistic | Search::BeforePark => self.steal(own, local, search),
        })
    }

    fn steal(&self, own: usize, local: &mut VecDeque<TaskRef>, search: Search) -> Option<TaskRef> {
        let order = if matches!(search, Search::BeforePark) {
            Ordering::SeqCst
        } else {
            Ordering::Acquire
        };
        self.ready_mask
            .steal_from(own, self.workers.len(), order, |peer_index| {
                let peer = &self.workers[peer_index];
                // This is only a steal hint. The owner still locks its queue and
                // publishes/consumes wake tokens under the existing handshake.
                let (first, more) = {
                    let mut victim = match peer.ready.try_lock() {
                        Ok(victim) => victim,
                        // On the final check, a busy queue can be the only
                        // source of work left by a worker about to block in poll.
                        Err(TryLockError::WouldBlock)
                            if matches!(search, Search::BeforePark) && !self.worker_driven_io =>
                        {
                            lock(&peer.ready)
                        }
                        Err(TryLockError::WouldBlock) => return None,
                        Err(TryLockError::Poisoned(error)) => error.into_inner(),
                    };
                    let first = victim.pop_back()?;
                    let reserve = self.workers.len().saturating_sub(1);
                    let take = victim.len().saturating_sub(reserve).min(STEAL_LIMIT - 1);
                    for _ in 0..take {
                        local.push_back(victim.pop_back().expect("steal bounds victim length"));
                    }
                    if victim.is_empty() {
                        self.ready_mask.clear(peer_index);
                    }
                    (first, !victim.is_empty())
                };
                if more && !self.worker_driven_io {
                    self.notify_peer(own);
                }
                self.workers[own]
                    .buffered
                    .store(!local.is_empty(), Ordering::Relaxed);
                Some(first)
            })
    }

    fn close(&self) {
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        // An admission already holding a shard is collected before draining
        // it. A later admission under the same lock observes closed.
        let tasks: Vec<_> = self
            .active
            .iter()
            .map(|shard| std::mem::take(&mut lock(&shard.state).tasks))
            .collect();
        self.clock.shutdown();
        for worker in &self.workers {
            worker.parker.notify();
        }
        // Task::shutdown leaves an in-progress poll in the worker's ownership.
        // That worker resolves the cancellation once its poll returns.
        for task in tasks.into_iter().flatten() {
            task.shutdown();
        }
        for (worker_index, worker) in self.workers.iter().enumerate() {
            let mut ready = lock(&worker.ready);
            let pending = std::mem::take(&mut *ready);
            self.ready_mask.clear(worker_index);
            drop(pending);
        }
    }

    fn work(
        self: &Arc<Self>,
        own: usize,
        #[cfg(feature = "io")] mut poller: Option<zrun_io::Poller>,
    ) {
        let identity = Arc::as_ptr(self) as usize;
        CURRENT_WORKER.set(Some((identity, own)));
        LOCAL_RETIREMENT.with(|local| {
            local.pool.set(identity);
            local.lane.set(own);
            local.total.set(0);
        });
        let worker = &self.workers[own];
        #[cfg(feature = "io")]
        let _driver = match &poller {
            Some(poller) => worker
                .parker
                .register_runner(crate::Runner::Io(thread::current().id(), poller.notifier())),
            None => worker.parker.register(),
        };
        #[cfg(not(feature = "io"))]
        let _driver = worker.parker.register();
        #[cfg(feature = "io")]
        let mut io_budget = 32;
        let mut local = VecDeque::new();
        let mut retained = VecDeque::new();
        let mut retained_turns = RETAINED_TURNS;
        let mut recently_ran = false;
        while !self.closed.load(Ordering::Acquire) {
            // The first worker owns timer turns. Other workers can register
            // timers concurrently and notify that worker's parker.
            if own == 0 {
                self.clock.turn();
            }
            #[cfg(feature = "io")]
            if let Some(poller) = &mut poller {
                if io_budget == 0 {
                    if poller.poll(Some(std::time::Duration::ZERO)).is_err() {
                        self.close();
                        break;
                    }
                    io_budget = 32;
                }
                io_budget -= 1;
            }
            let mut task = self.next_task(
                own,
                &mut local,
                &mut retained,
                &mut retained_turns,
                Search::Local,
            );
            if task.is_none() {
                self.flush_retired();
                // Arm before spinning so a queue-specific wake can deliver
                // directly instead of relying on the single searcher to find
                // and relay it.
                worker.parker.parking.arm();
                let primary_searcher = self.worker_state.enter_search();
                let search = if primary_searcher {
                    Search::Opportunistic
                } else {
                    Search::Local
                };
                if recently_ran && primary_searcher {
                    for _ in 0..IDLE_SPINS {
                        if self.has_visible_work(own) {
                            task = self.next_task(
                                own,
                                &mut local,
                                &mut retained,
                                &mut retained_turns,
                                search,
                            );
                            if task.is_some() {
                                break;
                            }
                        }
                        std::hint::spin_loop();
                    }
                    for _ in 0..IDLE_YIELDS {
                        if task.is_some() {
                            break;
                        }
                        thread::yield_now();
                        task = self.next_task(
                            own,
                            &mut local,
                            &mut retained,
                            &mut retained_turns,
                            search,
                        );
                    }
                }
                if task.is_none() {
                    // A notification may have consumed the spin arm. Re-arm
                    // before the queue check that precedes parking.
                    worker.parker.parking.arm();
                    if self.closed.load(Ordering::Acquire) {
                        worker.parker.parking.disarm();
                        if primary_searcher {
                            self.worker_state.leave_search();
                        }
                        break;
                    }
                    task = self.next_task(
                        own,
                        &mut local,
                        &mut retained,
                        &mut retained_turns,
                        if primary_searcher {
                            Search::Opportunistic
                        } else {
                            Search::Local
                        },
                    );
                }
                if task.is_some() {
                    let last_searcher = primary_searcher && self.worker_state.leave_search();
                    worker.parker.parking.disarm();
                    if last_searcher && self.has_surplus_work(&local, &retained, own) {
                        self.notify_peer(own);
                    }
                } else {
                    if primary_searcher {
                        self.worker_state.prepare_park();
                    } else {
                        self.worker_state.enter_park();
                    }
                    std::sync::atomic::fence(Ordering::SeqCst);
                    task = self.next_task(
                        own,
                        &mut local,
                        &mut retained,
                        &mut retained_turns,
                        if primary_searcher {
                            Search::BeforePark
                        } else {
                            Search::LocalBeforePark
                        },
                    );
                    if task.is_some() {
                        self.worker_state.leave_park();
                        worker.parker.parking.disarm();
                    }
                }
                if task.is_none() {
                    #[cfg(feature = "io")]
                    if let Some(poller) = &mut poller {
                        let result = poller.poll(self.clock.next_timeout());
                        self.worker_state.leave_park();
                        worker.parker.parking.disarm();
                        recently_ran = false;
                        if result.is_err() {
                            self.close();
                            break;
                        }
                        io_budget = 32;
                        continue;
                    }
                    if own == 0 {
                        match self.clock.next_timeout() {
                            Some(timeout) if timeout.is_zero() => {}
                            Some(timeout) => thread::park_timeout(timeout),
                            None => thread::park(),
                        }
                    } else {
                        thread::park();
                    }
                    self.worker_state.leave_park();
                    worker.parker.parking.disarm();
                    recently_ran = false;
                    continue;
                }
            }
            let Some(task) = task else { continue };
            task.run_owned_with(
                INLINE_REPOLLS,
                |task| {
                    // Only continuations may be retained. Fresh arrivals keep a
                    // turn after each bounded set of local polls.
                    if retained.len() < RETAINED_LIMIT {
                        retained.push_back(task);
                        worker.retained.store(retained.len(), Ordering::Relaxed);
                    } else {
                        self.publish(task, own, true, Arrival::Wake);
                    }
                },
                |task| Scheduler::finished(self.as_ref(), task),
            );
            recently_ran = true;
        }
        self.flush_retired();
        LOCAL_RETIREMENT.with(|local| local.pool.set(0));
        worker.buffered.store(false, Ordering::Relaxed);
        worker.retained.store(0, Ordering::Relaxed);
    }
}

impl SharedPool {
    fn schedule(&self, task: TaskRef, arrival: Arrival) {
        let caller = self.local_worker();
        let owner = caller
            .unwrap_or_else(|| self.route.fetch_add(1, Ordering::Relaxed) % self.workers.len());
        self.publish(task, owner, caller.is_some(), arrival);
    }

    fn publish(&self, task: TaskRef, owner: usize, local: bool, arrival: Arrival) -> usize {
        self.publish_tasks(std::iter::once(task), owner, local, arrival)
    }

    fn publish_tasks(
        &self,
        tasks: impl IntoIterator<Item = TaskRef>,
        mut owner: usize,
        local: bool,
        arrival: Arrival,
    ) -> usize {
        let probe = self.workers.len() <= 8 && !local && matches!(arrival, Arrival::Spawn);
        let mut ready = if probe {
            match self.try_publish_queue(owner) {
                Some((actual, ready)) => {
                    owner = actual;
                    ready
                }
                None => lock(&self.workers[owner].ready),
            }
        } else {
            lock(&self.workers[owner].ready)
        };
        let worker = &self.workers[owner];
        let (visible_backlog, owner_had_work) = {
            if self.closed.load(Ordering::Acquire) {
                return 0;
            }
            let was_empty = ready.is_empty();
            let owner_had_work = !was_empty;
            ready.extend(tasks);
            if was_empty && !ready.is_empty() {
                self.ready_mask.set(owner);
            }
            let backlog = ready.len();
            (
                backlog
                    + usize::from(worker.buffered.load(Ordering::Relaxed))
                    + worker.retained.load(Ordering::Relaxed),
                owner_had_work,
            )
        };
        // Only work observed under the queue lock can coalesce this wake.
        // Relaxed buffered/retained hints may still report local work after
        // its owner has drained it and parked; they cannot own a notification.
        // A consumer relays existing queued work before entering poll.
        if !local && !self.worker_driven_io && owner_had_work && matches!(arrival, Arrival::Spawn) {
            return visible_backlog;
        }
        if local && matches!(arrival, Arrival::Wake) {
            return visible_backlog;
        }
        self.wake_one(owner, !local && matches!(arrival, Arrival::Wake));
        visible_backlog
    }

    fn try_publish_queue(
        &self,
        preferred: usize,
    ) -> Option<(usize, MutexGuard<'_, VecDeque<TaskRef>>)> {
        let probes = if self.workers.len() <= 4 {
            self.workers.len()
        } else {
            PUBLISH_PROBES
        };
        for offset in 0..probes {
            let owner = (preferred + offset) % self.workers.len();
            match self.workers[owner].ready.try_lock() {
                Ok(ready) => return Some((owner, ready)),
                Err(TryLockError::WouldBlock) => {}
                Err(TryLockError::Poisoned(error)) => return Some((owner, error.into_inner())),
            }
        }
        None
    }

    fn notify_peer(&self, owner: usize) {
        self.wake_parked_peer(owner, false);
    }

    fn has_surplus_work(
        &self,
        local: &VecDeque<TaskRef>,
        retained: &VecDeque<TaskRef>,
        own: usize,
    ) -> bool {
        !local.is_empty()
            || !retained.is_empty()
            || self.ready_mask.any(self.workers.len(), Ordering::Acquire)
            || self.workers.iter().enumerate().any(|(index, peer)| {
                index != own
                    && (peer.buffered.load(Ordering::Acquire)
                        || peer.retained.load(Ordering::Acquire) != 0)
            })
    }

    fn has_visible_work(&self, own: usize) -> bool {
        let worker = &self.workers[own];
        self.ready_mask.any(self.workers.len(), Ordering::Acquire)
            || worker.buffered.load(Ordering::Acquire)
            || worker.retained.load(Ordering::Acquire) != 0
    }

    fn wake_one(&self, owner: usize, direct_owner: bool) {
        if direct_owner && self.workers[owner].parker.notify_waiter() {
            return;
        }
        if direct_owner {
            self.wake_parked_peer(owner, true);
            return;
        }
        if self.worker_state.request_wake() {
            self.wake_parked_peer(owner, !direct_owner);
        }
    }

    fn wake_parked_peer(&self, owner: usize, prefer_owner: bool) {
        let len = self.workers.len();
        if prefer_owner && self.workers[owner].parker.notify_waiter() {
            return;
        }
        for offset in 1..len {
            let peer = &self.workers[(owner + offset) % len].parker;
            // Peer stealing is opportunistic. Only claim an armed wait
            // rather than writing to running peers' parking cache lines.
            if peer.parking.is_armed() && peer.notify_waiter() {
                break;
            }
        }
    }
}

impl Scheduler for SharedPool {
    fn enqueue(&self, task: TaskRef) {
        self.schedule(task, Arrival::Wake);
    }

    fn finished(&self, task: &Task) {
        self.retire(task.id() as u8 as usize);
    }
}

/// A bounded runtime with worker-local ready queues and bounded stealing.
///
/// Worker threads make progress independently of the caller. The root future
/// passed to [Self::block_on] is driven by the caller and may borrow its stack.
/// A worker has the usual cooperative Future contract: its poll must return.
pub struct Pool {
    shared: Arc<SharedPool>,
    workers: Vec<WorkerThread<()>>,
    root: Runtime,
}

impl fmt::Debug for Pool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Pool")
            .field("workers", &self.shared.workers.len())
            .field("capacity", &self.shared.limit)
            .finish_non_exhaustive()
    }
}

impl Pool {
    /// Start worker threads with the default active-task limit.
    ///
    /// # Errors
    ///
    /// Returns an error for an invalid worker count or OS thread-creation failure.
    pub fn new(workers: usize) -> io::Result<Self> {
        Self::with_max_tasks(workers, DEFAULT_MAX_TASKS)
    }

    /// Start between one and 256 workers with a shared task and timer capacity.
    ///
    /// # Errors
    ///
    /// Returns an error for an invalid capacity or OS thread-creation failure.
    pub fn with_max_tasks(workers: usize, max_tasks: usize) -> io::Result<Self> {
        Self::start(
            workers,
            max_tasks,
            #[cfg(feature = "io")]
            None,
        )
    }

    /// Start a worker-driven poller with the default active-task limit.
    ///
    /// # Errors
    ///
    /// Returns an invalid worker count, poller creation or worker creation error.
    #[cfg(feature = "io")]
    pub fn new_with_io(workers: usize) -> io::Result<(Self, zrun_io::Handle)> {
        Self::with_max_tasks_and_io(workers, DEFAULT_MAX_TASKS)
    }

    /// Start the pool with a poller driven by its first worker.
    ///
    /// The returned handle registers descriptors on that worker's poller.
    ///
    /// # Errors
    ///
    /// Returns an invalid capacity, poller creation or worker creation error.
    #[cfg(feature = "io")]
    pub fn with_max_tasks_and_io(
        workers: usize,
        max_tasks: usize,
    ) -> io::Result<(Self, zrun_io::Handle)> {
        let poller = zrun_io::Poller::new()?;
        let handle = poller.handle().clone();
        Ok((Self::start(workers, max_tasks, Some(poller))?, handle))
    }

    fn start(
        workers: usize,
        max_tasks: usize,
        #[cfg(feature = "io")] mut poller: Option<zrun_io::Poller>,
    ) -> io::Result<Self> {
        if !(1..=MAX_WORKERS).contains(&workers) || max_tasks == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "pool needs between one and 256 workers and positive task capacity",
            ));
        }
        let queues: Box<[_]> = (0..workers).map(|_| Worker::default()).collect();
        let clock_worker = queues[0].parker.clone();
        let shards = workers.min(max_tasks);
        let active: Vec<_> = (0..shards)
            .map(|index| {
                (
                    Mutex::new(Active {
                        next_id: index as u64,
                        admitted: 0,
                        tasks: Vec::new(),
                    }),
                    (0..=workers)
                        .map(|_| RetiredLane {
                            count: AtomicUsize::new(0),
                        })
                        .collect::<Box<[_]>>(),
                    max_tasks / shards + usize::from(index < max_tasks % shards),
                )
            })
            .collect();
        #[cfg(feature = "io")]
        let worker_driven_io = poller.is_some();
        #[cfg(not(feature = "io"))]
        let worker_driven_io = false;
        let shared = Arc::new_cyclic(|pool| {
            let active = active
                .into_iter()
                .map(|(state, retired, capacity)| RegistryShard {
                    state,
                    retired,
                    capacity,
                    scheduler: Arc::new(ShardScheduler { pool: pool.clone() }),
                })
                .collect();
            SharedPool {
                closed: AtomicBool::new(false),
                worker_driven_io,
                worker_state: WorkerState::default(),
                route: AtomicUsize::new(0),
                limit: max_tasks,
                active,
                workers: queues,
                ready_mask: ReadyMask::new(),
                clock: Driver::new(max_tasks, Arc::new(move || clock_worker.notify())),
            }
        });
        let mut pool = Self {
            shared,
            workers: Vec::with_capacity(workers),
            root: Runtime::new(),
        };
        // In worker-driven I/O pools, helpers avoid optimistic peer scans
        // to reduce contention on the I/O worker's newly published work.
        // Every helper still scans after arming its park handshake.
        for index in 0..workers {
            let shared = pool.shared.clone();
            #[cfg(feature = "io")]
            let worker_poller = poller.take();
            let worker = thread::Builder::new()
                .name(format!("zrun-worker-{index}"))
                .spawn(move || {
                    shared.work(
                        index,
                        #[cfg(feature = "io")]
                        worker_poller,
                    );
                })?;
            pool.workers.push(worker);
        }
        Ok(pool)
    }

    /// Admit a future to the shared worker pool.
    ///
    /// # Errors
    ///
    /// Returns an error when admission is closed or at capacity.
    pub fn spawn<F>(&self, future: F) -> Result<JoinHandle<F::Output>, SpawnError>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        self.shared.spawn(future)
    }

    /// Admit futures in bounded chunks, publishing each chunk together.
    ///
    /// Results preserve input order. Each future is admitted independently.
    /// Jobs earlier in the batch may run before this method returns.
    pub fn spawn_batch<F>(
        &self,
        futures: impl IntoIterator<Item = F>,
    ) -> Vec<Result<JoinHandle<F::Output>, SpawnError>>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        self.shared.spawn_batch(futures)
    }

    /// Obtain a cross-thread handle for admission to this pool.
    pub fn spawner(&self) -> PoolSpawner {
        PoolSpawner(Arc::downgrade(&self.shared))
    }

    /// Obtain the timer driven by the pool.
    pub fn timer(&self) -> Timer {
        self.shared.clock.timer()
    }

    /// Drive a root future on the calling thread while pool workers run tasks.
    pub fn block_on<F: Future>(&mut self, future: F) -> F::Output {
        self.root.block_on(future)
    }

    /// Observe currently admitted tasks, queued tasks and outstanding timers.
    pub fn stats(&self) -> RuntimeStats {
        RuntimeStats {
            active_tasks: self
                .shared
                .active
                .iter()
                .map(|shard| {
                    let active = lock(&shard.state).admitted;
                    let retired = shard
                        .retired
                        .iter()
                        .map(|lane| lane.count.load(Ordering::Acquire))
                        .sum();
                    active.saturating_sub(retired)
                })
                .sum(),
            queued_tasks: self
                .shared
                .workers
                .iter()
                .map(|worker| {
                    lock(&worker.ready).len()
                        + usize::from(worker.buffered.load(Ordering::Relaxed))
                        + worker.retained.load(Ordering::Relaxed)
                })
                .sum(),
            timer_entries: self.shared.clock.len(),
        }
    }

    /// Close admission and request termination of all admitted tasks.
    ///
    /// A caller outside the pool also joins the worker threads. When invoked
    /// by one of the pool's own workers, all workers exit after their current
    /// cooperative polls return.
    pub fn shutdown(&mut self) {
        self.shared.close();
        let current = thread::current().id();
        if self
            .workers
            .iter()
            .any(|thread| thread.thread().id() == current)
        {
            self.workers.clear();
        } else {
            for worker in self.workers.drain(..) {
                let _ = worker.join();
            }
        }
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// A cross-thread admission handle that does not keep a closed pool alive.
#[derive(Clone, Debug)]
pub struct PoolSpawner(Weak<SharedPool>);

impl PoolSpawner {
    /// Admit a future to the pool.
    ///
    /// # Errors
    ///
    /// Returns an error when admission is closed or at capacity.
    pub fn spawn<F>(&self, future: F) -> Result<JoinHandle<F::Output>, SpawnError>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        self.0.upgrade().ok_or(SpawnError::Shutdown)?.spawn(future)
    }

    /// Admit futures in bounded chunks, returning one result per input.
    ///
    /// A dropped pool yields a shutdown error for every input.
    pub fn spawn_batch<F>(
        &self,
        futures: impl IntoIterator<Item = F>,
    ) -> Vec<Result<JoinHandle<F::Output>, SpawnError>>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        match self.0.upgrade() {
            Some(pool) => pool.spawn_batch(futures),
            None => futures
                .into_iter()
                .map(|_| Err(SpawnError::Shutdown))
                .collect(),
        }
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use std::future::{pending, poll_fn};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, mpsc};
    use std::task::Poll;
    use std::thread;
    use std::time::{Duration, Instant};

    use super::Pool;
    use crate::SpawnError;

    #[test]
    fn stale_local_work_hints_do_not_suppress_an_empty_queue_wake() {
        for retained in [false, true] {
            let mut pool = Pool::with_max_tasks(1, 4).unwrap();
            let deadline = Instant::now() + Duration::from_secs(3);
            while !pool.shared.worker_state.request_wake()
                || !pool.shared.workers[0].parker.parking.is_armed()
            {
                assert!(Instant::now() < deadline, "worker did not park");
                thread::yield_now();
            }
            // These relaxed atomics are advisory snapshots of worker-local
            // queues. A producer may observe an old nonempty value after the
            // worker has drained its local work and parked. Force that view.
            if retained {
                pool.shared.workers[0].retained.store(1, Ordering::Relaxed);
            } else {
                pool.shared.workers[0]
                    .buffered
                    .store(true, Ordering::Relaxed);
            }
            let (sent, received) = mpsc::channel();
            let job = pool.spawn(async move { sent.send(()).unwrap() }).unwrap();
            received.recv_timeout(Duration::from_secs(1)).unwrap();
            pool.block_on(job).unwrap();
            pool.shutdown();
        }
    }

    #[test]
    fn pool_reclaims_terminal_capacity_without_worker_registry_lock() {
        let mut pool = Pool::with_max_tasks(4, 4).unwrap();
        let mut handles: Vec<_> = (0..4)
            .map(|_| pool.spawn(pending::<()>()).unwrap())
            .collect();
        assert!(matches!(
            pool.spawn(pending::<()>()),
            Err(SpawnError::AtCapacity { capacity: 4 })
        ));

        let aborted = handles.pop().unwrap();
        aborted.abort();
        let result = pool.block_on(aborted);
        assert!(result.unwrap_err().is_cancelled());

        let deadline = Instant::now() + Duration::from_secs(1);
        let replacement = loop {
            match pool.spawn(pending::<()>()) {
                Ok(join) => break join,
                Err(SpawnError::AtCapacity { capacity: 4 }) if Instant::now() < deadline => {
                    std::thread::yield_now();
                }
                Err(error) => panic!("capacity was not reclaimed: {error}"),
            }
        };
        handles.push(replacement);
        pool.shutdown();
        for handle in handles {
            assert!(pool.block_on(handle).unwrap_err().is_shutdown());
        }
        assert_eq!(pool.stats().active_tasks, 0);
    }

    #[test]
    fn repeated_external_wake_reaches_idle_pool_promptly() {
        let mut pool = Pool::new(4).unwrap();
        let mut worst = Duration::ZERO;

        for _ in 0..2_000 {
            thread::sleep(Duration::from_millis(1));
            let ready = Arc::new(AtomicBool::new(false));
            let task_ready = ready.clone();
            let (registered, registration) = mpsc::channel();
            let (completed, completion) = mpsc::channel();
            pool.spawn(async move {
                poll_fn(|cx| {
                    if task_ready.load(Ordering::Acquire) {
                        Poll::Ready(())
                    } else {
                        registered.send(cx.waker().clone()).unwrap();
                        Poll::Pending
                    }
                })
                .await;
                completed.send(()).unwrap();
            })
            .unwrap();

            let waker = registration
                .recv_timeout(Duration::from_millis(20))
                .unwrap();
            let started = Instant::now();
            ready.store(true, Ordering::Release);
            waker.wake();
            completion.recv_timeout(Duration::from_millis(20)).unwrap();
            worst = worst.max(started.elapsed());
        }

        assert!(worst < Duration::from_millis(20));
        pool.shutdown();
        assert_eq!(pool.stats().active_tasks, 0);
    }
}
