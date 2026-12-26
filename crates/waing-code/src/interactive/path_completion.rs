use super::{Editor, Last};
use std::path::{Path, PathBuf};

const DELIMITERS: [char; 5] = [' ', '\t', '"', '\'', '='];
const ATTACHMENT_LIMIT: usize = 20;

impl Editor {
    pub(super) fn complete_path(&mut self, base: &Path) {
        let cursor = self.cursor;
        let byte = self
            .value
            .char_indices()
            .nth(cursor)
            .map_or(self.value.len(), |(i, _)| i);
        let (before, after) = self.value.split_at(byte);
        let line = before.rsplit('\n').next().unwrap_or("");
        // Python keeps slash-command completion separate from workspace paths.
        // Do not probe the active directory for an unsupported command argument.
        if line.starts_with('/') {
            return;
        }
        let (prefix, marker) = match attachment_prefix(before) {
            Some(prefix) => (prefix, "@"),
            None => {
                let prefix = path_prefix(line);
                // A line-local token can be outside Python's attachment prefix.
                if prefix.starts_with('@') {
                    return;
                }
                (prefix, "")
            }
        };
        let raw = &prefix[marker.len()..];
        let unquoted = raw.strip_prefix('"');
        let query = unquoted.unwrap_or(raw);
        let matched = if marker == "@" {
            first_attachment(base, query)
        } else {
            first_match(base, query)
        };
        let Some((path, directory)) = matched else {
            return;
        };
        let quoted = unquoted.is_some() || path.contains(' ');
        let suffix = if marker == "@" && !directory { " " } else { "" };
        let replacement = if quoted {
            format!("{marker}\"{path}\"{suffix}")
        } else {
            format!("{marker}{path}{suffix}")
        };
        let start = cursor - prefix.chars().count();
        let end = cursor + usize::from(unquoted.is_some() && after.starts_with('"'));
        self.splice(start, end, &replacement);
        if quoted && directory {
            // Type the next component before the closing quote.
            self.cursor = start + replacement.chars().count() - 1;
        }
        self.sticky = None;
        self.yank = None;
        self.last = Last::Other;
    }
}

fn path_prefix(line: &str) -> &str {
    quoted_prefix(line).unwrap_or_else(|| last_token(line))
}

fn attachment_prefix(text: &str) -> Option<&str> {
    quoted_prefix(text)
        .filter(|prefix| prefix.starts_with('@'))
        .or_else(|| {
            let token = last_token(text);
            token.starts_with('@').then_some(token)
        })
}

fn last_token(text: &str) -> &str {
    text.rsplit(DELIMITERS).next().unwrap_or("")
}

fn quoted_prefix(text: &str) -> Option<&str> {
    let mut opening = None;
    for (index, _) in text.match_indices('"') {
        opening = if opening.is_some() { None } else { Some(index) };
    }
    let index = opening?;
    let start = index - usize::from(text[..index].ends_with('@'));
    (start == 0 || text[..start].ends_with(DELIMITERS)).then_some(&text[start..])
}

fn first_match(base: &Path, prefix: &str) -> Option<(String, bool)> {
    let (directory, needle) = if prefix == "~" {
        ("~/", "")
    } else {
        prefix
            .rfind('/')
            .map_or(("", prefix), |slash| prefix.split_at(slash + 1))
    };
    let location = match directory {
        "" => base.join("."),
        path if path.starts_with("~/") => std::env::home_dir()?.join(&path[2..]),
        path => base.join(path),
    };
    let needle = needle.to_lowercase();
    let ((is_file, _), label) = location
        .read_dir()
        .ok()?
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let mut label = entry.file_name().into_string().ok()?;
            let mut folded = label.to_lowercase();
            if !folded.starts_with(&needle) {
                return None;
            }
            let is_file = !entry.path().is_dir();
            if !is_file {
                label.push('/');
                folded.push('/');
            }
            Some(((is_file, folded), label))
        })
        .min_by(|a, b| a.0.cmp(&b.0))?;
    let path = format!("{directory}{label}").replace('\\', "/");
    Some((path, !is_file))
}

fn first_attachment(base: &Path, query: &str) -> Option<(String, bool)> {
    let needle = query.to_lowercase();
    let mut pending = vec![PathBuf::new()];
    let mut matches = Vec::new();
    'search: while let Some(parent) = pending.pop() {
        let Ok(entries) = base.join(&parent).join(".").read_dir() else {
            continue;
        };
        // Python's walk visits a directory's subdirectory names before its files,
        // then descends in that same directory order without following links.
        let mut directories = Vec::new();
        let mut files = Vec::new();
        for entry in entries.flatten() {
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            let kind = entry.file_type().ok();
            let link = kind.is_some_and(|kind| kind.is_symlink());
            if kind.is_some_and(|kind| kind.is_dir()) || (link && entry.path().is_dir()) {
                if name != ".git" {
                    directories.push((name, link));
                }
            } else {
                files.push(name);
            }
        }
        pending.extend(
            directories
                .iter()
                .rev()
                .filter(|(_, link)| !*link)
                .map(|(name, _)| parent.join(name)),
        );
        let entries = directories
            .into_iter()
            .map(|(name, _)| (name, true))
            .chain(files.into_iter().map(|name| (name, false)));
        for (name, directory) in entries {
            let mut path = parent.join(&name).to_string_lossy().replace('\\', "/");
            let mut label = name.to_lowercase();
            if !path.to_lowercase().contains(&needle) && !label.contains(&needle) {
                continue;
            }
            if directory {
                path.push('/');
                label.push('/');
            }
            matches.push(((!directory, label), path));
            if matches.len() == ATTACHMENT_LIMIT {
                break 'search;
            }
        }
    }
    // The reference returns immediately on its twentieth hit, before sorting.
    let capped = matches.len() == ATTACHMENT_LIMIT;
    let mut matches = matches.into_iter();
    let selected = if capped {
        matches.next()
    } else {
        matches.min_by(|a, b| a.0.cmp(&b.0))
    };
    selected.map(|((is_file, _), path)| (path, !is_file))
}
