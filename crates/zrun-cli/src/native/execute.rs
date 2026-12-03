mod arithmetic;
mod compound;
mod directories;
mod expansion;
mod jobs;
mod parameters;
mod patterns;
mod process_substitution;
mod script;
mod substitution;
mod traps;
use super::{
    Interrupt, error, read,
    syntax::{self, Link, Part, Program, Redirect, Word},
};
use std::{
    cell::Cell,
    collections::BTreeMap,
    ffi::{OsStr, OsString},
    fs::{File, OpenOptions},
    io::{self, Read, Seek, Write},
    os::{
        fd::{AsFd, AsRawFd, FromRawFd, OwnedFd},
        unix::process::{CommandExt, ExitStatusExt},
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex},
};

type SubstitutionRunner<'a> = dyn FnMut(&State, &Program) -> io::Result<String> + 'a;

#[derive(Clone)]
struct LocalValue {
    local: Option<String>,
    exported: Option<OsString>,
    array: Option<Vec<String>>,
    readonly: bool,
}

#[derive(Clone)]
pub(super) struct State {
    pub cwd: PathBuf,
    dirs: Vec<PathBuf>,
    pub env: BTreeMap<OsString, OsString>,
    locals: BTreeMap<String, String>,
    arrays: BTreeMap<String, Vec<String>>,
    pub(super) functions: BTreeMap<String, Arc<syntax::Command>>,
    function_locals: Vec<BTreeMap<String, LocalValue>>,
    loop_depth: usize,
    loop_control: Option<(bool, usize)>,
    jobs: Arc<jobs::Jobs>,
    last_background: Option<u32>,
    exit_trap: Option<String>,
    signal_traps: BTreeMap<i32, Arc<traps::Trap>>,
    extended_glob: bool,
    nullglob: bool,
    nomatch: bool,
    zsh_dialect: bool,
    readonly: std::collections::BTreeSet<String>,
    all_export: bool,
    errexit: bool,
    ignore_errexit: bool,
    pipefail: bool,
    nounset: bool,
    pub(super) expansion_exit: Option<u8>,
    pub(super) line_number: usize,
    pub(super) aliases: BTreeMap<String, (String, Vec<Word>)>,
    pub status: u8,
    pub(super) interrupted: bool,
    pub exit: Option<u8>,
    returning: Option<u8>,
    source_depth: usize,
    eval_depth: usize,
    pub positional: Vec<OsString>,
    pub terminal_handoff: Option<super::terminal_resume::Handoff>,
}
#[derive(Debug)]
struct UnboundVariable(String);

impl std::fmt::Display for UnboundVariable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: unbound variable", self.0)
    }
}
impl std::error::Error for UnboundVariable {}

impl State {
    pub fn new() -> io::Result<Self> {
        let cwd = std::env::current_dir()?;
        let mut env: BTreeMap<_, _> = std::env::vars_os().collect();
        env.remove(OsStr::new(crate::stats::MANAGED_PARENT));
        env.insert("SHELL".into(), std::env::current_exe()?.into_os_string());
        env.insert("PWD".into(), cwd.as_os_str().into());
        let zsh_dialect = env
            .get(OsStr::new("ZRUN_DIALECT"))
            .is_some_and(|mode| mode == "zsh");
        Ok(Self {
            cwd,
            dirs: Vec::new(),
            env,
            locals: BTreeMap::new(),
            arrays: BTreeMap::new(),
            functions: BTreeMap::new(),
            function_locals: Vec::new(),
            loop_depth: 0,
            loop_control: None,
            jobs: Default::default(),
            last_background: None,
            exit_trap: None,
            signal_traps: BTreeMap::new(),
            extended_glob: false,
            nullglob: false,
            nomatch: zsh_dialect,
            zsh_dialect,
            aliases: BTreeMap::new(),
            readonly: Default::default(),
            all_export: false,
            errexit: false,
            ignore_errexit: false,
            pipefail: false,
            nounset: false,
            expansion_exit: Some(1),
            line_number: 1,
            status: 0,
            interrupted: false,
            exit: None,
            returning: None,
            source_depth: 0,
            eval_depth: 0,
            positional: vec!["zrun".into()],
            terminal_handoff: None,
        })
    }
    fn lookup(&self, k: &str) -> String {
        self.value(k).unwrap_or_default()
    }
    fn value(&self, k: &str) -> Option<String> {
        match k {
            "?" => Some(self.status.to_string()),
            "!" => self.last_background.map(|id| id.to_string()),
            "*" => {
                let ifs = self.value("IFS").unwrap_or_else(|| " ".to_owned());
                let separator = ifs
                    .chars()
                    .next()
                    .map_or_else(String::new, |ch| ch.to_string());
                Some(
                    self.positional
                        .iter()
                        .skip(1)
                        .map(|item| item.to_string_lossy())
                        .collect::<Vec<_>>()
                        .join(&separator),
                )
            }
            "#" => Some(self.positional.len().saturating_sub(1).to_string()),
            "$" => Some(std::process::id().to_string()),
            "@" => Some(
                self.positional
                    .iter()
                    .skip(1)
                    .map(|v| v.to_string_lossy())
                    .collect::<Vec<_>>()
                    .join(" "),
            ),
            k if k.bytes().all(|b| b.is_ascii_digit()) => k
                .parse::<usize>()
                .ok()
                .and_then(|index| self.positional.get(index))
                .map(|s| s.to_string_lossy().into_owned()),
            _ => self
                .locals
                .get(k)
                .cloned()
                .or_else(|| self.arrays.get(k).and_then(|v| v.first().cloned()))
                .or_else(|| {
                    self.env
                        .get(OsStr::new(k))
                        .map(|v| v.to_string_lossy().into_owned())
                }),
        }
    }
    fn array_element(&self, name: &str, index: &str) -> Option<String> {
        let array = self.arrays.get(name)?;
        let raw = index.parse::<i64>().ok()?;
        let index = if raw < 0 {
            array.len() as i64 + raw
        } else if self.zsh_dialect && raw > 0 {
            raw - 1
        } else {
            raw
        };
        array.get(usize::try_from(index).ok()?).cloned()
    }

