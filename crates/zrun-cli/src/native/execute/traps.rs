use super::{
    Arc, Control, File, Interrupt, Program, State, Streams, Write, error, execute, syntax,
};
use std::{
    io,
    sync::atomic::{AtomicBool, Ordering},
};

pub(super) struct Trap {
    id: signal_hook::SigId,
    pending: Arc<AtomicBool>,
    enabled: Arc<AtomicBool>,
    program: Program,
    source: String,
}

impl Drop for Trap {
    fn drop(&mut self) {
        signal_hook::low_level::unregister(self.id);
    }
}

fn signal(specification: &str) -> Option<i32> {
    let name = specification.trim_start_matches("SIG");
    let code = match name {
        "EXIT" => 0,
        "HUP" => libc::SIGHUP,
        "INT" => libc::SIGINT,
        "QUIT" => libc::SIGQUIT,
        "TERM" => libc::SIGTERM,
        "USR1" => libc::SIGUSR1,
        "USR2" => libc::SIGUSR2,
        "ALRM" => libc::SIGALRM,
        "PIPE" => libc::SIGPIPE,
        "WINCH" => libc::SIGWINCH,
        _ => name.parse().ok()?,
    };
    (0..=libc::SIGRTMAX()).contains(&code).then_some(code)
}

impl State {
    pub(super) fn trap(&mut self, args: &[String], out: &mut File) -> io::Result<u8> {
        if args.is_empty() || args == ["-p"] {
            if let Some(handler) = &self.exit_trap {
                writeln!(out, "trap -- '{}' EXIT", handler.replace('\'', "'\\''"))?;
            }
            for (&number, trap) in &self.signal_traps {
                if !trap.enabled.load(Ordering::Acquire) {
                    continue;
                }
                writeln!(
                    out,
                    "trap -- '{}' {number}",
                    trap.source.replace('\'', "'\\''")
                )?;
            }
            return Ok(0);
        }
        let [handler, events @ ..] = args else {
            return Ok(0);
        };
        if events.is_empty() {
            return Err(error("trap: expected at least one signal"));
        }
        let registered = events
            .iter()
            .map(|event| {
                signal(&event.to_ascii_uppercase())
                    .ok_or_else(|| error(format!("trap: {event}: invalid signal")))
            })
            .collect::<io::Result<Vec<_>>>()?;
        let program = if handler == "-" {
            None
        } else {
            Some(syntax::program(handler)?)
        };
        for number in registered {
            if number == 0 {
                self.exit_trap = program.as_ref().map(|_| handler.clone());
            } else if let Some(program) = &program {
                if signal_hook::consts::FORBIDDEN.contains(&number) {
                    return Err(error("trap: this signal cannot be caught"));
                }
                let pending = Arc::new(AtomicBool::new(false));
                let enabled = Arc::new(AtomicBool::new(true));
                let pending_flag = Arc::clone(&pending);
                let enabled_flag = Arc::clone(&enabled);
                let interactive_interrupt = number == libc::SIGINT && self.expansion_exit.is_none();
                // SAFETY: the handler owns its Arc flags and only performs lock-free
                // atomic operations or signal-hook's default signal emulation.
                let id = unsafe {
                    signal_hook::low_level::register(number, move || {
                        if enabled_flag.load(Ordering::Acquire) {
                            pending_flag.store(true, Ordering::Release);
                        } else if !interactive_interrupt {
                            let _ = signal_hook::low_level::emulate_default_handler(number);
                        }
                    })?
                };
                self.signal_traps.insert(
                    number,
                    Arc::new(Trap {
                        id,
                        pending,
                        enabled,
                        program: program.clone(),
                        source: handler.clone(),
                    }),
                );
            } else if let Some(trap) = self.signal_traps.get(&number) {
                trap.enabled.store(false, Ordering::Release);
                trap.pending.store(false, Ordering::Release);
            }
        }
        Ok(0)
    }

    pub(super) fn handle_signals(
        &mut self,
        streams: &Streams,
        control: &Arc<Control>,
        tty: bool,
        signal: Option<&Interrupt>,
    ) {
        let pending: Vec<_> = self
            .signal_traps
            .values()
            .filter(|trap| {
                trap.enabled.load(Ordering::Acquire) && trap.pending.swap(false, Ordering::AcqRel)
            })
            .cloned()
            .collect();
        for trap in pending {
            let status = self.status;
            let interrupted = self.interrupted;
            self.interrupted = false;
            execute(self, &trap.program, streams, control, tty, signal);
            self.interrupted |= interrupted;
            self.status = status;
        }
    }
}
