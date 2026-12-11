use std::collections::{HashMap, VecDeque};
use std::future::{Future, poll_fn};
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use zrun::io::Handle;
use zrun::sync::{self, Receiver, Sender};
use zrun::{Timer, TimerError};

use crate::executor::{Executor, Spawner};
use crate::output::{Budget, Reservation};

use crate::plugin::Plugin;
use crate::policy::Gate;
use crate::process;

const MAX_COMMANDS: usize = 4_096;
const MAX_SCRIPT: usize = 65_536;
const MAX_TIMEOUT_MS: u64 = 3_600_000;
const DEFAULT_TIMEOUT_MS: u64 = 60_000;
pub(crate) const MAX_OUTPUT: usize = 65_536;
const PARALLEL: usize = 32;
const ADMISSION_CHUNK: usize = 8;
const BATCH_WINDOW: usize = 128;
const MAX_WAITERS: usize = 4_096;
const MAX_PENDING_BYTES: usize = 16 * 1024 * 1024;
const MAX_CACHE_ENTRIES: usize = 1_024;
const MAX_CACHE_BYTES: usize = 16 * 1024 * 1024;
const MAX_ENCODED_OUTPUT: usize = 32 * 1024 * 1024;
const MAX_RAW_OUTPUT: usize = 128 * 1024 * 1024;
const CACHE_SWEEP_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Reuse {
    pub scope: String,
    pub input_revision: String,
    pub ttl_ms: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Request {
    pub script: Arc<str>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Arc<Vec<String>>,
    pub cwd: Option<PathBuf>,
    #[serde(default = "default_timeout")]
    pub timeout_ms: u64,
    pub reuse: Option<Reuse>,
}

impl Request {
    pub(crate) fn new(script: String) -> Self {
        Self {
            script: script.into(),
            args: Arc::default(),
            cwd: None,
            timeout_ms: DEFAULT_TIMEOUT_MS,
            reuse: None,
        }
    }

    pub(crate) fn validate(&self) -> io::Result<()> {
        if self.script.len() > MAX_SCRIPT || self.script.as_bytes().contains(&0) {
            return Err(invalid("invalid script length or bytes"));
        }
        if self.args.len() > 128
            || self.args.iter().any(|arg| arg.as_bytes().contains(&0))
            || self.args.iter().map(String::len).sum::<usize>() > 8192
        {
            return Err(invalid("invalid positional arguments"));
        }
        if !(1..=MAX_TIMEOUT_MS).contains(&self.timeout_ms) {
            return Err(invalid("timeout_ms must be between 1 and 3600000"));
        }
        if let Some(reuse) = &self.reuse
            && (reuse.scope.is_empty()
                || reuse.scope.len() > 128
                || reuse.input_revision.is_empty()
                || reuse.input_revision.len() > 256
                || reuse.ttl_ms > MAX_TIMEOUT_MS)
        {
            return Err(invalid("invalid cache scope, revision or TTL"));
        }
        Ok(())
    }

    fn size(&self) -> usize {
        self.script
            .len()
            .saturating_add(self.args.iter().map(|arg| arg.len() + 1).sum::<usize>())
            .saturating_add(self.cwd.as_ref().map_or(0, |p| p.as_os_str().len()))
            .saturating_add(
                self.reuse
                    .as_ref()
                    .map_or(0, |reuse| reuse.scope.len() + reuse.input_revision.len()),
            )
    }
}

fn default_timeout() -> u64 {
    DEFAULT_TIMEOUT_MS
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct ResultRecord {
    pub exit_code: i32,
    #[serde(with = "crate::bytes")]
    pub stdout: Vec<u8>,
    #[serde(with = "crate::bytes")]
    pub stderr: Vec<u8>,
    pub truncated: bool,
    pub error: Option<String>,
    #[serde(skip)]
    pub(crate) encoding: Encoding,
}

#[derive(Debug, Default)]
pub(crate) struct Encoding {
    prepared: Mutex<Weak<EncodedResult>>,
    size: OnceLock<EncodedSize>,
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct EncodedSize {
    json: usize,
    json_string: usize,
}

impl EncodedSize {
    pub(crate) fn total(self) -> usize {
        self.json + self.json_string
    }
}

impl io::Write for EncodedSize {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.json += bytes.len();
        // Compact JSON already escapes control characters. Quoting the whole
        // document adds one slash to each existing slash or quotation mark.
        self.json_string += bytes.len()
            + bytes
                .iter()
                .filter(|&&byte| matches!(byte, b'\\' | b'"'))
                .count();
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[derive(Debug)]
pub(crate) struct EncodedResult {
    json: Box<[u8]>,
    json_string: Box<[u8]>,
    reservation: Reservation,
}

impl EncodedResult {
    pub(crate) fn json(&self) -> &[u8] {
        &self.json
    }

    pub(crate) fn json_string_contents(&self) -> &[u8] {
        &self.json_string[1..self.json_string.len() - 1]
    }
}

impl ResultRecord {
    pub(crate) fn cacheable(&self) -> bool {
        self.exit_code == 0 && !self.truncated && self.error.is_none()
    }

    fn error(error: io::Error) -> Self {
        Self {
            exit_code: 125,
            stdout: Vec::new(),
            stderr: Vec::new(),
            truncated: false,
            error: Some(error.to_string()),
            encoding: Encoding::default(),
        }
    }

    pub(crate) fn capture_capacity(&self) -> usize {
        self.stdout.capacity() + self.stderr.capacity()
    }

    pub(crate) fn prepared_encoding(&self) -> Option<Arc<EncodedResult>> {
        self.encoding
            .prepared
            .lock()
            .expect("result encoding poisoned")
            .upgrade()
    }

    pub(crate) fn encoded_size(&self) -> serde_json::Result<EncodedSize> {
        if let Some(size) = self.encoding.size.get() {
            return Ok(*size);
        }
        let mut size = EncodedSize {
            json: 0,
            json_string: 2,
        };
        serde_json::to_writer(&mut size, self)?;
        let _ = self.encoding.size.set(size);
        Ok(size)
    }

    pub(crate) fn encode(
        &self,
        size: EncodedSize,
        reservation: Reservation,
    ) -> serde_json::Result<Arc<EncodedResult>> {
        let mut previous = self
            .encoding
            .prepared
            .lock()
            .expect("result encoding poisoned");
        if let Some(encoded) = previous.upgrade() {
            return Ok(encoded);
        }
        let mut json = Vec::with_capacity(size.json);
        serde_json::to_writer(&mut json, self)?;
        let mut json_string = Vec::with_capacity(size.json_string);
        let text = std::str::from_utf8(&json).expect("compact JSON is UTF-8");
        serde_json::to_writer(&mut json_string, text)?;
        if (json.len(), json_string.len()) != (size.json, size.json_string) {
            return Err(serde_json::Error::io(io::Error::other(
                "encoded result size changed",
            )));
        }
        let encoded = Arc::new(EncodedResult {
            json: json.into_boxed_slice(),
            json_string: json_string.into_boxed_slice(),
            reservation,
        });
        // Idle cached records retain only raw output. Concurrent sends share
        // the encoded bytes while any of them still needs the representation.
        *previous = Arc::downgrade(&encoded);
        drop(previous);
        encoded.reservation.published();
        Ok(encoded)
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Disposition {
    Executed,
    Coalesced,
    Cached,
    Rejected,
}

#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct Delivery {
    pub disposition: Disposition,
    pub result: Arc<ResultRecord>,
}

impl Delivery {
    pub(crate) fn rejected(error: io::Error) -> Self {
        Self {
            disposition: Disposition::Rejected,
            result: Arc::new(ResultRecord::error(error)),
        }
    }
}

pub(crate) enum Ticket {
    Cached(Option<Delivery>),
    Pending(Receiver<Delivery>),
}

impl Future for Ticket {
    type Output = Result<Delivery, sync::RecvError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        match self.get_mut() {
            Self::Cached(delivery) => {
                Poll::Ready(Ok(delivery.take().expect("ticket already polled")))
            }
            Self::Pending(receiver) => Pin::new(receiver).poll(cx),
        }
    }
}

#[derive(Debug, Eq, Hash, PartialEq)]
struct Key {
    script: Arc<str>,
    args: Arc<Vec<String>>,
    cwd: PathBuf,
    timeout_ms: u64,
    reuse: Reuse,
}

struct Entry {
    result: Arc<ResultRecord>,
    expires: Instant,
    size: usize,
}

#[derive(Default)]
struct Cache {
    entries: HashMap<Arc<Key>, Entry>,
    order: VecDeque<Arc<Key>>,
    bytes: usize,
}

impl Cache {
    fn expire(&mut self, now: Instant) {
        self.entries.retain(|_, entry| {
            if entry.expires <= now {
                self.bytes -= entry.size;
                false
            } else {
                true
            }
        });
        self.order.retain(|key| self.entries.contains_key(key));
    }

    fn get(&self, key: &Key) -> Option<Arc<ResultRecord>> {
        let entry = self.entries.get(key)?;
        (entry.expires > Instant::now()).then(|| entry.result.clone())
    }

    fn insert(
        &mut self,
        key: Arc<Key>,
        result: Arc<ResultRecord>,
        command_bytes: usize,
        expires: Instant,
    ) {
        if key.reuse.ttl_ms == 0 || !result.cacheable() || expires <= Instant::now() {
            return;
        }
        // Account allocated buffer capacity and bound metadata independently by entry count.
        let size = command_bytes + result.capture_capacity();
        if size > MAX_CACHE_BYTES {
            return;
        }
        if let Some(old) = self.entries.remove(&key) {
            self.bytes -= old.size;
            self.order.retain(|entry| **entry != *key);
        }
        while self.entries.len() == MAX_CACHE_ENTRIES || self.bytes + size > MAX_CACHE_BYTES {
            let oldest = self
                .order
                .pop_front()
                .expect("nonempty cache has an eviction key");
            let entry = self
                .entries
                .remove(&oldest)
                .expect("the eviction key is present");
            self.bytes -= entry.size;
        }
        self.bytes += size;
        self.order.push_back(key.clone());
        self.entries.insert(
            key,
            Entry {
                result,
                expires,
                size,
            },
        );
    }
}

struct Subscriber {
    sender: Sender<Delivery>,
    disposition: Disposition,
}

enum Completion {
    Single(Subscriber),
    Shared(Arc<Key>),
}

struct Job {
    request: Request,
    size: usize,
    completion: Completion,
}

struct State {
    counters: crate::stats::Counters,
    active: usize,
    queue: VecDeque<Job>,
    sleeping: Vec<Option<Waker>>,
    in_flight: HashMap<Arc<Key>, Vec<Subscriber>>,
    cache: Cache,
    pending_bytes: usize,
    waiters: usize,
}

struct Shared {
    state: Mutex<State>,
    gate: Mutex<Gate>,
    plugin: Option<Plugin>,
    valkey: Option<crate::valkey::Valkey>,
    shell: PathBuf,
    native_shell: bool,
    stats_source: StatsSource,
    directory: PathBuf,
    output_budget: Arc<Budget>,
    raw_output_budget: Arc<Budget>,
    io: Handle,
    timer: Timer,
}

#[derive(Clone, Copy)]
pub(crate) enum StatsSource {
    Local,
    Mcp,
}

impl Shared {
    fn record_local(&self, counters: crate::stats::Counters) {
        if matches!(self.stats_source, StatsSource::Local) {
            crate::stats::add_local(counters);
        }
    }

    fn record_local_reuse(&self, before: crate::stats::Counters, after: crate::stats::Counters) {
        self.record_local(crate::stats::Counters {
            memory_hits: after.memory_hits - before.memory_hits,
            coalesced: after.coalesced - before.coalesced,
            ..Default::default()
        });
    }
}

pub(crate) struct Broker {
    shared: Arc<Shared>,
}

impl Broker {
    pub(crate) fn new(
        shell: PathBuf,
        io: &Handle,
        timer: Timer,
        spawner: &Spawner,
        stats_source: StatsSource,
    ) -> io::Result<Self> {
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                counters: Default::default(),
                active: 0,
                queue: VecDeque::new(),
                sleeping: vec![None; PARALLEL],
                in_flight: HashMap::new(),
                cache: Cache::default(),
                pending_bytes: 0,
                waiters: 0,
            }),
            gate: Mutex::new(Gate::from_env()?),
            plugin: Plugin::from_env()?,
            valkey: crate::valkey::Valkey::from_env(&shell)?,
            native_shell: crate::selects_self(&shell),
            shell,
            stats_source,
            directory: std::env::current_dir()?,
            output_budget: Budget::new(MAX_ENCODED_OUTPUT),
            raw_output_budget: Budget::new(MAX_RAW_OUTPUT),
            io: io.clone(),
            timer,
        });
        let maintenance = spawner
            .spawn(maintain_cache(shared.clone()))
            .map_err(io::Error::other)?;
        let workers = spawner.spawn_batch((0..PARALLEL).map(|slot| worker(shared.clone(), slot)));
        if let Some(error) = workers.iter().find_map(|worker| worker.as_ref().err()) {
            maintenance.abort();
            for worker in workers.iter().filter_map(|worker| worker.as_ref().ok()) {
                worker.abort();
            }
            return Err(io::Error::other(*error));
        }
        Ok(Self { shared })
    }

    pub(crate) fn publish_stats(&self) -> Option<crate::stats::Publisher> {
        let shared = self.shared.clone();
        crate::stats::Publisher::start(move || {
            let state = shared.state.lock().expect("broker state poisoned");
            crate::stats::Counters {
                queued: state.queue.len() as u64,
                active: state.active as u64,
                ..state.counters
            }
        })
        .ok()
    }

    pub(crate) fn output_budget(&self) -> &Arc<Budget> {
        &self.shared.output_budget
    }

    pub(crate) async fn reserve_capture(&self, commands: usize) -> Reservation {
        self.shared
            .raw_output_budget
            .reserve(commands * 2 * MAX_OUTPUT)
            .await
    }

    fn authorize(&self, mut request: Request) -> io::Result<Request> {
        request.validate()?;
        let cwd = resolve_directory(&self.shared.directory, request.cwd.as_deref())?;
        request.cwd = Some(cwd);
        self.shared
            .gate
            .lock()
            .expect("command policy poisoned")
            .authorize(&self.shared.shell, &request)?;
        Ok(request)
    }

    pub(crate) async fn submit(&self, request: Request) -> io::Result<Ticket> {
        let request = self.authorize(request)?;
        if let Some(plugin) = &self.shared.plugin {
            plugin.authorize(&self.shared.shell, &request).await?;
        }
        let submission = Submission::new(request);
        let mut state = self.shared.state.lock().expect("broker state poisoned");
        let previous = state.queue.len();
        let before = state.counters;
        let ticket = state.enqueue(submission);
        let after = state.counters;
        let idle = if state.queue.len() > previous {
            state.sleeping.iter_mut().find_map(Option::take)
        } else {
            None
        };
        drop(state);
        if let Some(waker) = idle {
            waker.wake();
        }
        self.shared.record_local_reuse(before, after);
        ticket
    }

    pub(crate) async fn submit_batch(&self, requests: Vec<Request>) -> Vec<io::Result<Ticket>> {
        let mut results = Vec::with_capacity(requests.len());
        if requests.len() == 1 || self.shared.plugin.is_some() {
            for request in requests {
                results.push(self.submit(request).await);
            }
            return results;
        }

        let mut requests = requests.into_iter();
        let mut prepared = Vec::with_capacity(ADMISSION_CHUNK);
        let mut idle = Vec::with_capacity(ADMISSION_CHUNK);
        loop {
            // Authorize each request before admission, outside the queue lock.
            // Limit the number of commands admitted in one critical section.
            prepared.extend(
                requests
                    .by_ref()
                    .take(ADMISSION_CHUNK)
                    .map(|request| self.authorize(request).map(Submission::new)),
            );
            if prepared.is_empty() {
                break;
            }
            let mut state = self.shared.state.lock().expect("broker state poisoned");
            let previous = state.queue.len();
            let before = state.counters;
            results.extend(
                prepared
                    .drain(..)
                    .map(|result| result.and_then(|submission| state.enqueue(submission))),
            );
            let added = state.queue.len() - previous;
            let after = state.counters;
            idle.extend(
                state
                    .sleeping
                    .iter_mut()
                    .filter_map(Option::take)
                    .take(added),
            );
            drop(state);
            for waker in idle.drain(..) {
                waker.wake();
            }
            self.shared.record_local_reuse(before, after);
        }
        results
    }
}

