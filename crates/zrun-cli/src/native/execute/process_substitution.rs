use super::{Control, Program, State, Streams, error, execute};
use brush_parser::ast::ProcessSubstitutionKind as Direction;
use std::{
    fs::File,
    io,
    os::fd::{AsRawFd, OwnedFd, RawFd},
    sync::Arc,
    thread,
};

struct Substitution {
    direction: Direction,
    endpoint: File,
    control: Arc<Control>,
    worker: thread::JoinHandle<u8>,
}

#[derive(Default)]
pub(super) struct Substitutions(Vec<Substitution>);

impl Substitutions {
    pub(super) fn len(&self) -> usize {
        self.0.len()
    }

    pub(super) fn open(
        &mut self,
        direction: &Direction,
        mut state: State,
        program: Program,
        base: &Streams,
    ) -> io::Result<&File> {
        if self.0.len() == 32 {
            return Err(error("too many process substitutions in a pipeline"));
        }
        let (reader, writer) = io::pipe()?;
        let reader = File::from(OwnedFd::from(reader));
        let writer = File::from(OwnedFd::from(writer));
        let (endpoint, streams) = match direction {
            Direction::Read => (
                reader,
                Streams {
                    input: base.input.try_clone()?,
                    out: writer,
                    err: base.err.try_clone()?,
                },
            ),
            Direction::Write => (
                writer,
                Streams {
                    input: reader,
                    out: base.out.try_clone()?,
                    err: base.err.try_clone()?,
                },
            ),
        };
        let control = Arc::new(Control::background());
        let worker_control = Arc::clone(&control);
        state.jobs = Default::default();
        state.terminal_handoff = None;
        let worker = thread::Builder::new()
            .name("zrun-process-substitution".into())
            .spawn(move || execute(&mut state, &program, &streams, &worker_control, false, None))?;
        self.0.push(Substitution {
            direction: direction.clone(),
            endpoint,
            control,
            worker,
        });
        Ok(&self
            .0
            .last()
            .expect("process substitution was just inserted")
            .endpoint)
    }

    pub(super) fn descriptors_since(&self, start: usize) -> Vec<RawFd> {
        self.0[start..]
            .iter()
            .map(|sub| sub.endpoint.as_raw_fd())
            .collect()
    }

    pub(super) fn finish(&mut self) -> io::Result<()> {
        let (jobs, endpoints) = std::mem::take(&mut self.0)
            .into_iter()
            .map(|sub| ((sub.direction, sub.control, sub.worker), sub.endpoint))
            .unzip::<_, _, Vec<_>, Vec<_>>();
        drop(endpoints);
        for (direction, control, worker) in jobs {
            if matches!(direction, Direction::Read) {
                control.cancel();
            }
            worker
                .join()
                .map_err(|_| error("process substitution worker failed"))?;
        }
        Ok(())
    }
}

impl Drop for Substitutions {
    fn drop(&mut self) {
        let jobs = std::mem::take(&mut self.0);
        for job in &jobs {
            job.control.cancel();
        }
        for job in jobs {
            drop(job.endpoint);
            let _ = job.worker.join();
        }
    }
}
