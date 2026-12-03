use super::{
    Cell, Part, State, SubstitutionRunner, arithmetic, error, patterns, substitution, syntax,
};
use brush_parser::word::{Parameter as Param, ParameterExpr as Expr, ParameterTestType};
use std::io;

impl State {
    pub(super) fn expanded_field(
        &self,
        fields: &mut substitution::Fields,
        value: &str,
        quoted: bool,
        split: bool,
    ) {
        if split && !quoted && !self.zsh_dialect {
            let ifs = self.value("IFS");
            fields.split(value, ifs.as_deref().unwrap_or(" \t\n"), true);
        } else if split && (quoted || self.zsh_dialect) {
            fields.literal(&patterns::escape(value));
        } else {
            fields.literal(value);
        }
    }

    fn parameter_value(
        &mut self,
        parameter: &Param,
        status: &Cell<Option<u8>>,
    ) -> io::Result<Option<String>> {
        match parameter {
            Param::NamedWithIndex { name, index } => {
                let expression = arithmetic::parse(index)?;
                let index = arithmetic::evaluate(self, &expression)?;
                Ok(self.array_element(name, &index.to_string()))
            }
            Param::NamedWithAllIndices { name, .. } => {
                Ok(self.arrays.get(name).map(|items| items.join(" ")))
            }
            parameter => {
                let key = syntax::parameter_key(parameter);
                if key == "?" {
                    return self.expanded_var(&key, status).map(Some);
                }
                Ok(self.value(&key))
            }
        }
    }

    pub(super) fn pattern(
        &mut self,
        source: &str,
        status: &Cell<Option<u8>>,
        substitute: &mut SubstitutionRunner<'_>,
    ) -> io::Result<String> {
        let mut pattern = String::new();
        for part in syntax::parse_word(source)? {
            if let Part::Glob(c) = part {
                pattern.push(c);
                continue;
            }
            let unquoted = matches!(
                part,
                Part::Var(_, false)
                    | Part::Parameter(_, false)
                    | Part::Substitution { quoted: false, .. }
            );
            let text = self.word(&vec![part], false, status, substitute)?.join(" ");
            if unquoted {
                pattern.push_str(&text);
            } else {
                pattern.push_str(&patterns::escape(&text));
            }
        }
        Ok(pattern)
    }

