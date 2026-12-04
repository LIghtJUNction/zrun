//! Parse the interactive shell's supported grammar without evaluating external shell code.
mod grammar;
use super::error;
pub(super) use grammar::{Action, ZshSyntax, incomplete, program};
use std::io;

#[derive(Debug, Clone)]
pub(super) enum Part {
    Text(String),
    Var(String, bool),
    Tilde(brush_parser::word::TildeExpr, String),
    Arithmetic(String),
    Array(String, String),
    ZshIndex(String, String, bool),
    Process(brush_parser::ast::ProcessSubstitutionKind, Program),
    Glob(char),
    Substitution {
        program: Program,
        quoted: bool,
    },
    Parameter(Box<brush_parser::word::ParameterExpr>, bool),
    Brace(Vec<Word>),
    ZshParameter {
        flags: String,
        name: String,
        quoted: bool,
    },
}
pub(super) type Word = Vec<Part>;
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Redirect {
    Input,
    Here,
    Output,
    Append,
    Error,
    AppendError,
    ErrorToOutput,
    OutputToError,
}
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Link {
    Always,
    Success,
    Failure,
}
#[derive(Debug, Clone, Default)]
pub(super) struct Command {
    pub action: Option<Box<Action>>,
    pub negated: bool,
    pub pipe_stderr: bool,
    pub words: Vec<Word>,
    pub redirects: Vec<(Redirect, Word)>,
}
pub(super) type Program = Vec<(Link, Vec<Command>)>;

pub(super) fn identifier(s: &str) -> bool {
    let mut ch = s.bytes();
    ch.next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == b'_')
        && ch.all(|c| c.is_ascii_alphanumeric() || c == b'_')
}

pub(super) fn parse_word(source: &str) -> io::Result<Word> {
    let options = brush_parser::ParserOptions::default();
    if source.contains('{')
        && let Some(braces) = brush_parser::word::parse_brace_expansions(source, &options)
            .map_err(|err| error(err.to_string()))?
    {
        return Ok(vec![Part::Brace(
            brace_words(braces)?
                .into_iter()
                .map(|word| parse_basic_word(&word))
                .collect::<io::Result<_>>()?,
        )]);
    }
    parse_basic_word(source)
}

fn parse_basic_word(source: &str) -> io::Result<Word> {
    let pieces = brush_parser::word::parse(source, &brush_parser::ParserOptions::default())
        .map_err(|err| error(format!("invalid shell word: {err}")))?;
    let mut word = Vec::new();
    lower_pieces(source, pieces, false, &mut word)?;
    Ok(word)
}

fn append_text(word: &mut Word, mut value: &str, quoted: bool, zsh_flags: bool) {
    let literal = if quoted { text } else { unquoted };
    if zsh_flags {
        while let Some(at) = value.find("${(") {
            let flags_start = at + 3;
            let Some((flags, body)) = value[flags_start..].split_once(')') else {
                break;
            };
            let Some((name, tail)) = body.split_once('}') else {
                break;
            };
            if !identifier(name) {
                break;
            }
            literal(word, &value[..at]);
            word.push(Part::ZshParameter {
                flags: flags.to_owned(),
                name: name.to_owned(),
                quoted,
            });
            value = tail;
        }
    }
    if !value.is_empty() {
        literal(word, value);
    }
}