async fn maintain_cache(shared: Arc<Shared>) {
    loop {
        match shared.timer.sleep(CACHE_SWEEP_INTERVAL).await {
            Ok(()) => {}
            Err(TimerError::CapacityExceeded { .. }) => {
                // Other runtime tasks can release timer slots. Yield rather
                // than permanently losing maintenance after transient pressure.
                zrun::yield_now().await;
                continue;
            }
            Err(_) => return,
        }
        shared
            .state
            .lock()
            .expect("broker state poisoned")
            .cache
            .expire(Instant::now());
    }
}

struct Submission {
    request: Request,
    key: Option<Arc<Key>>,
}

impl Submission {
    fn new(request: Request) -> Self {
        let key = request.reuse.as_ref().map(|reuse| {
            Arc::new(Key {
                script: request.script.clone(),
                args: request.args.clone(),
                cwd: request
                    .cwd
                    .clone()
                    .expect("authorized request has a directory"),
                timeout_ms: request.timeout_ms,
                reuse: reuse.clone(),
            })
        });
        Self { request, key }
    }
}

impl State {
    fn enqueue(&mut self, Submission { request, key }: Submission) -> io::Result<Ticket> {
        if let Some(delivery) = key.as_ref().and_then(|key| self.cache.get(key)) {
            self.counters.memory_hits += 1;
            return Ok(Ticket::Cached(Some(Delivery {
                disposition: Disposition::Cached,
                result: delivery,
            })));
        }
        if self.waiters == MAX_WAITERS {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "command queue is full",
            ));
        }
        if let Some(key) = &key
            && let Some(subscribers) = self.in_flight.get_mut(key)
        {
            let (sender, receiver) = sync::channel();
            subscribers.push(Subscriber {
                sender,
                disposition: Disposition::Coalesced,
            });
            self.counters.coalesced += 1;
            self.waiters += 1;
            return Ok(Ticket::Pending(receiver));
        }
        let size = request.size();
        if size > MAX_PENDING_BYTES - self.pending_bytes {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "command queue byte limit reached",
            ));
        }
        let (sender, receiver) = sync::channel();
        let subscriber = Subscriber {
            sender,
            disposition: Disposition::Executed,
        };
        let completion = if let Some(key) = key {
            self.in_flight.insert(key.clone(), vec![subscriber]);
            Completion::Shared(key)
        } else {
            Completion::Single(subscriber)
        };
        self.waiters += 1;
        self.pending_bytes += size;
        self.queue.push_back(Job {
            request,
            completion,
            size,
        });
        Ok(Ticket::Pending(receiver))
    }
}

