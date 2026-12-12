use super::error;
use std::{ffi::CString, io};

pub(super) fn matches(pattern: &str, value: &str, extended: bool) -> io::Result<bool> {
    if !extended {
        return match_posix(pattern, value);
    }
    repeated_pattern(pattern, value, 0)
}

fn repeated_pattern(pattern: &str, value: &str, depth: usize) -> io::Result<bool> {
    if depth >= 16 {
        return Err(error("extended glob repetition limit reached"));
    }
    let mut escaped = false;
    let mut bracket = false;
    let operator = pattern.char_indices().find_map(|(at, c)| {
        if escaped {
            escaped = false;
            return None;
        }
        match c {
            '\\' => escaped = true,
            '[' => bracket = true,
            ']' => bracket = false,
            '#' if !bracket && at != 0 => return Some(at),
            _ => {}
        }
        None
    });
    let Some(at) = operator else {
        return match_posix(pattern, value);
    };
    let (head, tail) = pattern.split_at(at);
    let (tail, minimum) = tail
        .strip_prefix("##")
        .map_or((&tail[1..], 0), |rest| (rest, 1));
    let atom_start = if head.ends_with(']') {
        head.rfind('[')
    } else {
        head.char_indices().last().map(|(at, _)| at)
    };
    let Some(atom_start) = atom_start else {
        return match_posix(pattern, value);
    };
    let (prefix, atom) = head.split_at(atom_start);
    for start in value.char_indices().map(|(at, _)| at).chain([value.len()]) {
        if !match_posix(prefix, &value[..start])? {
            continue;
        }
        let remaining = &value[start..];
        if minimum == 0 && repeated_pattern(tail, remaining, depth + 1)? {
            return Ok(true);
        }
        for (at, c) in remaining.char_indices() {
            if !match_posix(atom, c.encode_utf8(&mut [0; 4]))? {
                break;
            }
            if repeated_pattern(tail, &remaining[at + c.len_utf8()..], depth + 1)? {
                return Ok(true);
            }
        }
    }
    Ok(false)
}
fn match_posix(pattern: &str, value: &str) -> io::Result<bool> {
    let pattern = CString::new(pattern).map_err(|_| error("NUL in shell pattern"))?;
    let value = CString::new(value).map_err(|_| error("NUL in string to match"))?;
    // SAFETY: both inputs are valid NUL-terminated strings for the duration of the call.
    Ok(unsafe { libc::fnmatch(pattern.as_ptr(), value.as_ptr(), 0) } == 0)
}

pub(super) fn escape(literal: &str) -> String {
    let mut escaped = String::new();
    for c in literal.chars() {
        if matches!(c, '*' | '?' | '[' | ']' | '\\' | '#') {
            escaped.push('\\');
        }
        escaped.push(c);
    }
    escaped
}

pub(super) fn paths(
    cwd: &std::path::Path,
    fields: Vec<String>,
    nullglob: bool,
    nomatch: bool,
    line: usize,
) -> io::Result<Vec<String>> {
    use std::{fs, path::PathBuf};
    let mut output = Vec::new();
    for pattern in fields {
        if !has_magic(&pattern) {
            output.push(unescape(&pattern));
            continue;
        }
        let mut matches = vec![if pattern.starts_with('/') {
            "/".to_owned()
        } else {
            String::new()
        }];
        for part in pattern.split('/').filter(|part| !part.is_empty()) {
            let mut next = Vec::new();
            for prefix in &matches {
                let directory = cwd.join(prefix);
                if has_magic(part) {
                    let entries = match fs::read_dir(directory) {
                        Ok(entries) => entries,
                        Err(e)
                            if matches!(
                                e.kind(),
                                io::ErrorKind::NotFound
                                    | io::ErrorKind::NotADirectory
                                    | io::ErrorKind::PermissionDenied
                            ) =>
                        {
                            continue;
                        }
                        Err(e) => return Err(e),
                    };
                    for entry in entries.flatten() {
                        let name = entry.file_name();
                        if let Some(name) = name.to_str()
                            && (!name.starts_with('.') || part.starts_with('.'))
                            && match_posix(part, name)?
                        {
                            next.push(
                                PathBuf::from(prefix)
                                    .join(name)
                                    .to_string_lossy()
                                    .into_owned(),
                            );
                        }
                    }
                } else {
                    let name = unescape(part);
                    if fs::symlink_metadata(directory.join(&name)).is_ok() {
                        next.push(
                            PathBuf::from(prefix)
                                .join(name)
                                .to_string_lossy()
                                .into_owned(),
                        );
                    }
                }
            }
            if next.len() > 65_536 {
                return Err(error("too many pathname expansion matches"));
            }
            matches = next;
        }
        if pattern.ends_with('/') {
            matches.retain(|path| cwd.join(path).is_dir());
            for path in &mut matches {
                path.push('/');
            }
        }
        if matches.is_empty() && !nullglob {
            if nomatch {
                return Err(io::Error::other(NoMatch {
                    pattern: unescape(&pattern),
                    line,
                }));
            }
            output.push(unescape(&pattern));
        } else {
            matches.sort();
            output.extend(matches);
        }
    }
    Ok(output)
}