    pub(super) fn parameter_expression(
        &mut self,
        expr: &Expr,
        status: &Cell<Option<u8>>,
        substitute: &mut SubstitutionRunner<'_>,
    ) -> io::Result<String> {
        use Expr::*;
        let word = |shell: &mut Self,
                    source: Option<&str>,
                    substitute: &mut SubstitutionRunner<'_>|
         -> io::Result<String> {
            Ok(shell
                .word(
                    &syntax::parse_word(source.unwrap_or_default())?,
                    false,
                    status,
                    substitute,
                )?
                .join(" "))
        };
        match expr {
            UseDefaultValues {
                parameter,
                indirect: false,
                test_type,
                default_value,
            }
            | AssignDefaultValues {
                parameter,
                indirect: false,
                test_type,
                default_value,
            }
            | UseAlternativeValue {
                parameter,
                indirect: false,
                test_type,
                alternative_value: default_value,
            }
            | IndicateErrorIfNullOrUnset {
                parameter,
                indirect: false,
                test_type,
                error_message: default_value,
            } => {
                let value = self.parameter_value(parameter, status)?.filter(|value| {
                    !matches!(test_type, ParameterTestType::UnsetOrNull) || !value.is_empty()
                });
                if matches!(expr, UseAlternativeValue { .. }) {
                    return if value.is_some() {
                        word(self, default_value.as_deref(), substitute)
                    } else {
                        Ok(String::new())
                    };
                }
                if let Some(value) = value {
                    return Ok(value);
                }
                let replacement = word(self, default_value.as_deref(), substitute)?;
                if matches!(expr, AssignDefaultValues { .. }) {
                    let Param::Named(name) = parameter else {
                        return Err(error("parameter cannot be assigned"));
                    };
                    self.assign(name, replacement.clone(), false)?;
                } else if matches!(expr, IndicateErrorIfNullOrUnset { .. }) {
                    let name = syntax::parameter_key(parameter);
                    return Err(error(format!(
                        "{name}: {}",
                        if replacement.is_empty() {
                            "parameter null or not set"
                        } else {
                            &replacement
                        }
                    )));
                }
                Ok(replacement)
            }
            ParameterLength {
                parameter,
                indirect: false,
            } => {
                let length = match parameter {
                    Param::NamedWithAllIndices { name, .. } => {
                        self.arrays.get(name).map_or(0, Vec::len)
                    }
                    Param::Special(
                        brush_parser::word::SpecialParameter::AllPositionalParameters { .. },
                    ) => self.positional.len().saturating_sub(1),
                    _ => self
                        .parameter_value(parameter, status)?
                        .map_or(0, |text| text.chars().count()),
                };
                Ok(length.to_string())
            }
            Substring {
                parameter,
                indirect: false,
                offset,
                length,
            } => {
                let value = self.parameter_value(parameter, status)?.unwrap_or_default();
                let chars: Vec<_> = value.chars().collect();
                let total = chars.len() as i64;
                let start = arithmetic::evaluate(self, &arithmetic::parse(&offset.value)?)?;
                let start = if start < 0 {
                    total.saturating_add(start)
                } else {
                    start
                };
                if !(0..=total).contains(&start) {
                    return Ok(String::new());
                }
                let end = if let Some(length) = length {
                    let length = arithmetic::evaluate(self, &arithmetic::parse(&length.value)?)?;
                    if length < 0 {
                        total.saturating_add(length)
                    } else {
                        start.saturating_add(length).min(total)
                    }
                } else {
                    total
                };
                let range = chars
                    .get(start as usize..end.max(0) as usize)
                    .ok_or_else(|| error("substring expression is out of range"))?;
                Ok(range.iter().collect())
            }
            RemoveSmallestSuffixPattern {
                parameter,
                indirect: false,
                pattern,
            }
            | RemoveLargestSuffixPattern {
                parameter,
                indirect: false,
                pattern,
            }
            | RemoveSmallestPrefixPattern {
                parameter,
                indirect: false,
                pattern,
            }
            | RemoveLargestPrefixPattern {
                parameter,
                indirect: false,
                pattern,
            } => {
                let value = self.parameter_value(parameter, status)?.unwrap_or_default();
                let pattern =
                    self.pattern(pattern.as_deref().unwrap_or_default(), status, substitute)?;
                let prefix = matches!(
                    expr,
                    RemoveSmallestPrefixPattern { .. } | RemoveLargestPrefixPattern { .. }
                );
                let longest = matches!(
                    expr,
                    RemoveLargestPrefixPattern { .. } | RemoveLargestSuffixPattern { .. }
                );
                Ok(patterns::trim(&value, &pattern, prefix, longest)?.to_owned())
            }
            ReplaceSubstring {
                parameter,
                indirect: false,
                pattern,
                replacement,
                match_kind,
            } => {
                let value = self.parameter_value(parameter, status)?.unwrap_or_default();
                let pattern = self.pattern(pattern, status, substitute)?;
                let replacement = word(self, replacement.as_deref(), substitute)?;
                patterns::replace(&value, &pattern, &replacement, match_kind)
            }
            _ => Err(error("unsupported parameter expansion")),
        }
    }

    pub(super) fn zsh_parameter(&self, flags: &str, name: &str) -> io::Result<String> {
        if !self.zsh_dialect {
            return Err(error("Zsh parameter flags require ZRUN_DIALECT=zsh"));
        }
        let value = self.lookup(name);
        match flags {
            "U" => Ok(value.to_uppercase()),
            "L" => Ok(value.to_lowercase()),
            _ if flags.starts_with('j') => {
                let mut syntax = flags[1..].chars();
                let delimiter = syntax
                    .next()
                    .ok_or_else(|| error("missing Zsh join delimiter"))?;
                let separator = syntax
                    .as_str()
                    .strip_suffix(delimiter)
                    .ok_or_else(|| error("unclosed Zsh join separator"))?;
                Ok(self
                    .arrays
                    .get(name)
                    .map_or(value, |items| items.join(separator)))
            }
            _ => Err(error(format!("unsupported Zsh parameter flags: {flags}"))),
        }
    }
}