fn resolve_directory(base: &Path, cwd: Option<&Path>) -> io::Result<PathBuf> {
    match cwd {
        Some(cwd) => base.join(cwd).canonicalize(),
        None => Ok(base.to_path_buf()),
    }
}

async fn worker(shared: Arc<Shared>, slot: usize) {
    let mut valkey = crate::valkey::Connection::default();
    loop {
        let job = poll_fn(|cx| {
            let incoming = cx.waker().clone();
            let mut state = shared.state.lock().expect("broker state poisoned");
            let job = state.queue.pop_front();
            state.active += usize::from(job.is_some());
            let idle = if job.is_none() {
                state.sleeping[slot].replace(incoming)
            } else {
                state.sleeping[slot].take()
            };
            drop(state);
            drop(idle);
            job.map_or(Poll::Pending, Poll::Ready)
        })
        .await;
        let remote = shared.valkey.as_ref().and_then(|cache| {
            let key = cache.key(&job.request)?;
            let ttl = job.request.reuse.as_ref()?.ttl_ms;
            Some((cache, key, ttl))
        });
        let hit = match &remote {
            Some((cache, key, ttl)) => {
                cache
                    .get(&mut valkey, &shared.io, &shared.timer, key, *ttl)
                    .await
            }
            None => None,
        };
        let cached = hit.is_some();
        let (result, expires) = match hit {
            Some((result, expires)) => (result, Some(expires)),
            None => {
                let result = process::execute(
                    &shared.shell,
                    job.request,
                    &shared.io,
                    &shared.timer,
                    MAX_OUTPUT,
                    shared.native_shell,
                    || {
                        shared
                            .state
                            .lock()
                            .expect("broker state poisoned")
                            .counters
                            .started += 1;
                        shared.record_local(crate::stats::Counters {
                            started: 1,
                            ..Default::default()
                        });
                    },
                )
                .await
                .unwrap_or_else(ResultRecord::error);
                let expires = match &job.completion {
                    Completion::Shared(key) => {
                        Some(Instant::now() + Duration::from_millis(key.reuse.ttl_ms))
                    }
                    Completion::Single(_) => None,
                };
                if let Some((cache, key, ttl)) = remote
                    && result.cacheable()
                {
                    cache
                        .set(&mut valkey, &shared.io, &shared.timer, &key, ttl, &result)
                        .await;
                }
                (result, expires)
            }
        };
        let result = Arc::new(result);
        let subscribers = {
            let mut state = shared.state.lock().expect("broker state poisoned");
            let subscribers = match job.completion {
                Completion::Single(subscriber) => vec![subscriber],
                Completion::Shared(key) => {
                    let subscribers = state
                        .in_flight
                        .remove(&key)
                        .expect("shared job has subscribers");
                    if let Some(expires) = expires {
                        state.cache.insert(key, result.clone(), job.size, expires);
                    }
                    subscribers
                }
            };
            state.active -= 1;
            state.counters.valkey_hits += u64::from(cached);
            state.pending_bytes -= job.size;
            state.waiters -= subscribers.len();
            subscribers
        };
        if cached {
            shared.record_local(crate::stats::Counters {
                valkey_hits: 1,
                ..Default::default()
            });
        }
        for Subscriber {
            sender,
            disposition,
        } in subscribers
        {
            let disposition = if cached && matches!(disposition, Disposition::Executed) {
                Disposition::Cached
            } else {
                disposition
            };
            let _ = sender.send(Delivery {
                disposition,
                result: result.clone(),
            });
        }
        zrun::yield_now().await;
    }
}