    fn stopped(&self) -> bool {
        self.interrupted
            || self.exit.is_some()
            || self.returning.is_some()
            || self.loop_control.is_some()
    }

    fn loop_stops(&mut self) -> bool {
        if let Some((break_loop, depth)) = self.loop_control {
            self.loop_control = (depth > 1).then(|| (break_loop, depth - 1));
            return break_loop || depth > 1;
        }
        self.stopped()
    }

    fn restore_function_locals(&mut self) {
        let Some(scope) = self.function_locals.pop() else {
            return;
        };
        for (key, state) in scope {
            self.locals.remove(&key);
            self.env.remove(OsStr::new(&key));
            self.arrays.remove(&key);
            self.readonly.remove(&key);
            if let Some(value) = state.local {
                self.locals.insert(key.clone(), value);
            }
            if let Some(value) = state.exported {
                self.env.insert(key.clone().into(), value);
            }
            if let Some(value) = state.array {
                self.arrays.insert(key.clone(), value);
            }
            if state.readonly {
                self.readonly.insert(key);
            }
        }
    }

    pub(super) fn finish(&mut self, streams: &Streams, control: &Arc<Control>) -> u8 {
        let code = self.exit.unwrap_or(self.status);
        self.run_exit_trap(streams, control, code)
    }

    fn run_exit_trap(&mut self, streams: &Streams, control: &Arc<Control>, code: u8) -> u8 {
        if let Some(trap) = self.exit_trap.take() {
            self.exit = None;
            self.status = code;
            self.interrupted = false;
            if let Ok(program) = syntax::program(&trap) {
                execute(self, &program, streams, control, false, None);
            }
        }
        self.exit.unwrap_or(code)
    }

    fn expand(&self, name: &str) -> io::Result<String> {
        match self.value(name) {
            Some(value) => Ok(value),
            None if self.nounset => Err(io::Error::other(UnboundVariable(name.to_owned()))),
            None => Ok(String::new()),
        }
    }
    fn expanded_var(&self, name: &str, status: &Cell<Option<u8>>) -> io::Result<String> {
        if name == "?"
            && let Some(status) = status.get()
        {
            return Ok(status.to_string());
        }
        self.expand(name)
    }

    fn assign_array_element(&mut self, name: &str, raw: i64, value: String) -> io::Result<()> {
        if self.readonly.contains(name) {
            return Err(error(format!("{name}: readonly variable")));
        }
        let array = self.arrays.entry(name.to_owned()).or_default();
        let index = if raw < 0 {
            array.len() as i64 + raw
        } else if self.zsh_dialect && raw > 0 {
            raw - 1
        } else {
            raw
        };
        let index = usize::try_from(index)
            .ok()
            .filter(|&index| index < 65_536)
            .ok_or_else(|| error("array index out of range"))?;
        if array.len() <= index {
            array.resize_with(index + 1, String::new);
        }
        array[index] = value;
        Ok(())
    }