fn brace_words(pieces: Vec<brush_parser::word::BraceExpressionOrText>) -> io::Result<Vec<String>> {
    use brush_parser::word::{BraceExpressionMember as Member, BraceExpressionOrText as Piece};
    const MAX_EXPANSIONS: usize = 4096;
    let mut words = vec![String::new()];
    for piece in pieces {
        let suffixes = match piece {
            Piece::Text(text) => vec![text],
            Piece::Expr(members) => {
                let mut expanded = Vec::new();
                for member in members {
                    let (start, end, increment, width, chars) = match member {
                        Member::Child(child) => {
                            expanded.extend(brace_words(child)?);
                            if expanded.len() > MAX_EXPANSIONS {
                                return Err(error("brace expansion limit reached"));
                            }
                            continue;
                        }
                        Member::NumberSequence {
                            start,
                            end,
                            increment,
                            zero_padded_width,
                        } => (start, end, increment, zero_padded_width.unwrap_or(0), false),
                        Member::CharSequence {
                            start,
                            end,
                            increment,
                        } => (
                            i64::from(u32::from(start)),
                            i64::from(u32::from(end)),
                            increment,
                            0,
                            true,
                        ),
                    };
                    let increment = increment.saturating_abs().max(1);
                    let direction = if start <= end { increment } else { -increment };
                    let mut at = start;
                    loop {
                        if expanded.len() == MAX_EXPANSIONS {
                            return Err(error("brace expansion limit reached"));
                        }
                        if chars {
                            if let Some(c) = u32::try_from(at).ok().and_then(char::from_u32) {
                                expanded.push(c.to_string());
                            }
                        } else {
                            expanded.push(format!("{at:0width$}"));
                        }
                        let Some(next) = at.checked_add(direction) else {
                            break;
                        };
                        if direction > 0 && next > end || direction < 0 && next < end {
                            break;
                        }
                        at = next;
                    }
                }
                expanded
            }
        };
        if words.len().saturating_mul(suffixes.len()) > MAX_EXPANSIONS {
            return Err(error("brace expansion limit reached"));
        }
        words = words
            .into_iter()
            .flat_map(|prefix| {
                suffixes
                    .iter()
                    .map(move |suffix| format!("{prefix}{suffix}"))
            })
            .collect();
    }
    Ok(words)
}

fn heredoc_word(source: &str) -> io::Result<Word> {
    let options = brush_parser::ParserOptions::default();
    let pieces = brush_parser::word::parse_heredoc(source, &options)
        .map_err(|err| error(format!("invalid here-document: {err}")))?;
    let mut word = Vec::new();
    lower_pieces(source, pieces, true, &mut word)?;
    Ok(word)
}

fn text(word: &mut Word, literal: &str) {
    if let Some(Part::Text(previous)) = word.last_mut() {
        previous.push_str(literal);
    } else {
        word.push(Part::Text(literal.to_owned()));
    }
}

fn unquoted(word: &mut Word, literal: &str) {
    let mut start = 0;
    for (index, c) in literal.char_indices() {
        if matches!(c, '*' | '?' | '[' | ']' | '#') {
            if index > start {
                text(word, &literal[start..index]);
            }
            word.push(Part::Glob(c));
            start = index + c.len_utf8();
        }
    }
    if start < literal.len() {
        text(word, &literal[start..]);
    }
}