pub(crate) struct Batch {
    runtime: Executor,
    broker: Broker,
}

impl Batch {
    pub(crate) const MAX_INPUT: usize = 2 * 1024 * 1024;

    pub(crate) fn new(shell: PathBuf) -> io::Result<Self> {
        let runtime = Executor::configured()?;
        let broker = Broker::new(
            shell,
            runtime.io(),
            runtime.timer(),
            &runtime.spawner(),
            StatsSource::Local,
        )?;
        Ok(Self { runtime, broker })
    }

    pub(crate) fn drive<T>(
        mut self,
        program: impl AsyncFnOnce(&Broker) -> io::Result<T>,
    ) -> io::Result<T> {
        self.runtime.block_on(program(&self.broker))?
    }

    pub(crate) fn execute(
        mut self,
        requests: Vec<Request>,
        mut record: impl FnMut(usize, Delivery) -> io::Result<()>,
    ) -> io::Result<()> {
        if requests.len() > MAX_COMMANDS {
            return Err(invalid("batch exceeds the command count limit"));
        }
        for request in &requests {
            request.validate()?;
        }
        let mut requests = requests.into_iter().enumerate();
        self.runtime.block_on(async {
            let mut running = Vec::with_capacity(BATCH_WINDOW);
            loop {
                while running.len() < BATCH_WINDOW {
                    let Some((index, request)) = requests.next() else {
                        break;
                    };
                    match self.broker.submit(request).await {
                        Ok(ticket) => running.push((index, ticket)),
                        Err(error) => record(index, Delivery::rejected(error))?,
                    }
                }
                if running.is_empty() {
                    return Ok(());
                }
                let (slot, delivery) = poll_fn(|cx| {
                    for (slot, (_, ticket)) in running.iter_mut().enumerate() {
                        if let Poll::Ready(delivery) = Pin::new(ticket).poll(cx) {
                            return Poll::Ready((slot, delivery));
                        }
                    }
                    Poll::Pending
                })
                .await;
                let (index, _) = running.swap_remove(slot);
                record(index, delivery.map_err(io::Error::other)?)?;
            }
        })?
    }
}

