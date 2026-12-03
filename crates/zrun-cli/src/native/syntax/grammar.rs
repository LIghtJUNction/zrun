use super::{Command, Link, Part, Program, Redirect, Word, error, parse_word};
use brush_parser::{ParseError, Parser, ParserOptions, ast};
use std::{cell::Cell, io};

#[derive(Debug, Clone)]
pub(in crate::native) enum Action {
    Block(Program),
    Subshell(Program),
    Define(String, Box<Command>),
    For(String, Option<Vec<Word>>, Program),
    ArithmeticFor([Option<String>; 3], Program),
    While {
        condition: Program,
        body: Program,
        until: bool,
    },
    If(Vec<(Option<Program>, Program)>),
    Case(Word, Vec<CaseArm>),
    Test(ast::ExtendedTestExpr),
    Arithmetic(String),
    Array(String, Vec<Word>),
    Background(Program),
}

#[derive(Debug, Clone)]
pub(in crate::native) struct CaseArm {
    pub patterns: Vec<String>,
    pub body: Program,
    pub after: ast::CaseItemPostAction,
}

pub(in crate::native) fn incomplete(error: &io::Error) -> bool {
    match error
        .get_ref()
        .and_then(|cause| cause.downcast_ref::<ParseError>())
    {
        Some(ParseError::ParsingAtEndOfInput) => true,
        Some(ParseError::Tokenizing { inner, .. }) => inner.is_incomplete(),
        _ => false,
    }
}

thread_local! {
    static EXPANSION_DEPTH: Cell<usize> = const { Cell::new(0) };
}

pub(in crate::native) fn program(source: &str) -> io::Result<Program> {
    EXPANSION_DEPTH.with(|depth| {
        let level = depth.get();
        if level >= 32 {
            return Err(error("command substitution nesting limit reached"));
        }
        depth.set(level + 1);
        let result = compile_program(source);
        depth.set(level);
        result
    })
}

fn compile_program(source: &str) -> io::Result<Program> {
    Parser::new(source.as_bytes(), &ParserOptions::default())
        .parse_program()
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?
        .complete_commands
        .into_iter()
        .map(list)
        .try_fold(Vec::new(), |mut program, next| {
            program.extend(next?);
            Ok(program)
        })
}

fn list(list: ast::CompoundList) -> io::Result<Program> {
    let mut program = Vec::new();
    for ast::CompoundListItem(and_or, separator) in list.0 {
        let mut group = vec![(Link::Always, pipeline(and_or.first)?)];
        for next in and_or.additional {
            let (link, pipe) = match next {
                ast::AndOr::And(pipe) => (Link::Success, pipe),
                ast::AndOr::Or(pipe) => (Link::Failure, pipe),
            };
            group.push((link, pipeline(pipe)?));
        }
        if matches!(separator, ast::SeparatorOperator::Async) {
            program.push((Link::Always, vec![action(Action::Background(group))]));
        } else {
            program.extend(group);
        }
    }
    Ok(program)
}

fn action(action: Action) -> Command {
    Command {
        action: Some(Box::new(action)),
        ..Command::default()
    }
}

fn pipeline(pipe: ast::Pipeline) -> io::Result<Vec<Command>> {
    if pipe.timed.is_some() {
        return Err(error("the time keyword is unsupported"));
    }
    let mut commands = pipe
        .seq
        .into_iter()
        .map(command)
        .collect::<io::Result<Vec<_>>>()?;
    if let Some(first) = commands.first_mut() {
        first.negated = pipe.bang;
    }
    Ok(commands)
}

fn command(cmd: ast::Command) -> io::Result<Command> {
    match cmd {
        ast::Command::Simple(cmd) => {
            let mut compiled = Command::default();
            let prefix = cmd.prefix.into_iter().flat_map(|prefix| prefix.0);
            let suffix = cmd.suffix.into_iter().flat_map(|suffix| suffix.0);
            let name = cmd
                .word_or_name
                .into_iter()
                .map(ast::CommandPrefixOrSuffixItem::Word);
            for item in prefix.chain(name).chain(suffix) {
                use ast::CommandPrefixOrSuffixItem::{
                    AssignmentWord, IoRedirect, ProcessSubstitution, Word,
                };
                match item {
                    IoRedirect(redirect) => redirection(redirect, &mut compiled.redirects)?,
                    Word(word) => compiled.words.push(parse_word(&word.value)?),
                    AssignmentWord(assignment, word) => match assignment.value {
                        ast::AssignmentValue::Scalar(_) => {
                            compiled.words.push(parse_word(&word.value)?)
                        }
                        ast::AssignmentValue::Array(items)
                            if compiled.action.is_none()
                                && compiled.words.is_empty()
                                && !assignment.append =>
                        {
                            let name = assignment.name.base_name().to_owned();
                            let values = items
                                .into_iter()
                                .map(|(index, word)| {
                                    if index.is_some() {
                                        return Err(error(
                                            "explicit array indices are unsupported",
                                        ));
                                    }
                                    parse_word(&word.value)
                                })
                                .collect::<io::Result<_>>()?;
                            compiled.action = Some(Box::new(Action::Array(name, values)));
                        }
                        ast::AssignmentValue::Array(_) => {
                            return Err(error("unsupported array assignment"));
                        }
                    },
                    ProcessSubstitution(direction, cmd) => {
                        compiled
                            .words
                            .push(vec![Part::Process(direction, list(cmd.list)?)]);
                    }
                }
            }
            if compiled.action.is_some() && !compiled.words.is_empty() {
                return Err(error(
                    "array assignments cannot be combined with other words",
                ));
            }
            Ok(compiled)
        }
        ast::Command::Compound(body, redirects) => compound(body, redirects),
        ast::Command::Function(definition) => {
            let ast::FunctionBody(body, redirects) = definition.body;
            Ok(action(Action::Define(
                definition.fname.value,
                Box::new(compound(body, redirects)?),
            )))
        }
    }
}

