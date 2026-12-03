use super::error;
use std::{ffi::CString, io};

pub(super) fn matches(pattern: &str, value: &str, extended: bool) -> io::Result<bool> {
    if extended
        && let Some(base) = pattern.strip_suffix('#')
        && !base.ends_with('\\')
        && let Some((prefix, repeated)) = repetition(base)
    {
        let one_or_more = pattern.ends_with("##");
        let prefix = if one_or_more {
            let Some((prefix, repeated)) = repetition(base.strip_suffix('#').unwrap_or(base))
            else {
                return match_posix(pattern, value);
            };
            return repeated_match(prefix, repeated, value, true);
        } else {
            prefix
        };
        return repeated_match(prefix, repeated, value, false);
    }
    match_posix(pattern, value)
}

fn repetition(pattern: &str) -> Option<(&str, &str)> {
    if pattern.ends_with(']') {
        let start = pattern.rfind('[')?;
        Some(pattern.split_at(start))
    } else {
        let (at, _) = pattern.char_indices().last()?;
        Some(pattern.split_at(at))
    }
}

fn repeated_match(
    prefix: &str,
    repeated: &str,
    value: &str,
    one_or_more: bool,
) -> io::Result<bool> {
    for split in value
        .char_indices()
        .map(|(index, _)| index)
        .chain([value.len()])
    {
        if one_or_more && split == value.len() {
            continue;
        }
        if !match_posix(prefix, &value[..split])? {
            continue;
        }
        let mut suffix = value[split..].chars();
        if suffix.try_fold(true, |ok, c| {
            Ok::<_, io::Error>(ok && match_posix(repeated, c.encode_utf8(&mut [0; 4]))?)
        })? {
            return Ok(true);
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
) -> io::Result<Vec<String>> {
    use std::{fs, path::PathBuf};
    let mut output = Vec::new();
    for pattern in fields {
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

pub(super) fn trim_suffix<'a>(value: &'a str, pattern: &str, longest: bool) -> io::Result<&'a str> {
    if !has_magic(pattern) {
        let literal = unescape(pattern);
        return Ok(value.strip_suffix(&literal).unwrap_or(value));
    }
    let mut matches = value
        .char_indices()
        .map(|(index, _)| index)
        .chain(std::iter::once(value.len()));
    loop {
        let split = if longest {
            matches.next()
        } else {
            matches.next_back()
        };
        let Some(split) = split else { return Ok(value) };
        if match_posix(pattern, &value[split..])? {
            return Ok(&value[..split]);
        }
    }
}