#[cfg(test)]
mod cache_tests {
    use super::*;

    fn insert(cache: &mut Cache, name: &str, expires: Instant) -> (Weak<Key>, Weak<ResultRecord>) {
        let key = Arc::new(Key {
            script: name.into(),
            args: Arc::default(),
            cwd: PathBuf::from("/"),
            timeout_ms: 1000,
            reuse: Reuse {
                scope: "fixture".into(),
                input_revision: name.into(),
                ttl_ms: 10_000,
            },
        });
        let result = Arc::new(ResultRecord {
            exit_code: 0,
            stdout: vec![b'x'; MAX_OUTPUT],
            stderr: vec![b'y'; MAX_OUTPUT],
            truncated: false,
            error: None,
            encoding: Encoding::default(),
        });
        let weak = (Arc::downgrade(&key), Arc::downgrade(&result));
        cache.insert(key, result, name.len(), expires);
        weak
    }

    #[test]
    fn expiry_releases_output_and_keys_without_evicting_live_results() {
        let mut cache = Cache::default();
        let now = Instant::now();
        let live = insert(&mut cache, "live", now + Duration::from_secs(10));
        let expired = insert(&mut cache, "expired", now + Duration::from_secs(1));
        cache.expire(now + Duration::from_secs(1));
        assert!(expired.0.upgrade().is_none() && expired.1.upgrade().is_none());
        assert!(live.0.upgrade().is_some() && live.1.upgrade().is_some());
        assert_eq!(cache.entries.len(), 1);
        assert_eq!(cache.order.len(), 1);
        assert_eq!(cache.bytes, 4 + 2 * MAX_OUTPUT);
        cache.expire(now + Duration::from_secs(10));
        assert!(live.0.upgrade().is_none() && live.1.upgrade().is_none());
        assert_eq!(cache.bytes, 0);
        assert!(cache.order.is_empty());
        // Reinsertion after sweeping must preserve eviction/accounting invariants.
        let next = insert(&mut cache, "next", now + Duration::from_secs(20));
        assert!(next.0.upgrade().is_some() && next.1.upgrade().is_some());
        assert_eq!(cache.bytes, 4 + 2 * MAX_OUTPUT);
    }

