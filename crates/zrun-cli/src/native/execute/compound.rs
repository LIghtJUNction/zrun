use super::{
    Control, Interrupt, Program, State, Streams, Word, arithmetic, error, execute, syntax,
};
use brush_parser::ast::{BinaryPredicate, CaseItemPostAction, ExtendedTestExpr};
use std::{
    cell::Cell,
    collections::BTreeMap,
    ffi::{OsStr, OsString},
    io,
    sync::Arc,
};

pub(super) struct Context<'a> {
    pub streams: &'a Streams,
    pub control: &'a Arc<Control>,
    pub tty: bool,
    pub signal: Option<&'a Interrupt>,
}

impl Context<'_> {
    fn program(&self, state: &mut State, body: &Program) -> u8 {
        if body.is_empty() {
            return 0;
        }
        execute(
            state,
            body,
            self.streams,
            self.control,
            self.tty,
            self.signal,
        )
    }

    fn condition(&self, state: &mut State, program: &Program) -> bool {
        let before = std::mem::replace(&mut state.ignore_errexit, true);
        let succeeded = self.program(state, program) == 0;
        state.ignore_errexit = before;
        succeeded
    }

    fn expand(&self, state: &mut State, word: &Word, split: bool) -> io::Result<Vec<String>> {
        let status = Cell::new(None);
        state.word(word, split, &status, &mut |state, program| {
            let before = status.get().unwrap_or(state.status);
            let (text, code) = super::substitution::run(
                state,
                program,
                before,
                self.streams,
                self.control,
                self.tty,
                self.signal,
            )?;
            status.set(Some(code));
            Ok(text)
        })
    }

    fn scalar(&self, state: &mut State, word: &Word) -> io::Result<String> {
        Ok(self.expand(state, word, false)?.join(" "))
    }

    pub(super) fn function(
        &self,
        state: &mut State,
        function: Arc<syntax::Command>,
        args: &[String],
    ) -> io::Result<u8> {
        if state.function_locals.len() >= 64 {
            return Err(error("function call nesting limit reached"));
        }
        let mut parameters = vec![state.positional[0].clone()];
        parameters.extend(args.iter().map(OsString::from));
        let saved = std::mem::replace(&mut state.positional, parameters);
        state.function_locals.push(BTreeMap::new());
        let result = super::pipeline(
            state,
            std::slice::from_ref(function.as_ref()),
            self.streams,
            self.control,
            self.tty,
            self.signal,
        );
        state.restore_function_locals();
        state.positional = saved;
        let returned = state.returning.take();
        result.map(|status| returned.unwrap_or(status))
    }

    pub(super) fn action(&self, state: &mut State, action: &syntax::Action) -> io::Result<u8> {
        use syntax::Action::*;
        match action {
            Block(body) => Ok(self.program(state, body)),
            Subshell(body) => {
                let mut child = state.clone();
                child.terminal_handoff = None;
                child.jobs = Default::default();
                child.exit_trap = None;
                let code = self.program(&mut child, body);
                state.interrupted |= child.interrupted;
                Ok(child.run_exit_trap(self.streams, self.control, code))
            }
            Define(name, command) => {
                state
                    .functions
                    .insert(name.clone(), Arc::new(*command.clone()));
                Ok(0)
            }
            For(name, words, body) => {
                let mut values = Vec::new();
                if let Some(words) = words {
                    for word in words {
                        if matches!(word.as_slice(), [syntax::Part::Var(name, _)] if name == "@") {
                            values.extend(
                                state
                                    .positional
                                    .iter()
                                    .skip(1)
                                    .map(|v| v.to_string_lossy().into_owned()),
                            );
                        } else {
                            values.extend(self.expand(state, word, true)?);
                        }
                    }
                } else {
                    values.extend(
                        state
                            .positional
                            .iter()
                            .skip(1)
                            .map(|v| v.to_string_lossy().into_owned()),
                    );
                }
                state.loop_depth += 1;
                let result = (|| {
                    let mut status = 0;
                    for value in values {
                        state.assign(name, value, false)?;
                        status = self.program(state, body);
                        if state.loop_stops() {
                            break;
                        }
                    }
                    Ok(status)
                })();
                state.loop_depth -= 1;
                result
            }
            ArithmeticFor(expressions, body) => {
                let [init, condition, update] = expressions
                    .each_ref()
                    .map(|expr| expr.as_deref().map(arithmetic::parse).transpose());
                let (init, condition, update) = (init?, condition?, update?);
                if let Some(expr) = init {
                    arithmetic::evaluate(state, &expr)?;
                }
                state.loop_depth += 1;
                let result = (|| {
                    let mut status = 0;
                    loop {
                        self.control.check()?;
                        if let Some(expr) = &condition
                            && arithmetic::evaluate(state, expr)? == 0
                        {
                            break;
                        }
                        status = self.program(state, body);
                        if state.loop_stops() {
                            break;
                        }
                        if let Some(expr) = &update {
                            arithmetic::evaluate(state, expr)?;
                        }
                    }
                    Ok(status)
                })();
                state.loop_depth -= 1;
                result
            }
            While {
                condition,
                body,
                until,
            } => {
                state.loop_depth += 1;
                let mut status = 0;
                loop {
                    self.control.check()?;
                    let success = self.condition(state, condition);
                    if state.loop_stops() || success == *until {
                        break;
                    }
                    status = self.program(state, body);
                    if state.loop_stops() {
                        break;
                    }
                }
                state.loop_depth -= 1;
                Ok(status)
            }
            If(arms) => {
                for (condition, body) in arms {
                    let run = condition
                        .as_ref()
                        .is_none_or(|test| self.condition(state, test));
                    if state.stopped() {
                        return Ok(state.status);
                    }
                    if run {
                        return Ok(self.program(state, body));
                    }
                }
                Ok(0)
            }
            Case(word, arms) => {
                let value = self.scalar(state, word)?;
                let mut status = 0;
                let mut fallthrough = false;
                for arm in arms {
                    let mut matched = fallthrough;
                    for pattern in &arm.patterns {
                        if matched {
                            break;
                        }
                        matched = self.pattern(state, pattern, &value)?;
                    }
                    if !matched {
                        continue;
                    }
                    status = self.program(state, &arm.body);
                    if state.stopped() || matches!(arm.after, CaseItemPostAction::ExitCase) {
                        break;
                    }
                    fallthrough = matches!(
                        arm.after,
                        CaseItemPostAction::UnconditionallyExecuteNextCaseItem
                    );
                }
                Ok(status)
            }
            Test(expr) => self.test(state, expr).map(|success| u8::from(!success)),
            Arithmetic(source) => arithmetic::evaluate(state, &arithmetic::parse(source)?)
                .map(|number| u8::from(number == 0)),
            Array(name, elements) => {
                if state.readonly.contains(name) {
                    return Err(error(format!("{name}: readonly variable")));
                }
                let mut values = Vec::new();
                for element in elements {
                    values.extend(self.expand(state, element, true)?);
                }
                state.arrays.insert(name.clone(), values);
                state.locals.remove(name);
                state.env.remove(OsStr::new(name));
                Ok(0)
            }
            Background(body) => {
                let id = state
                    .jobs
                    .start(state.clone(), body.clone(), self.streams)?;
                state.last_background = Some(id);
                Ok(0)
            }
        }
    }

    fn pattern(&self, state: &mut State, pattern: &str, value: &str) -> io::Result<bool> {
        let mut compiled = String::new();
        for part in syntax::parse_word(pattern)? {
            if let syntax::Part::Glob(c) = part {
                compiled.push(c);
            } else {
                let text = self.scalar(state, &vec![part])?;
                compiled.push_str(&super::patterns::escape(&text));
            }
        }
        super::patterns::matches(&compiled, value, state.extended_glob)
    }

    fn test(&self, state: &mut State, expr: &ExtendedTestExpr) -> io::Result<bool> {
        use ExtendedTestExpr::*;
        match expr {
            And(l, r) => Ok(self.test(state, l)? && self.test(state, r)?),
            Or(l, r) => Ok(self.test(state, l)? || self.test(state, r)?),
            Not(expr) => Ok(!self.test(state, expr)?),
            Parenthesized(expr) => self.test(state, expr),
            UnaryTest(predicate, word) => {
                let value = self.scalar(state, &syntax::parse_word(&word.value)?)?;
                super::super::condition::extended_unary(&state.cwd, &predicate.to_string(), &value)
            }
            BinaryTest(predicate, lhs, rhs) => {
                let value = self.scalar(state, &syntax::parse_word(&lhs.value)?)?;
                match predicate {
                    BinaryPredicate::StringExactlyMatchesPattern => {
                        self.pattern(state, &rhs.value, &value)
                    }
                    BinaryPredicate::StringDoesNotExactlyMatchPattern => {
                        self.pattern(state, &rhs.value, &value).map(|v| !v)
                    }
                    _ => {
                        let rhs = self.scalar(state, &syntax::parse_word(&rhs.value)?)?;
                        super::super::condition::extended_binary(
                            &state.cwd,
                            &value,
                            &predicate.to_string(),
                            &rhs,
                        )
                    }
                }
            }
        }
    }
}