fn compound(
    body: ast::CompoundCommand,
    redirects: Option<ast::RedirectList>,
) -> io::Result<Command> {
    use ast::CompoundCommand::*;
    let mut compiled = action(match body {
        BraceGroup(body) => Action::Block(list(body.list)?),
        Subshell(body) => Action::Subshell(list(body.list)?),
        ForClause(cmd) => Action::For(
            cmd.variable_name,
            cmd.values
                .map(|words| words.into_iter().map(|v| parse_word(&v.value)).collect())
                .transpose()?,
            list(cmd.body.list)?,
        ),
        WhileClause(ref cmd) | UntilClause(ref cmd) => Action::While {
            condition: list(cmd.0.clone())?,
            body: list(cmd.1.list.clone())?,
            until: matches!(body, UntilClause(_)),
        },
        IfClause(cmd) => {
            let mut arms = vec![(Some(list(cmd.condition)?), list(cmd.then)?)];
            for branch in cmd.elses.into_iter().flatten() {
                arms.push((branch.condition.map(list).transpose()?, list(branch.body)?));
            }
            Action::If(arms)
        }
        CaseClause(cmd) => {
            let arms = cmd
                .cases
                .into_iter()
                .map(|arm| {
                    Ok(CaseArm {
                        patterns: arm.patterns.into_iter().map(|word| word.value).collect(),
                        body: arm.cmd.map(list).transpose()?.unwrap_or_default(),
                        after: arm.post_action,
                    })
                })
                .collect::<io::Result<_>>()?;
            Action::Case(parse_word(&cmd.value.value)?, arms)
        }
        Arithmetic(cmd) => Action::Arithmetic(cmd.expr.value),
        ExtendedTest(cmd) => Action::Test(cmd.expr),
        ArithmeticForClause(cmd) => Action::ArithmeticFor(
            [cmd.initializer, cmd.condition, cmd.updater]
                .map(|expression| expression.map(|expr| expr.value)),
            list(cmd.body.list)?,
        ),
        Coprocess(_) => return Err(error("coprocess syntax is unsupported")),
    });
    for redirect in redirects.into_iter().flat_map(|redirects| redirects.0) {
        redirection(redirect, &mut compiled.redirects)?;
    }
    Ok(compiled)
}

fn redirection(spec: ast::IoRedirect, redirects: &mut Vec<(Redirect, Word)>) -> io::Result<()> {
    use ast::{IoFileRedirectKind as Kind, IoFileRedirectTarget as Target, IoRedirect};
    match spec {
        IoRedirect::File(fd, kind, target) => {
            let fd = fd.map(|fd| fd.to_string());
            let fd = fd.as_deref();
            let op = match (fd, &kind) {
                (None | Some("0"), Kind::Read) => Redirect::Input,
                (None | Some("1"), Kind::Write | Kind::Clobber) => Redirect::Output,
                (Some("2"), Kind::Write | Kind::Clobber) => Redirect::Error,
                (None | Some("1"), Kind::Append) => Redirect::Append,
                (Some("2"), Kind::Append) => Redirect::AppendError,
                (src, Kind::DuplicateOutput) => {
                    let dst = target.to_string();
                    let op = match (src, dst.as_str()) {
                        (Some("2"), "1") => Redirect::ErrorToOutput,
                        (None | Some("1"), "2") => Redirect::OutputToError,
                        _ => return Err(error("unsupported file descriptor duplication")),
                    };
                    redirects.push((op, Vec::new()));
                    return Ok(());
                }
                _ => return Err(error("unsupported file descriptor redirection")),
            };
            let word = match target {
                Target::Filename(word) => parse_word(&word.value)?,
                Target::ProcessSubstitution(direction, cmd) => {
                    vec![Part::Process(direction, list(cmd.list)?)]
                }
                _ => return Err(error("unsupported redirection target")),
            };
            redirects.push((op, word));
        }
        IoRedirect::OutputAndError(word, append) => {
            let op = if append {
                Redirect::Append
            } else {
                Redirect::Output
            };
            redirects.push((op, parse_word(&word.value)?));
            redirects.push((Redirect::ErrorToOutput, Vec::new()));
        }
        IoRedirect::HereDocument(None, doc) => {
            let body = if doc.requires_expansion {
                super::heredoc_word(&doc.doc.value)?
            } else {
                vec![Part::Text(doc.doc.value)]
            };
            redirects.push((Redirect::Here, body));
        }
        IoRedirect::HereString(None, word) => {
            let mut word = parse_word(&word.value)?;
            word.push(Part::Text("\n".to_owned()));
            redirects.push((Redirect::Here, word));
        }
        _ => return Err(error("unsupported here-document descriptor")),
    }
    Ok(())
}