    #[test]
    fn idle_broker_reclaims_expired_output_without_another_submission() {
        let mut runtime = Executor::current().unwrap();
        let broker = Broker::new(
            PathBuf::from("/bin/sh"),
            runtime.io(),
            runtime.timer(),
            &runtime.spawner(),
            StatsSource::Mcp,
        )
        .unwrap();
        let weak = insert(
            &mut broker.shared.state.lock().unwrap().cache,
            "idle",
            Instant::now() + Duration::from_millis(20),
        );
        runtime
            .block_on(async {
                runtime_timer_sleep(&broker).await;
            })
            .unwrap();
        assert!(weak.0.upgrade().is_none() && weak.1.upgrade().is_none());
        assert_eq!(broker.shared.state.lock().unwrap().cache.bytes, 0);
        runtime.shutdown();
    }

    #[test]
    fn idle_maintenance_recovers_after_timer_capacity_returns() {
        let mut runtime = Executor::Current(
            zrun::Runtime::with_max_tasks(64).unwrap(),
            zrun::io::Poller::new().unwrap(),
        );
        let timer = runtime.timer();
        let reservations: Vec<_> = (0..64)
            .map(|_| timer.sleep(Duration::from_secs(60)))
            .collect();
        let broker = Broker::new(
            PathBuf::from("/bin/sh"),
            runtime.io(),
            timer,
            &runtime.spawner(),
            StatsSource::Mcp,
        )
        .unwrap();
        let weak = insert(
            &mut broker.shared.state.lock().unwrap().cache,
            "capacity",
            Instant::now() + Duration::from_millis(20),
        );
        runtime
            .block_on(async {
                // Let maintenance observe a full driver before freeing its slots.
                zrun::yield_now().await;
                zrun::yield_now().await;
                assert!(weak.0.upgrade().is_some() && weak.1.upgrade().is_some());
                drop(reservations);
                runtime_timer_sleep(&broker).await;
            })
            .unwrap();
        assert!(weak.0.upgrade().is_none() && weak.1.upgrade().is_none());
        assert_eq!(broker.shared.state.lock().unwrap().cache.bytes, 0);
        runtime.shutdown();
    }

    async fn runtime_timer_sleep(broker: &Broker) {
        broker
            .shared
            .timer
            .sleep(CACHE_SWEEP_INTERVAL + Duration::from_millis(100))
            .await
            .unwrap();
    }
}
