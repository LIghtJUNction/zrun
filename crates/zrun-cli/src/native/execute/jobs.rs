use super::{Control, Interrupt, Program, State, Streams, error, execute};
use std::{
    collections::BTreeMap,
    fs::File,
    io::{self, Write},
    sync::{Arc, Mutex, mpsc},
    thread,
    time::Duration,
};

struct Job {
    control: Arc<Control>,
    worker: thread::JoinHandle<u8>,
}

#[derive(Default)]
pub(super) struct Jobs(Mutex<BTreeMap<u32, Job>>);

impl Jobs {
    pub(super) fn start(
        &self,
        mut state: State,
        program: Program,
        streams: &Streams,
    ) -> io::Result<u32> {
        let mut jobs = self.0.lock().unwrap();
        if jobs.len() >= 128 {
            return Err(error("128 pending background jobs"));
        }
        let streams = Streams {
            input: File::open("/dev/null")?,
            out: streams.out.try_clone()?,
            err: streams.err.try_clone()?,
        };
        let control = Arc::new(Control::background());
        let worker_control = Arc::clone(&control);
        state.jobs = Default::default();
        state.terminal_handoff = None;
        let (sender, receiver) = mpsc::sync_channel(1);
        let worker = thread::Builder::new()
            .name("zrun-job".to_owned())
            .spawn(move || {
                // SAFETY: gettid takes no arguments and returns the kernel identity of this thread.
                let id = unsafe { libc::gettid() } as u32;
                if sender.send(id).is_err() {
                    return 1;
                }
                execute(&mut state, &program, &streams, &worker_control, false, None)
            })?;
        let id = receiver
            .recv()
            .map_err(|_| error("background worker failed to start"))?;
        if let Some(previous) = jobs.insert(id, Job { control, worker }) {
            let _ = previous.worker.join();
        }
        Ok(id)
    }

    pub(super) fn list(&self, out: &mut File) -> io::Result<()> {
        let jobs = self.0.lock().unwrap();
        for (index, job) in jobs.values().enumerate() {
            let status = if job.worker.is_finished() {
                "Done"
            } else {
                "Running"
            };
            writeln!(out, "[{}]  {status}", index + 1)?;
        }
        Ok(())
    }

    pub(super) fn wait_next(&self, signal: Option<&Interrupt>) -> io::Result<u8> {
        loop {
            let done = {
                let mut jobs = self.0.lock().unwrap();
                if jobs.is_empty() {
                    return Ok(127);
                }
                let id = jobs
                    .iter()
                    .find_map(|(&id, job)| job.worker.is_finished().then_some(id));
                id.and_then(|id| jobs.remove(&id))
            };
            if let Some(job) = done {
                return job
                    .worker
                    .join()
                    .map_err(|_| error("background worker failed"));
            }
            if let Some(signal) = signal
                && signal.take()?
            {
                return Ok(130);
            }
            thread::sleep(Duration::from_millis(5));
        }
    }

    pub(super) fn wait(&self, args: &[String]) -> io::Result<u8> {
        let pending = if args.is_empty() {
            self.0.lock().unwrap().keys().copied().collect()
        } else {
            args.iter()
                .map(|id| {
                    id.parse::<u32>()
                        .map_err(|_| error("wait: expected a job ID"))
                })
                .collect::<io::Result<Vec<_>>>()?
        };
        let mut status = 0;
        for id in pending {
            let job = self.0.lock().unwrap().remove(&id);
            if let Some(job) = job {
                status = job
                    .worker
                    .join()
                    .map_err(|_| error("background worker failed"))?;
            } else {
                status = 127;
            }
        }
        if args.is_empty() { Ok(0) } else { Ok(status) }
    }
}

impl Drop for Jobs {
    fn drop(&mut self) {
        let jobs = std::mem::take(self.0.get_mut().unwrap());
        for job in jobs.values() {
            job.control.cancel();
        }
        for (_, job) in jobs {
            let _ = job.worker.join();
        }
    }
}