fn has_magic(part: &str) -> bool {
    let mut chars = part.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                chars.next();
            }
            '*' | '?' | '[' => return true,
            _ => {}
        }
    }
    false
}

fn unescape(part: &str) -> String {
    let mut result = String::new();
    let mut chars = part.chars();
    while let Some(c) = chars.next() {
        result.push(if c == '\\' {
            chars.next().unwrap_or(c)
        } else {
            c
        });
    }
    result
}

#[derive(Debug)]
pub(super) struct NoMatch {
    pub pattern: String,
    pub line: usize,
}
impl std::fmt::Display for NoMatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "zsh:{}: no matches found: {}", self.line, self.pattern)
    }
}
impl std::error::Error for NoMatch {}

pub(super) fn trim<'a>(
    value: &'a str,
    pattern: &str,
    prefix: bool,
    longest: bool,
) -> io::Result<&'a str> {
    if !has_magic(pattern) {
        let literal = unescape(pattern);
        return Ok(if prefix {
            value.strip_prefix(&literal)
        } else {
            value.strip_suffix(&literal)
        }
        .unwrap_or(value));
    }
    let mut splits = value
        .char_indices()
        .map(|(index, _)| index)
        .chain(std::iter::once(value.len()));
    loop {
        let split = if prefix == longest {
            splits.next_back()
        } else {
            splits.next()
        };
        let Some(split) = split else { return Ok(value) };
        let (left, right) = value.split_at(split);
        let (probe, remainder) = if prefix { (left, right) } else { (right, left) };
        if match_posix(pattern, probe)? {
            return Ok(remainder);
        }
    }
}

pub(super) fn replace(
    value: &str,
    pattern: &str,
    replacement: &str,
    mode: &brush_parser::word::SubstringMatchKind,
) -> io::Result<String> {
    use brush_parser::word::SubstringMatchKind::*;
    if pattern.is_empty() {
        return Ok(value.to_owned());
    }
    if !has_magic(pattern) {
        let needle = unescape(pattern);
        return Ok(match mode {
            Prefix => value
                .strip_prefix(&needle)
                .map_or_else(|| value.to_owned(), |rest| format!("{replacement}{rest}")),
            Suffix => value
                .strip_suffix(&needle)
                .map_or_else(|| value.to_owned(), |rest| format!("{rest}{replacement}")),
            FirstOccurrence => value.replacen(&needle, replacement, 1),
            Anywhere => value.replace(&needle, replacement),
        });
    }
    if value.len() > 8192 {
        return Err(error("pattern replacement input exceeds limit"));
    }
    let mut result = String::new();
    let mut start = 0;
    while start < value.len() {
        let suffix = &value[start..];
        let ends = suffix
            .char_indices()
            .filter_map(|(at, _)| (at != 0).then_some(at))
            .chain([suffix.len()]);
        let mut matched = None;
        for end in ends.rev() {
            if match_posix(pattern, &suffix[..end])? {
                matched = Some(end);
                break;
            }
            // Shorter candidates cannot reach the end of the value.
            if matches!(mode, Suffix) {
                break;
            }
        }
        if let Some(end) = matched {
            result.push_str(replacement);
            start += end;
            if !matches!(mode, Anywhere) {
                break;
            }
        } else {
            if matches!(mode, Prefix) {
                break;
            }
            let c = suffix.chars().next().expect("nonempty pattern input");
            result.push(c);
            start += c.len_utf8();
        }
    }
    result.push_str(&value[start..]);
    Ok(result)
}