    fn word(
        &mut self,
        word: &Word,
        split_substitutions: bool,
        substitution_status: &Cell<Option<u8>>,
        substitute: &mut SubstitutionRunner<'_>,
    ) -> io::Result<Vec<String>> {
        if let [Part::Brace(words)] = word.as_slice() {
            let mut expanded = Vec::new();
            for option in words {
                expanded.extend(self.word(
                    option,
                    split_substitutions,
                    substitution_status,
                    substitute,
                )?);
            }
            return Ok(expanded);
        }
        if let [Part::Array(name, index)] = word.as_slice()
            && index == "@"
        {
            return Ok(self.arrays.get(name).cloned().unwrap_or_default());
        }
        let mut fields = substitution::Fields::default();
        let do_glob = split_substitutions;
        for part in word {
            match part {
                Part::Text(text) if do_glob => fields.literal(&patterns::escape(text)),
                Part::Text(text) => fields.literal(text),
                Part::Glob(c) => fields.literal(c.encode_utf8(&mut [0; 4])),
                Part::Process(..) => return Err(error("unexpected process substitution context")),
                Part::Var(name, quoted) => {
                    let value = self.expanded_var(name, substitution_status)?;
                    self.expanded_field(&mut fields, &value, *quoted, split_substitutions);
                }
                Part::Tilde(tilde, literal) => {
                    use brush_parser::word::TildeExpr::*;
                    let value = match tilde {
                        Home => self.value("HOME").unwrap_or_else(|| "~".to_owned()),
                        WorkingDir => self.cwd.to_string_lossy().into_owned(),
                        OldWorkingDir => self.value("OLDPWD").unwrap_or_else(|| "~-".to_owned()),
                        NthDirFromTopOfDirStack { n, .. } if *n == 0 => {
                            self.cwd.to_string_lossy().into_owned()
                        }
                        NthDirFromTopOfDirStack { n, .. } => {
                            self.dirs.iter().rev().nth(n - 1).map_or_else(
                                || literal.clone(),
                                |path| path.to_string_lossy().into_owned(),
                            )
                        }
                        NthDirFromBottomOfDirStack { n } => self.dirs.get(*n).map_or_else(
                            || literal.clone(),
                            |path| path.to_string_lossy().into_owned(),
                        ),
                        UserHome(_) => literal.clone(),
                    };
                    fields.literal(&if do_glob {
                        patterns::escape(&value)
                    } else {
                        value
                    });
                }
                Part::ZshIndex(name, index, quoted) => {
                    if self.zsh_dialect {
                        fields.literal(&self.array_element(name, index).unwrap_or_default());
                    } else {
                        let value = self.expanded_var(name, substitution_status)?;
                        if split_substitutions && !quoted {
                            let ifs = self.value("IFS");
                            fields.split(&value, ifs.as_deref().unwrap_or(" \t\n"), true);
                        } else {
                            fields.literal(&value);
                        }
                        fields.literal(&format!("[{index}]"));
                    }
                }
                Part::Arithmetic(source) => {
                    let source = self
                        .word(
                            &syntax::parse_word(source)?,
                            false,
                            substitution_status,
                            substitute,
                        )?
                        .join(" ");
                    let expression = arithmetic::parse(&source)?;
                    fields.literal(&arithmetic::evaluate(self, &expression)?.to_string());
                }
                Part::Array(name, index) => {
                    let value = if index == "*" {
                        let separator = self.value("IFS").unwrap_or_else(|| " ".to_owned());
                        let separator = separator
                            .chars()
                            .next()
                            .map_or_else(String::new, |c| c.to_string());
                        self.arrays.get(name).map(|items| items.join(&separator))
                    } else {
                        self.array_element(name, index)
                    };
                    fields.literal(value.as_deref().unwrap_or_default());
                }
                Part::Parameter(expr, quoted) => {
                    let value = self.parameter_expression(expr, substitution_status, substitute)?;
                    self.expanded_field(&mut fields, &value, *quoted, split_substitutions);
                }
                Part::ZshParameter {
                    flags,
                    name,
                    quoted,
                } => {
                    let value = self.zsh_parameter(flags, name)?;
                    self.expanded_field(&mut fields, &value, *quoted, split_substitutions);
                }
                Part::Brace(_) => return Err(error("unexpected nested brace expansion")),
                Part::Substitution { program, quoted } => {
                    let text = substitute(self, program)?;
                    if split_substitutions && !quoted {
                        let ifs = self.value("IFS");
                        fields.split(&text, ifs.as_deref().unwrap_or(" \t\n"), true);
                    } else {
                        fields.literal(&if do_glob {
                            patterns::escape(&text)
                        } else {
                            text
                        });
                    }
                }
            }
        }
        let fields = fields.finish(word.is_empty());
        if do_glob {
            patterns::paths(
                &self.cwd,
                fields,
                self.nullglob,
                self.nomatch,
                self.line_number,
            )
        } else {
            Ok(fields)
        }
    }
    fn report_unbound(&self, error: &io::Error, err: &File) -> io::Result<()> {
        if self.zsh_dialect
            && let Some(unbound) = error
                .get_ref()
                .and_then(|cause| cause.downcast_ref::<UnboundVariable>())
        {
            return writeln!(
                &*err,
                "zsh:{}: {}: parameter not set",
                self.line_number, unbound.0
            );
        }
        writeln!(
            &*err,
            "{}: line {}: {error}",
            self.positional[0].to_string_lossy(),
            self.line_number
        )
    }
    fn assign(&mut self, k: &str, v: String, export: bool) -> io::Result<()> {
        if self.readonly.contains(k) {
            return Err(error(format!("{k}: readonly variable")));
        }
        if self.all_export || export || self.env.contains_key(OsStr::new(k)) {
            self.env.insert(k.into(), v.clone().into());
        }
        self.locals.insert(k.into(), v);
        Ok(())
    }
    fn change_directory(&mut self, arg: &Path) -> io::Result<()> {
        let next = self.cwd.join(arg).canonicalize()?;
        if !next.is_dir() {
            return Err(error("cd: not a directory"));
        }
        self.env
            .insert("OLDPWD".into(), self.cwd.as_os_str().into());
        self.env.insert("PWD".into(), next.as_os_str().into());
        self.locals.remove("PWD");
        self.locals.remove("OLDPWD");
        self.cwd = next;
        Ok(())
    }
    pub(super) fn auto_cd(&mut self, line: &str, program: &Program) -> io::Result<bool> {
        let [(Link::Always, pipeline)] = program.as_slice() else {
            return Ok(false);
        };
        let [command] = pipeline.as_slice() else {
            return Ok(false);
        };
        let Some(first) = command.words.first() else {
            return Ok(false);
        };
        if command.negated || command.action.is_some() || !command.redirects.is_empty() {
            return Ok(false);
        }
        if first
            .iter()
            .any(|part| !matches!(part, Part::Text(_) | Part::Tilde(..)))
        {
            return Ok(false);
        }
        let Ok(names) = self.word(first, false, &Cell::new(None), &mut |_, _| {
            Err(error("dynamic command name"))
        }) else {
            return Ok(false);
        };
        let [name] = names.as_slice() else {
            return Ok(false);
        };
        if name.is_empty()
            || super::BUILTINS.contains(&name.as_str())
            || self.aliases.contains_key(name)
            || self.functions.contains_key(name)
            || name
                .split_once('=')
                .is_some_and(|(key, _)| syntax::identifier(key))
        {
            return Ok(false);
        }
        // An unquoted pasted directory may contain spaces. Take the complete literal
        // line only when every parsed word is unchanged; never reinterpret shell syntax.
        let candidate = if command.words.len() == 1 {
            name.as_str()
        } else if line
            .split_whitespace()
            .map(Some)
            .eq(command.words.iter().map(|word| match word.as_slice() {
                [Part::Text(text)] => Some(text.as_str()),
                _ => None,
            }))
        {
            line
        } else {
            return Ok(false);
        };
        let directory = self.cwd.join(candidate);
        if !directory.is_dir() {
            return Ok(false);
        }
        if super::lookup::paths(self, name, false).next().is_some() {
            return Ok(false);
        }
        self.change_directory(&directory)?;
        crate::stats::started_local();
        Ok(true)
    }
    fn builtin(
        &mut self,
        argv: &[String],
        streams: &mut Streams,
        control: &Arc<Control>,
        tty: bool,
        signal: Option<&Interrupt>,
    ) -> io::Result<Option<u8>> {
        let Some((name, args)) = argv.split_first() else {
            return Ok(Some(0));
        };
        let out = &mut streams.out;
        let code = match name.as_str() {
            query if super::lookup::is_query(query) => {
                super::lookup::describe(self, argv, streams)?
            }
            "printf" => {
                if let [flag, name, rest @ ..] = args
                    && flag == "-v"
                {
                    if !syntax::identifier(name) {
                        return Err(error("printf: invalid assignment name"));
                    }
                    let mut capture = Streams::memory()?;
                    let code = super::output::printf(rest, &mut capture, &mut streams.err)?;
                    capture.rewind()?;
                    let mut buffer = Vec::new();
                    capture
                        .take(crate::execution::MAX_OUTPUT as u64 + 1)
                        .read_to_end(&mut buffer)?;
                    if buffer.len() > crate::execution::MAX_OUTPUT {
                        return Err(error("printf assignment exceeds the output limit"));
                    }
                    buffer.retain(|&byte| byte != 0);
                    self.assign(name, String::from_utf8_lossy(&buffer).into_owned(), false)?;
                    code
                } else {
                    super::output::printf(args, out, &mut streams.err)?
                }
            }
            "echo" | "print" => super::output::print(name, args, out)?,
            "test" | "[" => super::condition::test(name, args, &self.cwd, &mut streams.err)?,
            ":" | "true" => 0,
            "false" => 1,
            "." | "source" | "eval" => self.evaluate(argv, streams, control, tty, signal)?,
            "exit" | "bye" | "return" => {
                if args.len() > 1 {
                    return Err(error("exit [STATUS]"));
                }
                let code = match args.first() {
                    None => self.status,
                    Some(n) => n
                        .parse::<u8>()
                        .map_err(|_| error("exit needs a status in 0..255"))?,
                };
                if name == "return" {
                    if self.source_depth == 0 && self.function_locals.is_empty() {
                        return Err(error("return: only valid in a function or sourced file"));
                    }
                    self.returning = Some(code);
                } else {
                    self.exit = Some(code);
                }
                code
            }
            "dirs" | "pushd" | "popd" => self.directory_stack(name, args, out)?,
            "cd" | "chdir" => {
                if args.len() > 1 {
                    return Err(error("cd [DIRECTORY]"));
                }
                let arg = match args.first().map(String::as_str) {
                    None | Some("~") => self.lookup("HOME"),
                    Some("-") => self.lookup("OLDPWD"),
                    Some(s) => s.into(),
                };
                if arg.is_empty() {
                    return Err(error("cd: directory is unset"));
                }
                self.change_directory(Path::new(&arg))?;
                0
            }
            "pwd" => {
                writeln!(out, "{}", self.cwd.display())?;
                0
            }
            "alias" => {
                let display = |out: &mut File, name: &str, body: &str| {
                    writeln!(out, "alias {name}='{}'", body.replace('\'', "'\\''"))
                };
                if args.is_empty() {
                    for (name, (body, _)) in &self.aliases {
                        display(out, name, body)?;
                    }
                }
                for arg in args {
                    let Some((key, body)) = arg.split_once('=') else {
                        let (body, _) = self
                            .aliases
                            .get(arg)
                            .ok_or_else(|| error(format!("alias: unknown name {arg}")))?;
                        display(out, arg, body)?;
                        continue;
                    };
                    if key.is_empty()
                        || key.starts_with('-')
                        || !key
                            .chars()
                            .all(|c| c.is_alphanumeric() || "_+.-".contains(c))
                    {
                        return Err(error("invalid alias name"));
                    }
                    let program = syntax::program(body)?;
                    let [(Link::Always, pipeline)] = program.as_slice() else {
                        return Err(error("alias needs one command"));
                    };
                    let [command] = pipeline.as_slice() else {
                        return Err(error("alias needs one command"));
                    };
                    if command.words.is_empty() || !command.redirects.is_empty() {
                        return Err(error("alias needs a simple command"));
                    }
                    self.aliases
                        .insert(key.into(), (body.into(), command.words.clone()));
                }
                0
            }
            "unalias" => {
                for name in args {
                    self.aliases.remove(name);
                }
                0
            }
            "read" => {
                let result = read::line(args, &mut streams.input, &mut streams.err, signal)?;
                if let Some((name, value, array)) = result.assignment {
                    if array {
                        if self.readonly.contains(name) {
                            return Err(error(format!("{name}: readonly variable")));
                        }
                        let mut fields = substitution::Fields::default();
                        let ifs = self.value("IFS");
                        fields.split(&value, ifs.as_deref().unwrap_or(" \t\n"), false);
                        self.arrays.insert(name.to_owned(), fields.finish(false));
                        self.locals.remove(name);
                        self.env.remove(OsStr::new(name));
                    } else {
                        self.assign(name, value, false)?;
                    }
                }
                result.status
            }
            "set" => self.set_parameters(args, out)?,
            "setopt" | "unsetopt" => self.set_named_options(name, args, streams)?,
            "shift" => self.shift_parameters(args)?,
            "local" => {
                for arg in args {
                    let name = arg.split('=').next().unwrap_or_default();
                    if !syntax::identifier(name) {
                        return Err(error("local: invalid variable name"));
                    }
                    let Some(scope) = self.function_locals.last_mut() else {
                        return Err(error("local: only valid inside a function"));
                    };
                    scope.entry(name.to_owned()).or_insert_with(|| LocalValue {
                        local: self.locals.get(name).cloned(),
                        exported: self.env.get(OsStr::new(name)).cloned(),
                        array: self.arrays.get(name).cloned(),
                        readonly: self.readonly.contains(name),
                    });
                    let value = arg.split_once('=').map_or("", |(_, value)| value);
                    self.assign(name, value.to_owned(), false)?;
                }
                0
            }
            "break" | "continue" => {
                let count = match args {
                    [] => 1,
                    [count] => count
                        .parse::<usize>()
                        .ok()
                        .filter(|&v| v > 0)
                        .ok_or_else(|| error(format!("{name}: expected a positive loop count")))?,
                    _ => return Err(error(format!("{name}: too many arguments"))),
                };
                if self.loop_depth != 0 {
                    self.loop_control = Some((name == "break", count.min(self.loop_depth)));
                }
                0
            }
            "jobs" if args.is_empty() => {
                self.jobs.list(out)?;
                0
            }
            "wait" if args == ["-n"] => self.jobs.wait_next(signal)?,
            "wait" => self.jobs.wait(args)?,
            "trap" => self.trap(args, out)?,
            "shopt" => match args {
                [flag, option] if option == "nullglob" && matches!(flag.as_str(), "-s" | "-u") => {
                    self.nullglob = flag == "-s";
                    0
                }
                _ => return Err(error("shopt: expected -s or -u nullglob")),
            },
            "readonly" | "export" | "typeset" | "declare" => {
                self.declare_variables(name, args, out)?
            }
            "unset" => {
                let (functions, args) = match args.split_first() {
                    Some((flag, rest)) if flag == "-f" => (true, rest),
                    Some((flag, rest)) if matches!(flag.as_str(), "-v" | "--") => (false, rest),
                    _ => (false, args),
                };
                for entry in args {
                    if functions {
                        self.functions.remove(entry);
                    } else {
                        if !syntax::identifier(entry) || self.readonly.contains(entry) {
                            return Err(error(format!("unset: cannot unset {entry}")));
                        }
                        self.locals.remove(entry);
                        self.arrays.remove(entry);
                        self.env.remove(OsStr::new(entry));
                    }
                }
                0
            }
            _ => return Ok(None),
        };
        crate::stats::started_local();
        Ok(Some(code))
    }
}
pub(super) struct Streams {
    pub input: File,
    pub out: File,
    pub err: File,
}
impl Streams {
    pub fn terminal() -> io::Result<Self> {
        Ok(Self {
            input: io::stdin().as_fd().try_clone_to_owned()?.into(),
            out: io::stdout().as_fd().try_clone_to_owned()?.into(),
            err: io::stderr().as_fd().try_clone_to_owned()?.into(),
        })
    }
    fn copy(&self) -> io::Result<Self> {
        Ok(Self {
            input: self.input.try_clone()?,
            out: self.out.try_clone()?,
            err: self.err.try_clone()?,
        })
    }
    fn memory() -> io::Result<File> {
        // SAFETY: the static C string is terminated, and success returns a newly owned fd.
        let fd = unsafe { libc::memfd_create(c"zrun-here".as_ptr(), libc::MFD_CLOEXEC) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: memfd_create returned a new fd which is transferred to File.
        Ok(unsafe { File::from_raw_fd(fd) })
    }

    fn here(&mut self, text: &str) -> io::Result<()> {
        let mut file = Self::memory()?;
        file.write_all(text.as_bytes())?;
        file.rewind()?;
        self.input = file;
        Ok(())
    }

    fn redirect(&mut self, op: Redirect, path: &Path) -> io::Result<()> {
        match op {
            Redirect::Input => self.input = File::open(path)?,
            Redirect::Here => return Err(error("unexpected expanded here-document path")),
            Redirect::ErrorToOutput => self.err = self.out.try_clone()?,
            Redirect::OutputToError => self.out = self.err.try_clone()?,
            _ => {
                let append = matches!(op, Redirect::Append | Redirect::AppendError);
                let file = OpenOptions::new()
                    .write(true)
                    .create(true)
                    .truncate(!append)
                    .append(append)
                    .open(path)?;
                if matches!(op, Redirect::Error | Redirect::AppendError) {
                    self.err = file;
                } else {
                    self.out = file;
                }
            }
        };
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct Control {
    active: Mutex<(bool, Vec<i32>)>,
    background: bool,
}
impl Control {
    pub fn background() -> Self {
        Self {
            background: true,
            ..Self::default()
        }
    }
    pub fn cancel(&self) {
        let mut c = self.active.lock().unwrap();
        c.0 = true;
        for &group in &c.1 {
            signal_group(group, libc::SIGKILL);
        }
    }
    fn check(&self) -> io::Result<()> {
        if self.active.lock().unwrap().0 {
            Err(io::Error::new(io::ErrorKind::Interrupted, "task cancelled"))
        } else {
            Ok(())
        }
    }
    fn register(&self, group: i32) -> io::Result<()> {
        let mut active = self.active.lock().unwrap();
        active.1.push(group);
        if active.0 {
            signal_group(group, libc::SIGKILL);
            Err(io::Error::new(io::ErrorKind::Interrupted, "task cancelled"))
        } else {
            Ok(())
        }
    }
    fn unregister(&self, group: i32) {
        self.active.lock().unwrap().1.retain(|&id| id != group);
    }
}
fn signal_group(id: i32, sig: i32) {
    if id > 0 {
        // SAFETY: only the process group owned by this pipeline is addressed.
        unsafe {
            libc::kill(-id, sig);
        }
    }
}
fn foreground(id: i32) {
    // SAFETY: temporarily blocking SIGTTOU lets the shell restore the foreground terminal from a background group.
    unsafe {
        let mut set = std::mem::zeroed();
        let mut old = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGTTOU);
        if libc::pthread_sigmask(libc::SIG_BLOCK, &set, &mut old) == 0 {
            libc::tcsetpgrp(0, id);
            libc::pthread_sigmask(libc::SIG_SETMASK, &old, std::ptr::null_mut());
        }
    }
}
struct Pipeline<'a> {
    children: Vec<(usize, Child)>,
    group: i32,
    restore: Option<i32>,
    control: &'a Control,
}
impl Drop for Pipeline<'_> {
    fn drop(&mut self) {
        if !self.children.is_empty() {
            signal_group(self.group, libc::SIGKILL);
            for (_, c) in &mut self.children {
                if self.group == 0 {
                    let _ = c.kill();
                }
                let _ = c.wait();
            }
        }
        if self.group > 0 {
            self.control.unregister(self.group);
        }
        if let Some(group) = self.restore {
            foreground(group);
        }
    }
}
fn status(e: std::process::ExitStatus) -> u8 {
    e.code().unwrap_or_else(|| 128 + e.signal().unwrap_or(0)) as u8
}
fn missing(e: &io::Error) -> u8 {
    if e.kind() == io::ErrorKind::NotFound {
        127
    } else {
        126
    }
}

