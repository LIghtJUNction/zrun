use super::{Command, Link, Part, Program, Redirect, Word, error, parse_word};
use ast::SourceLocation;
use brush_parser::{ParseError, Parser, ParserOptions, Token, ast};
use std::{cell::Cell, collections::BTreeMap, io};

#[derive(Debug, Clone)]
pub(in crate::native) enum Action {
    Block(Program),
    Repeat(Word, Program),
    Always(Program, Program),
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
    Array {
        name: String,
        elements: Vec<(Option<String>, Word)>,
        append: bool,
    },
    ArrayElement {
        name: String,
        index: String,
        value: Word,
        append: bool,
    },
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

#[derive(Debug)]
pub(in crate::native) struct ZshSyntax {
    pub line: usize,
    token: String,
}
impl std::fmt::Display for ZshSyntax {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "parse error near `{}'", self.token)
    }
}
impl std::error::Error for ZshSyntax {}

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
    if std::env::var_os("ZRUN_DIALECT").is_some_and(|mode| mode == "zsh")
        && let Some(program) = extended_program(source)?
    {
        return Ok(program);
    }
    match parse_standard(source) {
        Ok(program) => Ok(program),
        Err(original) => {
            if let Some(normalized) = normalize_case_substitutions(source) {
                return parse_standard(&normalized);
            }
            Err(original)
        }
    }
}

struct Source<'a> {
    text: &'a str,
    extensions: BTreeMap<usize, Action>,
}

fn lower(ast: ast::Program, source: &Source<'_>) -> io::Result<Program> {
    let mut result = Vec::new();
    for commands in ast.complete_commands {
        result.extend(list(commands, source)?);
    }
    Ok(result)
}

fn parse_standard(source: &str) -> io::Result<Program> {
    let ast = parse_ast(source).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    lower(
        ast,
        &Source {
            text: source,
            extensions: BTreeMap::new(),
        },
    )
}

fn parse_ast(source: &str) -> Result<ast::Program, ParseError> {
    Parser::new(source.as_bytes(), &ParserOptions::default()).parse_program()
}

fn extended_program(source: &str) -> io::Result<Option<Program>> {
    if !(source.contains("always") || source.contains("repeat")) {
        return Ok(None);
    }
    let options = ParserOptions::default();
    let Ok(tokens) = brush_parser::uncached_tokenize_str(source, &options.tokenizer_options())
    else {
        return Ok(None);
    };
    let mut extensions = BTreeMap::new();
    let mut standard = Vec::new();
    let mut at = 0;
    while let Some(token) = tokens.get(at) {
        let at_command_start = at == 0
            || matches!(
                tokens[at - 1].to_str(),
                ";" | "\n" | "&&" | "||" | "&" | "|" | "|&" | "{" | "(" | "then" | "else" | "do"
            );
        let extension = match token.to_str() {
            "{" if at_command_start => always_at(source, &tokens, at)?,
            "repeat" if at_command_start => repeat_at(source, &tokens, at)?,
            _ => None,
        };
        if let Some((last, action)) = extension {
            let span = token.location();
            extensions.insert(span.start.byte_offset, action);
            // A placeholder gives the existing list/pipeline parser a command at
            // the original position. Lowering resolves it by source location.
            standard.push(Token::Word(":".to_owned(), span.clone()));
            at = last + 1;
        } else {
            standard.push(token.clone());
            at += 1;
        }
    }
    if extensions.is_empty() {
        return Ok(None);
    }
    let ast = brush_parser::parse_tokens(&standard, &options)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    lower(
        ast,
        &Source {
            text: source,
            extensions,
        },
    )
    .map(Some)
}

