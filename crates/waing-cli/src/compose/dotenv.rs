//! An explicitly selected credential file is data, never a shell environment.
use super::{Exit, error};
use std::{fs::OpenOptions, io::Read, path::Path};

const MAX_BYTES: u64 = 1024 * 1024;
const INVALID: &str = "--dotenv requires exactly one valid OPENAI_API_KEY.";

pub(super) fn openai(path: &Path) -> Result<String, Exit> {
    let unreadable = || error("Cannot read --dotenv as a regular UTF-8 file.");
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path).map_err(|_| unreadable())?;
    if !file.metadata().map_err(|_| unreadable())?.is_file() {
        return Err(unreadable());
    }
    let mut text = String::new();
    file.take(MAX_BYTES + 1)
        .read_to_string(&mut text)
        .map_err(|_| unreadable())?;
    if text.len() as u64 > MAX_BYTES {
        return Err(unreadable());
    }
    parse(&text)
        .map(str::to_owned)
        .ok_or_else(|| error(INVALID))
}

fn parse(text: &str) -> Option<&str> {
    let mut found = None;
    for line in text.lines() {
        let line = line.trim();
        let line = line
            .strip_prefix("export")
            .filter(|s| s.starts_with(char::is_whitespace))
            .unwrap_or(line)
            .trim_start();
        let Some((name, raw)) = line.split_once('=') else {
            continue;
        };
        if name.trim() != "OPENAI_API_KEY" {
            continue;
        }
        if found.is_some() {
            return None;
        }
        let value = raw.split_once('#').map_or(raw, |(v, _)| v).trim();
        let key = match value.chars().next()? {
            quote @ ('\'' | '"') => value.strip_prefix(quote)?.strip_suffix(quote)?,
            _ => value,
        };
        let suffix = key.strip_prefix("sk-")?;
        if suffix.is_empty()
            || !suffix
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        {
            return None;
        }
        found = Some(key);
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn explicit_key_only() {
        assert_eq!(
            parse("OTHER=unused\r\nexport OPENAI_API_KEY = 'sk-example_1' # comment\r\n"),
            Some("sk-example_1")
        );
        assert_eq!(parse("OPENAI_API_KEY=\"sk-example\""), Some("sk-example"));
        assert!(parse("OPENAI_API_KEY=sk-example\nexport OPENAI_API_KEY=sk-duplicate").is_none());
        assert!(parse("OPENAI_API_KEY=sk-$(cmd)").is_none());
    }
}