fn duplicate_pipe(streams: &mut Streams) -> io::Result<std::thread::JoinHandle<io::Result<()>>> {
    let (mut input, output) = io::pipe()?;
    let mut targets = [
        Some(streams.out.try_clone()?),
        Some(streams.err.try_clone()?),
    ];
    streams.out = File::from(OwnedFd::from(output));
    std::thread::Builder::new()
        .name("zrun-multio".into())
        .spawn(move || {
            let mut buffer = [0; 8192];
            loop {
                let count = input.read(&mut buffer)?;
                if count == 0 {
                    return Ok(());
                }
                for target in &mut targets {
                    if let Some(file) = target
                        && let Err(error) = file.write_all(&buffer[..count])
                    {
                        if error.kind() != io::ErrorKind::BrokenPipe {
                            return Err(error);
                        }
                        *target = None;
                    }
                }
                if targets.iter().all(Option::is_none) {
                    return Ok(());
                }
            }
        })
}

fn pipeline(
    state: &mut State,
    cmds: &[syntax::Command],
    base: &Streams,
    control: &Arc<Control>,
    tty: bool,
    signal: Option<&Interrupt>,
) -> io::Result<u8> {
    control.check()?;
    let mut pipeline = Pipeline {
        children: Vec::new(),
        group: 0,
        restore: None,
        control,
    };
    let mut writers = Vec::new();
    let mut multi_outputs = Vec::new();
    let mut statuses = vec![0; cmds.len()];
    let pipefail = state.pipefail;
    let mut input = None;
    let mut exits = false;
    let mut process_substitutions = process_substitution::Substitutions::default();
    // Noninteractive foreground commands inherit the caller's process group so
    // interrupts and hangups delivered to a script also reach its children.
    let owns_group = tty || control.background;
    for (i, ast) in cmds.iter().enumerate() {
        let last = i + 1 == cmds.len();
        let first_substitution = process_substitutions.len();
        let mut streams = base.copy()?;
        if let Some(fd) = input.take() {
            streams.input = fd;
        }
        if !last {
            let (r, w) = io::pipe()?;
            input = Some(File::from(OwnedFd::from(r)));
            streams.out = File::from(OwnedFd::from(w));
        }
        let assignment_word = |word: &Word| match word.first() {
            Some(Part::Text(prefix)) => prefix
                .split_once('=')
                .is_some_and(|(name, _)| syntax::identifier(name)),
            _ => false,
        };
        let n = ast
            .words
            .iter()
            .take_while(|word| assignment_word(word))
            .count();
        let substitution_status = Cell::new(None);
        let substitution_streams = Streams {
            input: if state.zsh_dialect {
                base.input.try_clone()?
            } else {
                streams.input.try_clone()?
            },
            out: base.out.try_clone()?,
            err: base.err.try_clone()?,
        };
        let mut expand = || -> io::Result<Vec<String>> {
            let mut words: Vec<String> = Vec::new();
            let mut substitute = |state: &State, program: &Program| {
                let previous = substitution_status.get().unwrap_or(state.status);
                let (text, code) = substitution::run(
                    state,
                    program,
                    previous,
                    &substitution_streams,
                    control,
                    tty,
                    signal,
                )?;
                substitution_status.set(Some(code));
                Ok(text)
            };
            for w in &ast.words[n..] {
                if let [Part::Process(direction, program)] = w.as_slice() {
                    let file = process_substitutions.open(
                        direction,
                        state.clone(),
                        program.clone(),
                        base,
                    )?;
                    words.push(format!("/dev/fd/{}", file.as_raw_fd()));
                } else if matches!(w.as_slice(), [Part::Var(name, _)] if name == "@") {
                    words.extend(
                        state
                            .positional
                            .iter()
                            .skip(1)
                            .map(|v| v.to_string_lossy().into_owned()),
                    );
                } else {
                    let declaration = words.first().is_some_and(|name| {
                        matches!(
                            name.as_str(),
                            "export" | "readonly" | "typeset" | "declare" | "local"
                        )
                    });
                    words.extend(state.word(
                        w,
                        !declaration || !assignment_word(w),
                        &substitution_status,
                        &mut substitute,
                    )?);
                }
            }
            // Explicit command/exec bypass aliases. Expand alias arguments before
            // opening any redirection, just like the original command arguments.
            if let Some(name) = words.first()
                && !matches!(name.as_str(), "command" | "builtin" | "exec")
                && let Some((_, definition)) = state.aliases.get(name)
            {
                let definition = definition.clone();
                let mut expansion = Vec::new();
                for word in &definition {
                    expansion.extend(state.word(
                        word,
                        true,
                        &substitution_status,
                        &mut substitute,
                    )?);
                }
                words.splice(..1, expansion);
            }
            let mut assignments = Vec::with_capacity(n + words.len());
            for word in &ast.words[..n] {
                assignments.extend(state.word(
                    word,
                    false,
                    &substitution_status,
                    &mut substitute,
                )?);
            }
            assignments.append(&mut words);
            for (op, path) in &ast.redirects {
                if let [Part::Process(direction, program)] = path.as_slice() {
                    let file = process_substitutions.open(
                        direction,
                        state.clone(),
                        program.clone(),
                        base,
                    )?;
                    match op {
                        Redirect::Input => streams.input = file.try_clone()?,
                        Redirect::Output => streams.out = file.try_clone()?,
                        Redirect::Error => streams.err = file.try_clone()?,
                        _ => return Err(error("unsupported process substitution redirection")),
                    }
                    continue;
                }
                let paths = state.word(
                    path,
                    *op != Redirect::Here,
                    &substitution_status,
                    &mut substitute,
                )?;
                let [path] = paths.as_slice() else {
                    return Err(error("ambiguous redirect"));
                };
                if state.zsh_dialect && ast.pipe_stderr && *op == Redirect::OutputToError {
                    multi_outputs.push(duplicate_pipe(&mut streams)?);
                } else if *op == Redirect::Here {
                    streams.here(path)?;
                } else {
                    streams.redirect(*op, &state.cwd.join(path))?;
                }
            }
            Ok(assignments)
        };
        let words = match expand() {
            Ok(expanded) => expanded,
            Err(error)
                if cmds.len() > 1 && error.get_ref().is_some_and(|e| e.is::<UnboundVariable>()) =>
            {
                state.report_unbound(&error, &streams.err)?;
                statuses[i] = state.expansion_exit.unwrap_or(1);
                continue;
            }
            Err(error) => return Err(error),
        };
        if let Some(action) = &ast.action {
            if cmds.len() == 1 {
                let result = compound::Context {
                    streams: &streams,
                    control,
                    tty,
                    signal,
                }
                .action(state, action);
                drop(streams);
                let status = result?;
                process_substitutions.finish()?;
                return Ok(status);
            }
            let mut stage = state.clone();
            if last {
                statuses[i] = compound::Context {
                    streams: &streams,
                    control,
                    tty: false,
                    signal: None,
                }
                .action(&mut stage, action)?;
            } else {
                let (action, control) = (action.clone(), Arc::clone(control));
                writers.push((
                    i,
                    std::thread::Builder::new().spawn(move || {
                        compound::Context {
                            streams: &streams,
                            control: &control,
                            tty: false,
                            signal: None,
                        }
                        .action(&mut stage, &action)
                    })?,
                ));
            }
            continue;
        }
        let assignments = words[..n]
            .iter()
            .map(|word| word.split_once('=').expect("validated assignment"));
        let mut args = &words[n..];
        let replaces_shell = args.first().is_some_and(|s| s == "exec");
        let mut standard_path = false;
        let mut builtin_only = false;
        loop {
            match args.split_first() {
                Some((name, rest)) if name == "builtin" => {
                    builtin_only = true;
                    args = if rest.first().is_some_and(|v| v == "--") {
                        &rest[1..]
                    } else {
                        rest
                    };
                }
                Some((name, rest)) if name == "command" => {
                    let flags = rest
                        .iter()
                        .take_while(|v| v.starts_with('-') && v.as_str() != "--");
                    if flags.clone().any(|v| v.bytes().skip(1).any(|b| b != b'p')) {
                        break;
                    }
                    let nflags = flags.count();
                    standard_path |= nflags > 0;
                    args = &rest[nflags..];
                    if args.first().is_some_and(|v| v == "--") {
                        args = &args[1..];
                    }
                }
                Some((name, rest)) if name == "exec" => {
                    args = rest;
                    break;
                }
                _ => break,
            }
        }
        if cmds.len() == 1 && replaces_shell && !args.is_empty() {
            exits = true;
        }
        if args.is_empty() && cmds.len() == 1 {
            for (k, v) in assignments {
                state.assign(k, v.into(), false)?;
            }
            return Ok(substitution_status.get().unwrap_or(0));
        }
        if args.is_empty() {
            statuses[i] = substitution_status.get().unwrap_or(0);
            continue;
        }
        if words
            .get(n)
            .is_some_and(|word| !matches!(word.as_str(), "command" | "builtin" | "exec"))
            && let Some(function) = state.functions.get(&args[0]).cloned()
        {
            let context = compound::Context {
                streams: &streams,
                control,
                tty,
                signal,
            };
            if cmds.len() == 1 && n == 0 {
                return context.function(state, function, &args[1..]);
            }
            let mut stage = state.clone();
            for (key, val) in assignments {
                stage.assign(key, val.to_owned(), true)?;
            }
            let args = args[1..].to_vec();
            if last {
                statuses[i] = context.function(&mut stage, function, &args)?;
            } else {
                let control = Arc::clone(control);
                writers.push((
                    i,
                    std::thread::Builder::new().spawn(move || {
                        compound::Context {
                            streams: &streams,
                            control: &control,
                            tty: false,
                            signal: None,
                        }
                        .function(&mut stage, function, &args)
                    })?,
                ));
            }
            continue;
        }
        // A non-final builtin may fill a pipe before the following command starts.
        // Writers own a private session. The final builtin can update the parent.
        let native = args.first().is_some_and(|name| {
            super::BUILTINS.contains(&name.as_str())
                && !matches!(
                    name.as_str(),
                    "ai" | "zsh-call" | "async" | "await" | "shell" | "exec" | "builtin"
                )
        });
        if native && (cmds.len() > 1 || n > 0) {
            if last && n == 0 {
                let code = state
                    .builtin(args, &mut streams, control, tty, signal)?
                    .expect("native builtin");
                statuses[i] = code;
                continue;
            }
            let mut session = state.clone();
            if !last && session.zsh_dialect {
                session.jobs = Default::default();
            }
            for (key, value) in assignments {
                session.assign(key, value.to_owned(), true)?;
            }
            let argv = args.to_vec();
            let stage_control = if last {
                control.clone()
            } else {
                Arc::new(Control::background())
            };
            let mut run = move || -> io::Result<u8> {
                match session.builtin(&argv, &mut streams, &stage_control, false, None) {
                    Ok(Some(code)) => Ok(code),
                    Ok(None) => Err(error("invalid builtin dispatch")),
                    Err(e) => {
                        writeln!(streams.err, "zrun: {e}")?;
                        Ok(1)
                    }
                }
            };
            if last {
                statuses[i] = run()?;
            } else {
                writers.push((i, std::thread::Builder::new().spawn(run)?));
            }
            continue;
        }
        if cmds.len() == 1
            && n == 0
            && let Some(code) = state.builtin(args, &mut streams, control, tty, signal)?
        {
            drop(streams);
            process_substitutions.finish()?;
            return Ok(code);
        }
        let Some((name, rest)) = args.split_first() else {
            return Err(error("expected an executable in pipeline"));
        };
        if builtin_only {
            writeln!(streams.err, "builtin: {name}: not a shell builtin")?;
            return Ok(1);
        }
        // PATH lookup follows the session's exported environment, even after cd and export.
        let mut forwarded = rest;
        let dispatch_ai = name == "ai"
            && words
                .get(n)
                .is_some_and(|first| first != "command" && first != "exec");
        let mut cmd = if name == "zsh-call"
            && words
                .get(n)
                .is_some_and(|first| first != "command" && first != "exec")
        {
            let (target, args) = rest
                .split_first()
                .ok_or_else(|| error("zsh-call needs a command name"))?;
            if target.is_empty()
                || target.starts_with('-')
                || !target
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_+.-".contains(&b))
            {
                return Err(error("invalid zsh command name"));
            }
            // Zsh expands aliases while parsing. Only the validated name is in
            // that source text. Each external argument travels separately in argv.
            let mut zsh = Command::new("zsh");
            zsh.args(["-ic", &format!("{target} \"$@\""), "zrun-zsh-call"]);
            forwarded = args;
            zsh
        } else if dispatch_ai {
            let mut this = Command::new(std::env::current_exe()?);
            this.arg("ai");
            this
        } else {
            Command::new(name)
        };
        cmd.args(forwarded)
            .current_dir(&state.cwd)
            .env_clear()
            .envs(&state.env)
            .envs(assignments)
            .stdin(Stdio::from(streams.input))
            .stdout(Stdio::from(streams.out))
            .stderr(Stdio::from(streams.err.try_clone()?));
        if standard_path {
            cmd.env("PATH", "/bin:/usr/bin");
        }
        if owns_group {
            cmd.process_group(pipeline.group);
        }
        let handoff = (tty && pipeline.children.is_empty() && state.terminal_handoff.is_none())
            .then(super::terminal_resume::Handoff::capture);
        let inherited = process_substitutions.descriptors_since(first_substitution);
        if !inherited.is_empty() {
            // SAFETY: before exec, the child only clears CLOEXEC on its own pipe endpoints
            // using async-signal-safe fcntl. The parent's descriptors remain untouched.
            unsafe {
                cmd.pre_exec(move || {
                    for &fd in &inherited {
                        if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                            return Err(io::Error::last_os_error());
                        }
                    }
                    Ok(())
                });
            }
        }
        let child = match cmd.spawn() {
            Ok(child) => child,
            Err(e) => {
                if e.kind() == io::ErrorKind::NotFound && !name.contains('/') {
                    if state.zsh_dialect {
                        writeln!(
                            streams.err,
                            "zsh:{}: command not found: {name}",
                            state.line_number
                        )?;
                    } else {
                        writeln!(
                            streams.err,
                            "{}: line {}: {name}: command not found",
                            state.positional[0].to_string_lossy(),
                            state.line_number
                        )?;
                    }
                } else {
                    writeln!(streams.err, "zrun: {name}: {e}")?;
                }
                statuses[i] = missing(&e);
                continue;
            }
        };
        let first = pipeline.children.is_empty();
        if first && owns_group {
            pipeline.group = child.id() as i32;
        }
        pipeline.children.push((i, child));
        if first {
            if owns_group {
                control.register(pipeline.group)?;
            }
            if tty {
                // SAFETY: descriptor 0 is the terminal used for this foreground pipeline.
                let owner = unsafe { libc::tcgetpgrp(0) };
                if owner > 0 {
                    if let Some(handoff) = handoff {
                        state.terminal_handoff = Some(handoff);
                    }
                    pipeline.restore = Some(owner);
                    foreground(pipeline.group);
                    signal_group(pipeline.group, libc::SIGCONT);
                }
            }
        }
        if !dispatch_ai {
            crate::stats::started_local();
        }
    }
    for (index, c) in &mut pipeline.children {
        let exit = c.wait()?;
        if pipeline.restore.is_some()
            && let Some(signal) = exit.signal()
        {
            state.interrupted |= signal == libc::SIGINT;
            if let Some(handoff) = &mut state.terminal_handoff {
                handoff.interrupted = true;
            }
        }
        statuses[*index] = status(exit);
    }
    pipeline.children.clear();
    for (index, writer) in writers {
        statuses[index] = writer
            .join()
            .map_err(|_| error("builtin pipeline stage panicked"))??;
    }
    for output in multi_outputs {
        output.join().map_err(|_| error("multio worker failed"))??;
    }
    if !state.interrupted {
        process_substitutions.finish()?;
    }
    let code = if pipefail {
        statuses
            .into_iter()
            .rev()
            .find(|&code| code != 0)
            .unwrap_or(0)
    } else {
        statuses.last().copied().unwrap_or(0)
    };
    if exits {
        state.exit = Some(code);
    }
    Ok(code)
}
pub(super) fn execute(
    state: &mut State,
    program: &Program,
    streams: &Streams,
    control: &Arc<Control>,
    tty: bool,
    signal: Option<&Interrupt>,
) -> u8 {
    let mut lists = program.iter().peekable();
    while let Some((link, cmds)) = lists.next() {
        if matches!(link, Link::Success) && state.status != 0
            || matches!(link, Link::Failure) && state.status == 0
        {
            continue;
        }
        // A status inspected by && or || cannot trigger errexit, including
        // inside an eval or sourced file invoked as the inspected command.
        let previous = state.ignore_errexit;
        let negated = cmds[0].negated;
        state.ignore_errexit |=
            negated || lists.peek().is_some_and(|(link, _)| *link != Link::Always);
        state.status = match pipeline(state, cmds, streams, control, tty, signal) {
            Ok(s) => s,
            Err(e)
                if e.get_ref()
                    .is_some_and(|source| source.is::<UnboundVariable>()) =>
            {
                let _ = state.report_unbound(&e, &streams.err);
                let code = if state.zsh_dialect {
                    1
                } else {
                    state.expansion_exit.unwrap_or(1)
                };
                state.exit = state.expansion_exit.map(|_| code);
                state.ignore_errexit = previous;
                state.status = code;
                return code;
            }
            Err(e)
                if e.get_ref()
                    .is_some_and(|cause| cause.is::<patterns::NoMatch>()) =>
            {
                let _ = writeln!(&streams.err, "{e}");
                state.ignore_errexit = previous;
                state.status = 1;
                state.exit = state.expansion_exit.map(|_| 1);
                return 1;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {
                state.ignore_errexit = previous;
                state.status = 130;
                state.interrupted = true;
                return 130;
            }
            Err(e) => {
                let _ = writeln!(&streams.err, "zrun: {e}");
                1
            }
        };
        state.handle_signals(streams, control, tty, signal);
        if state.interrupted {
            state.ignore_errexit = previous;
            state.status = 130;
            break;
        }
        if negated && state.exit.is_none() {
            state.status = u8::from(state.status == 0);
        }
        if state.errexit
            && !state.ignore_errexit
            && state.status != 0
            && state.exit.is_none()
            && state.returning.is_none()
        {
            state.exit = Some(state.status);
        }
        state.ignore_errexit = previous;
        if state.stopped()
            || signal.is_some_and(|signal| {
                signal.terminate.load(std::sync::atomic::Ordering::SeqCst) != 0
            })
        {
            break;
        }
    }
    state.status
}