fn always_at(source: &str, tokens: &[Token], at: usize) -> io::Result<Option<(usize, Action)>> {
    let Some(left) = closing_brace(tokens, at) else {
        return Ok(None);
    };
    if !tokens
        .get(left + 1)
        .is_some_and(|token| token.to_str() == "always")
        || !tokens
            .get(left + 2)
            .is_some_and(|token| token.to_str() == "{")
    {
        return Ok(None);
    }
    let skip = left + 2;
    let Some(right) = closing_brace(tokens, skip) else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            ParseError::ParsingAtEndOfInput,
        ));
    };
    let before = program(
        &source[tokens[at].location().start.byte_offset..tokens[left].location().end.byte_offset],
    )?;
    let after = program(
        &source
            [tokens[skip].location().start.byte_offset..tokens[right].location().end.byte_offset],
    )?;
    Ok(Some((right, Action::Always(before, after))))
}

fn repeat_at(source: &str, tokens: &[Token], at: usize) -> io::Result<Option<(usize, Action)>> {
    let Some([_, count, first, ..]) = tokens.get(at..) else {
        return Ok(None);
    };
    if !matches!(count, Token::Word(..)) {
        return Ok(None);
    }
    let count = parse_word(count.to_str())?;
    if first.to_str() == "do" {
        let start = first.location().end.byte_offset;
        for (last, token) in tokens
            .iter()
            .enumerate()
            .skip(at + 3)
            .filter(|(_, token)| token.to_str() == "done")
        {
            let end = token.location().start.byte_offset;
            if let Ok(body) = program(&source[start..end]) {
                return Ok(Some((last, Action::Repeat(count, body))));
            }
        }
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            ParseError::ParsingAtEndOfInput,
        ));
    }
    let last = if first.to_str() == "{" {
        closing_brace(tokens, at + 2)
    } else {
        tokens
            .iter()
            .enumerate()
            .skip(at + 2)
            .take_while(|(_, token)| {
                !matches!(
                    token.to_str(),
                    ";" | "\n" | "&&" | "||" | "|" | "|&" | "&" | "}" | ")"
                )
            })
            .map(|(index, _)| index)
            .last()
    };
    let Some(last) = last else {
        return Ok(None);
    };
    let body = program(
        &source[first.location().start.byte_offset..tokens[last].location().end.byte_offset],
    )?;
    Ok(Some((last, Action::Repeat(count, body))))
}

fn closing_brace(tokens: &[Token], opening: usize) -> Option<usize> {
    let mut depth = 0;
    for (index, token) in tokens.iter().enumerate().skip(opening) {
        match token.to_str() {
            "{" => depth += 1,
            "}" => {
                depth -= 1;
                if depth == 0 {
                    return Some(index);
                }
            }
            _ => {}
        }
    }
    None
}

// Brush accepts the optional opening parenthesis when parsing a case list, but
// its substitution tokenizer counts the bare arm terminator as the outer ')'.
fn normalize_case_substitutions(source: &str) -> Option<String> {
    if !(source.contains("$(") && source.contains("esac")) {
        return None;
    }
    let mut offsets = Vec::new();
    for (opening, _) in source.match_indices("$(").take(32) {
        let start = opening + 2;
        for (end, _) in source[start..].match_indices("esac").take(32) {
            let text = &source[start..start + end + 4];
            let Ok(ast) = parse_ast(text) else {
                continue;
            };
            let before = offsets.len();
            for list in ast.complete_commands {
                find_case_arms(&list, text, start, &mut offsets);
            }
            if offsets.len() != before {
                break;
            }
        }
    }
    if offsets.is_empty() {
        return None;
    }
    offsets.sort_unstable();
    offsets.dedup();
    let mut result = source.to_owned();
    for index in offsets.into_iter().rev() {
        result.insert(index, '(');
    }
    Some(result)
}

