use super::{Control, Interrupt, Program, State, Streams, error, execute};
use std::{io, os::fd::OwnedFd, sync::Arc, thread};

pub(super) fn run(
    state: &State,
    program: &Program,
    previous_status: u8,
    base: &Streams,
    control: &Arc<Control>,
    tty: bool,
    signal: Option<&Interrupt>,
) -> io::Result<(String, u8)> {
    if program.is_empty() {
        return Ok((String::new(), 0));
    }
    let (reader, writer) = io::pipe()?;
    let streams = Streams {
        input: base.input.try_clone()?,
        out: OwnedFd::from(writer).into(),
        err: base.err.try_clone()?,
    };
    let mut session = state.clone();
    session.status = previous_status;
    session.exit = None;
    session.returning = None;
    session.terminal_handoff = None;
    // Bash clears errexit in a command substitution by default.
    session.errexit = false;
    thread::scope(|scope| {
        let capture =
            thread::Builder::new().spawn_scoped(scope, || super::super::tasks::capture(reader))?;
        let status = execute(&mut session, program, &streams, control, tty, signal);
        drop(streams);
        let (mut bytes, truncated) = capture
            .join()
            .map_err(|_| error("stdout collector failed"))??;
        if session.interrupted {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "command substitution interrupted",
            ));
        }
        if truncated {
            return Err(error("command substitution exceeded the output limit"));
        }
        bytes.retain(|&byte| byte != 0);
        let text = String::from_utf8_lossy(&bytes);
        Ok((text.trim_end_matches('\n').to_owned(), status))
    })
}

#[derive(Default)]
pub(super) struct Fields {
    finished: Vec<String>,
    current: Option<String>,
}

impl Fields {
    pub(super) fn literal(&mut self, text: &str) {
        self.current.get_or_insert_with(String::new).push_str(text);
    }

    pub(super) fn split(&mut self, text: &str, ifs: &str, pathname: bool) {
        let is_space = |c| matches!(c, ' ' | '\t' | '\n') && ifs.contains(c);
        let mut chars = text.chars().peekable();
        while let Some(c) = chars.next() {
            if !ifs.contains(c) {
                let field = self.current.get_or_insert_with(String::new);
                if pathname && c == '\\' {
                    field.push(c);
                }
                field.push(c);
                continue;
            }
            let mut non_space_separator = !is_space(c);
            while chars.peek().is_some_and(|&next| is_space(next)) {
                chars.next();
            }
            if !non_space_separator && chars.peek().is_some_and(|&next| ifs.contains(next)) {
                chars.next();
                non_space_separator = true;
                while chars.peek().is_some_and(|&next| is_space(next)) {
                    chars.next();
                }
            }
            if let Some(field) = self.current.take() {
                self.finished.push(field);
            } else if non_space_separator {
                self.finished.push(String::new());
            }
        }
    }

    pub(super) fn finish(mut self, empty_word: bool) -> Vec<String> {
        self.finished.extend(self.current);
        if empty_word {
            self.finished.push(String::new());
        }
        self.finished
    }
}
