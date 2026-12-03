//! Parse the interactive shell's supported grammar without evaluating external shell code.
mod grammar;
use super::error;
pub(super) use grammar::{Action, incomplete, program};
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
    Default {
        name: String,
        value: Word,
        if_empty: bool,
        quoted: bool,
    },
    Trim {
        name: String,
        suffix: String,
        longest: bool,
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
    let pieces = brush_parser::word::parse(source, &brush_parser::ParserOptions::default())
        .map_err(|err| error(format!("invalid shell word: {err}")))?;
    let mut word = Vec::new();
    lower_pieces(source, pieces, false, &mut word)?;
    Ok(word)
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
    use brush_parser::word::{Parameter, ParameterExpr, ParameterTestType, WordPiece::*};
    let mut pieces = pieces.into_iter().peekable();
    while let Some(piece) = pieces.next() {
        match piece.piece {
            Text(value) => {
                if quoted {
                    text(word, &value);
                } else {
                    unquoted(word, &value);
                }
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
                ParameterExpr::UseDefaultValues {
                    parameter,
                    indirect: false,
                    test_type,
                    default_value,
                } => {
                    word.push(Part::Default {
                        name: parameter_key(&parameter),
                        value: parse_word(default_value.as_deref().unwrap_or_default())?,
                        if_empty: matches!(test_type, ParameterTestType::UnsetOrNull),
                        quoted,
                    });
                }
                ParameterExpr::RemoveSmallestSuffixPattern {
                    parameter,
                    indirect: false,
                    pattern,
                }
                | ParameterExpr::RemoveLargestSuffixPattern {
                    parameter,
                    indirect: false,
                    pattern,
                } => {
                    let raw = source
                        .get(piece.start_index..piece.end_index)
                        .unwrap_or_default();
                    word.push(Part::Trim {
                        name: parameter_key(&parameter),
                        suffix: pattern.unwrap_or_default(),
                        longest: raw.contains("%%"),
                    });
                }
                _ => return Err(error("unsupported parameter expansion")),
            },
        }
    }
    Ok(())
}

fn parameter_key(parameter: &brush_parser::word::Parameter) -> String {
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