fn find_case_arms(list: &ast::CompoundList, source: &str, base: usize, offsets: &mut Vec<usize>) {
    for ast::CompoundListItem(commands, _) in &list.0 {
        for pipeline in std::iter::once(&commands.first).chain(commands.additional.iter().map(
            |pipe| match pipe {
                ast::AndOr::And(pipe) | ast::AndOr::Or(pipe) => pipe,
            },
        )) {
            for command in &pipeline.seq {
                match command {
                    ast::Command::Compound(ast::CompoundCommand::CaseClause(case), _) => {
                        for arm in &case.cases {
                            if let Some(first) =
                                arm.patterns.first().and_then(SourceLocation::location)
                            {
                                let start = first.start.byte_offset;
                                if source
                                    .get(..start)
                                    .is_some_and(|prefix| !prefix.trim_end().ends_with('('))
                                {
                                    offsets.push(base + start);
                                }
                            }
                            if let Some(body) = &arm.cmd {
                                find_case_arms(body, source, base, offsets);
                            }
                        }
                    }
                    ast::Command::Compound(ast::CompoundCommand::BraceGroup(group), _) => {
                        find_case_arms(&group.list, source, base, offsets)
                    }
                    ast::Command::Compound(ast::CompoundCommand::Subshell(group), _) => {
                        find_case_arms(&group.list, source, base, offsets)
                    }
                    _ => {}
                }
            }
        }
    }
}