fn lower_pieces(
    source: &str,
    pieces: Vec<brush_parser::word::WordPieceWithSource>,
    quoted: bool,
    word: &mut Word,
) -> io::Result<()> {
    use brush_parser::word::{Parameter, ParameterExpr, WordPiece::*};
    let zsh_flags = source.contains("${(")
        && std::env::var_os("ZRUN_DIALECT").is_some_and(|mode| mode == "zsh");
    let mut pieces = pieces.into_iter().peekable();
    while let Some(piece) = pieces.next() {
        match piece.piece {
            Text(mut value) => {
                if zsh_flags {
                    let mut end = piece.end_index;
                    while pieces.peek().is_some_and(|next| {
                        matches!(next.piece, Text(_)) && next.start_index == end
                    }) {
                        let next = pieces.next().expect("text piece was just peeked");
                        end = next.end_index;
                        if let Text(text) = next.piece {
                            value.push_str(&text);
                        }
                    }
                }
                append_text(word, &value, quoted, zsh_flags);
            }
            SingleQuotedText(value) => text(word, &value),
            AnsiCQuotedText(value) => text(word, &super::output::ansi_c_quote(&value)),
            DoubleQuotedSequence(inner) | GettextDoubleQuotedSequence(inner) => {
                if inner.is_empty() {
                    text(word, "");
                } else {
                    lower_pieces(source, inner, true, word)?;
                }
            }
            EscapeSequence(value) => {
                let tail = value.strip_prefix('\\').unwrap_or(&value);
                if tail != "\n" {
                    if quoted && !matches!(tail, "$" | "`" | "\\" | "\"" | "}") {
                        text(word, &value);
                    } else {
                        text(word, tail);
                    }
                }
            }
            CommandSubstitution(body) | BackquotedCommandSubstitution(body) => {
                word.push(Part::Substitution {
                    program: program(&body)?,
                    quoted,
                });
            }
            ArithmeticExpression(expr) => word.push(Part::Arithmetic(expr.value)),
            TildeExpansion(tilde) => {
                let literal = source
                    .get(piece.start_index..piece.end_index)
                    .unwrap_or("~")
                    .to_owned();
                word.push(Part::Tilde(tilde, literal));
            }
            ParameterExpansion(expr) => match expr {
                ParameterExpr::Parameter {
                    parameter,
                    indirect: false,
                } => {
                    match parameter {
                        Parameter::NamedWithAllIndices { name, concatenate } => {
                            word.push(Part::Array(
                                name,
                                if concatenate { "*" } else { "@" }.to_owned(),
                            ));
                        }
                        Parameter::NamedWithIndex { name, index } => {
                            word.push(Part::Array(name, index))
                        }
                        Parameter::Named(name) => {
                            // Zsh spells an index as $name[1] as well as ${name[1]}.
                            let next = pieces
                                .peek_mut()
                                .filter(|next| next.start_index == piece.end_index);
                            if !source
                                .get(piece.start_index..piece.end_index)
                                .is_some_and(|raw| raw.starts_with("${"))
                                && let Some(next) = next
                                && let Text(value) = &mut next.piece
                                && let Some((index, suffix)) =
                                    value.strip_prefix('[').and_then(|s| s.split_once(']'))
                                && index.parse::<i64>().is_ok()
                            {
                                word.push(Part::ZshIndex(name, index.to_owned(), quoted));
                                *value = suffix.to_owned();
                            } else {
                                word.push(Part::Var(name, quoted));
                            }
                        }
                        _ => word.push(Part::Var(parameter_key(&parameter), quoted)),
                    }
                }
                other => word.push(Part::Parameter(Box::new(other), quoted)),
            },
        }
    }
    Ok(())
}

pub(super) fn parameter_key(parameter: &brush_parser::word::Parameter) -> String {
    use brush_parser::word::Parameter;
    match parameter {
        Parameter::Named(name) => name.clone(),
        Parameter::Positional(index) => index.to_string(),
        Parameter::Special(value) => value.to_string(),
        other => other.to_string(),
    }
}

// Only the zrun control words use raw statement text. Standard shell programs
// go through the grammar, which owns compound lists and here-documents.
pub(super) fn control_statements(source: &str) -> Option<Vec<&str>> {
    let first = source.split_whitespace().next();
    if first == Some("shell") {
        return Some(vec![source]);
    }
    let tokens =
        brush_parser::uncached_tokenize_str(source, &brush_parser::TokenizerOptions::default())
            .ok()?;
    let mut statements = Vec::new();
    let mut depth: usize = 0;
    let mut start = 0;
    for token in tokens {
        match token.to_str() {
            "(" | "{" => depth += 1,
            ")" | "}" => depth = depth.saturating_sub(1),
            ";" if depth == 0 => {
                let separator = token.location();
                let statement = source.get(start..separator.start.byte_offset)?;
                if statement.split_whitespace().next() == Some("shell") {
                    break;
                }
                statements.push(statement);
                start = separator.end.byte_offset;
            }
            _ => {}
        }
    }
    statements.push(source.get(start..)?);
    statements
        .iter()
        .any(|statement| {
            matches!(
                statement.split_whitespace().next(),
                Some("shell" | "async" | "await")
            )
        })
        .then_some(statements)
}