fn list(list: ast::CompoundList, source: &Source<'_>) -> io::Result<Program> {
    let mut program = Vec::new();
    for ast::CompoundListItem(and_or, separator) in list.0 {
        let mut group = vec![(Link::Always, pipeline(and_or.first, source)?)];
        for next in and_or.additional {
            let (link, pipe) = match next {
                ast::AndOr::And(pipe) => (Link::Success, pipe),
                ast::AndOr::Or(pipe) => (Link::Failure, pipe),
            };
            group.push((link, pipeline(pipe, source)?));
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

fn pipeline(pipe: ast::Pipeline, source: &Source<'_>) -> io::Result<Vec<Command>> {
    if pipe.timed.is_some() {
        return Err(error("the time keyword is unsupported"));
    }
    let pipe_stderr =
        if source.text.contains("|&") && pipe.seq.len() > 1 {
            pipe.seq
                .windows(2)
                .map(|commands| {
                    let between = commands[0].location().zip(commands[1].location()).and_then(
                        |(left, right)| {
                            source
                                .text
                                .get(left.end.byte_offset..right.start.byte_offset)
                        },
                    );
                    between.is_some_and(|between| between.trim_end().ends_with("|&"))
                })
                .collect()
        } else {
            Vec::new()
        };
    let mut commands = pipe
        .seq
        .into_iter()
        .enumerate()
        .map(|(index, ast)| {
            let mut command = command(ast, source)?;
            command.pipe_stderr = pipe_stderr.get(index).copied().unwrap_or(false);
            Ok(command)
        })
        .collect::<io::Result<Vec<_>>>()?;
    if let Some(first) = commands.first_mut() {
        first.negated = pipe.bang;
    }
    Ok(commands)
}

fn command(cmd: ast::Command, source: &Source<'_>) -> io::Result<Command> {
    match cmd {
        ast::Command::Simple(cmd) => {
            if let Some(location) = cmd.word_or_name.as_ref().and_then(SourceLocation::location)
                && let Some(extension) = source.extensions.get(&location.start.byte_offset)
            {
                let mut compiled = action(extension.clone());
                for item in cmd.suffix.into_iter().flat_map(|suffix| suffix.0) {
                    if let ast::CommandPrefixOrSuffixItem::IoRedirect(redirect) = item {
                        redirection(redirect, &mut compiled.redirects, source)?;
                    } else {
                        return Err(error("unexpected argument after compound command"));
                    }
                }
                return Ok(compiled);
            }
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
                    IoRedirect(redirect) => redirection(redirect, &mut compiled.redirects, source)?,
                    Word(word) => {
                        if word.value == "}"
                            && std::env::var_os("ZRUN_DIALECT").is_some_and(|mode| mode == "zsh")
                        {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidInput,
                                ZshSyntax {
                                    line: word.location().map_or(1, |span| span.start.line),
                                    token: word.value,
                                },
                            ));
                        }
                        compiled.words.push(parse_word(&word.value)?);
                    }
                    AssignmentWord(assignment, word) => match (assignment.name, assignment.value) {
                        (ast::AssignmentName::VariableName(_), ast::AssignmentValue::Scalar(_)) => {
                            compiled.words.push(parse_word(&word.value)?)
                        }
                        (
                            ast::AssignmentName::ArrayElementName(name, index),
                            ast::AssignmentValue::Scalar(value),
                        ) if compiled.action.is_none() && compiled.words.is_empty() => {
                            compiled.action = Some(Box::new(Action::ArrayElement {
                                name,
                                index,
                                value: parse_word(&value.value)?,
                                append: assignment.append,
                            }));
                        }
                        (
                            ast::AssignmentName::VariableName(name),
                            ast::AssignmentValue::Array(items),
                        ) if compiled.action.is_none() && compiled.words.is_empty() => {
                            let elements = items
                                .into_iter()
                                .map(|(index, word)| {
                                    Ok((index.map(|index| index.value), parse_word(&word.value)?))
                                })
                                .collect::<io::Result<_>>()?;
                            compiled.action = Some(Box::new(Action::Array {
                                name,
                                elements,
                                append: assignment.append,
                            }));
                        }
                        _ => return Err(error("unsupported array assignment")),
                    },
                    ProcessSubstitution(direction, cmd) => {
                        compiled
                            .words
                            .push(vec![Part::Process(direction, list(cmd.list, source)?)]);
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
        ast::Command::Compound(body, redirects) => compound(body, redirects, source),
        ast::Command::Function(definition) => {
            let ast::FunctionBody(body, redirects) = definition.body;
            Ok(action(Action::Define(
                definition.fname.value,
                Box::new(compound(body, redirects, source)?),
            )))
        }
    }
}

fn compound(
    body: ast::CompoundCommand,
    redirects: Option<ast::RedirectList>,
    source: &Source<'_>,
) -> io::Result<Command> {
    use ast::CompoundCommand::*;
    let mut compiled = action(match body {
        BraceGroup(body) => Action::Block(list(body.list, source)?),
        Subshell(body) => Action::Subshell(list(body.list, source)?),
        ForClause(cmd) => Action::For(
            cmd.variable_name,
            cmd.values
                .map(|words| words.into_iter().map(|v| parse_word(&v.value)).collect())
                .transpose()?,
            list(cmd.body.list, source)?,
        ),
        WhileClause(ref cmd) | UntilClause(ref cmd) => Action::While {
            condition: list(cmd.0.clone(), source)?,
            body: list(cmd.1.list.clone(), source)?,
            until: matches!(body, UntilClause(_)),
        },
        IfClause(cmd) => {
            let mut arms = vec![(Some(list(cmd.condition, source)?), list(cmd.then, source)?)];
            for branch in cmd.elses.into_iter().flatten() {
                arms.push((
                    branch
                        .condition
                        .map(|commands| list(commands, source))
                        .transpose()?,
                    list(branch.body, source)?,
                ));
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
                        body: arm
                            .cmd
                            .map(|commands| list(commands, source))
                            .transpose()?
                            .unwrap_or_default(),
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
            list(cmd.body.list, source)?,
        ),
        Coprocess(_) => return Err(error("coprocess syntax is unsupported")),
    });
    for redirect in redirects.into_iter().flat_map(|redirects| redirects.0) {
        redirection(redirect, &mut compiled.redirects, source)?;
    }
    Ok(compiled)
}

fn redirection(
    spec: ast::IoRedirect,
    redirects: &mut Vec<(Redirect, Word)>,
    source: &Source<'_>,
) -> io::Result<()> {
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
                    vec![Part::Process(direction, list(cmd.list, source)?)]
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
        IoRedirect::HereDocument(fd, doc) if fd.is_none_or(|fd| fd.to_string() == "0") => {
            let body = if doc.requires_expansion {
                super::heredoc_word(&doc.doc.value)?
            } else {
                vec![Part::Text(doc.doc.value)]
            };
            redirects.push((Redirect::Here, body));
        }
        IoRedirect::HereString(fd, word) if fd.is_none_or(|fd| fd.to_string() == "0") => {
            let mut word = parse_word(&word.value)?;
            word.push(Part::Text("\n".to_owned()));
            redirects.push((Redirect::Here, word));
        }
        _ => return Err(error("unsupported here-document descriptor")),
    }
    Ok(())
}
