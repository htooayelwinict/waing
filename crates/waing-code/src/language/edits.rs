//! Workspace edits a language server proposes: checked against the files
//! as they are, shown as a diff under a token, and written only when that
//! token is applied (Python language_services/workspace_edit.py).

use super::service::{convert, percent_decode, relative, resolve};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs,
    io::{Read, Write},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

/// How long a token can be used, and how many of each kind are kept.
const TTL: Duration = Duration::from_secs(600);
const KEEP: usize = 32;
/// The most bytes of files one apply may replace.
const MAX_APPLY: usize = 64 << 20;

fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
fn token(prefix: &str) -> Result<String, String> {
    let mut bytes = [0; 16];
    let read = fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut bytes));
    read.map_err(|_| "language service could not make a token")?;
    Ok(format!("{prefix}{:032x}", u128::from_be_bytes(bytes)))
}

// --------------------------------------------------------------------- diff

/// Python `str.splitlines(keepends=True)`.
fn splitlines(text: &str) -> Vec<&str> {
    let (mut out, mut start) = (vec![], 0);
    let mut chars = text.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        let end = match c {
            '\r' => match chars.peek() {
                Some(&(j, '\n')) => {
                    chars.next();
                    j + 1
                }
                _ => i + 1,
            },
            '\n' | '\x0b' | '\x0c' | '\x1c' | '\x1d' | '\x1e' | '\u{85}' | '\u{2028}' | '\u{2029}' => {
                i + c.len_utf8()
            }
            _ => continue,
        };
        out.push(&text[start..end]);
        start = end;
    }
    if start < text.len() {
        out.push(&text[start..]);
    }
    out
}

#[derive(Clone, Copy, PartialEq)]
enum Tag {
    Equal,
    Replace,
    Delete,
    Insert,
}
type Code = (Tag, usize, usize, usize, usize);

/// Python `difflib.SequenceMatcher(None, a, b)` as far as `get_opcodes`.
fn opcodes(a: &[&str], b: &[&str]) -> Vec<Code> {
    let mut b2j: HashMap<&str, Vec<usize>> = HashMap::new();
    for (j, line) in b.iter().enumerate() {
        b2j.entry(*line).or_default().push(j);
    }
    if b.len() >= 200 {
        let popular = b.len() / 100 + 1;
        b2j.retain(|_, at| at.len() <= popular);
    }
    let longest = |alo: usize, ahi: usize, blo: usize, bhi: usize| {
        let (mut i0, mut j0, mut size) = (alo, blo, 0);
        let mut run: HashMap<usize, usize> = HashMap::new();
        for i in alo..ahi {
            let mut next = HashMap::new();
            for &j in b2j.get(a[i]).map_or(&[][..], Vec::as_slice) {
                if j < blo {
                    continue;
                }
                if j >= bhi {
                    break;
                }
                let k = j.checked_sub(1).and_then(|p| run.get(&p)).copied().unwrap_or(0) + 1;
                next.insert(j, k);
                if k > size {
                    (i0, j0, size) = (i + 1 - k, j + 1 - k, k);
                }
            }
            run = next;
        }
        while i0 > alo && j0 > blo && a[i0 - 1] == b[j0 - 1] {
            (i0, j0, size) = (i0 - 1, j0 - 1, size + 1);
        }
        while i0 + size < ahi && j0 + size < bhi && a[i0 + size] == b[j0 + size] {
            size += 1;
        }
        (i0, j0, size)
    };
    let (mut queue, mut blocks) = (vec![(0, a.len(), 0, b.len())], vec![]);
    while let Some((alo, ahi, blo, bhi)) = queue.pop() {
        let (i, j, k) = longest(alo, ahi, blo, bhi);
        if k > 0 {
            blocks.push((i, j, k));
            if alo < i && blo < j {
                queue.push((alo, i, blo, j));
            }
            if i + k < ahi && j + k < bhi {
                queue.push((i + k, ahi, j + k, bhi));
            }
        }
    }
    blocks.sort_unstable();
    let (mut joined, mut last) = (vec![], (0, 0, 0));
    for (i, j, k) in blocks {
        if last.0 + last.2 == i && last.1 + last.2 == j {
            last.2 += k;
        } else {
            if last.2 > 0 {
                joined.push(last);
            }
            last = (i, j, k);
        }
    }
    if last.2 > 0 {
        joined.push(last);
    }
    joined.push((a.len(), b.len(), 0));
    let (mut codes, mut i, mut j) = (vec![], 0, 0);
    for (ai, bj, size) in joined {
        let tag = match (i < ai, j < bj) {
            (true, true) => Some(Tag::Replace),
            (true, false) => Some(Tag::Delete),
            (false, true) => Some(Tag::Insert),
            (false, false) => None,
        };
        if let Some(tag) = tag {
            codes.push((tag, i, ai, j, bj));
        }
        (i, j) = (ai + size, bj + size);
        if size > 0 {
            codes.push((Tag::Equal, ai, i, bj, j));
        }
    }
    codes
}

/// Python `get_grouped_opcodes(3)`.
fn groups(mut codes: Vec<Code>) -> Vec<Vec<Code>> {
    const N: usize = 3;
    if codes.is_empty() {
        codes.push((Tag::Equal, 0, 1, 0, 1));
    }
    if let Some((Tag::Equal, i1, i2, j1, j2)) = codes.first_mut() {
        (*i1, *j1) = ((*i1).max(i2.saturating_sub(N)), (*j1).max(j2.saturating_sub(N)));
    }
    if let Some((Tag::Equal, i1, i2, j1, j2)) = codes.last_mut() {
        (*i2, *j2) = ((*i2).min(*i1 + N), (*j2).min(*j1 + N));
    }
    let (mut out, mut group) = (vec![], vec![]);
    for (tag, mut i1, i2, mut j1, j2) in codes {
        if tag == Tag::Equal && i2 - i1 > N + N {
            group.push((tag, i1, i2.min(i1 + N), j1, j2.min(j1 + N)));
            out.push(std::mem::take(&mut group));
            (i1, j1) = (i1.max(i2.saturating_sub(N)), j1.max(j2.saturating_sub(N)));
        }
        group.push((tag, i1, i2, j1, j2));
    }
    if !(group.is_empty() || group.len() == 1 && group[0].0 == Tag::Equal) {
        out.push(group);
    }
    out
}

/// Python `difflib.unified_diff` over lines that keep their ends.
fn unified(before: &str, after: &str, name: &str) -> String {
    let (a, b) = (splitlines(before), splitlines(after));
    let span = |start: usize, stop: usize| match stop - start {
        1 => format!("{}", start + 1),
        0 => format!("{start},0"),
        length => format!("{},{length}", start + 1),
    };
    let mut out = String::new();
    for group in groups(opcodes(&a, &b)) {
        if out.is_empty() {
            out = format!("--- a/{name}\n+++ b/{name}\n");
        }
        let (first, last) = (group[0], group[group.len() - 1]);
        out += &format!("@@ -{} +{} @@\n", span(first.1, last.2), span(first.3, last.4));
        for (tag, i1, i2, j1, j2) in group {
            let mut put = |sign: char, lines: &[&str]| {
                for line in lines {
                    out.push(sign);
                    out += line;
                }
            };
            match tag {
                Tag::Equal => put(' ', &a[i1..i2]),
                Tag::Replace => {
                    put('-', &a[i1..i2]);
                    put('+', &b[j1..j2]);
                }
                Tag::Delete => put('-', &a[i1..i2]),
                Tag::Insert => put('+', &b[j1..j2]),
            }
        }
    }
    out
}

// ------------------------------------------------------------------ preview

pub(super) struct File {
    path: PathBuf,
    relative: String,
    original: String,
    target: String,
    original_hash: String,
    target_hash: String,
}

/// A checked edit waiting for its token.
pub(super) struct Preview {
    pub token: String,
    files: Vec<File>,
    diff: String,
    /// The start count of the server that proposed it.
    pub generation: u64,
    /// The document the edit was asked for.
    pub source: PathBuf,
    created: Instant,
}

/// A code action a server offered, kept so the model names it by token.
#[derive(Clone)]
pub(super) struct Action {
    pub token: String,
    pub action: Value,
    /// The path as the model gave it.
    pub path: String,
    pub generation: u64,
    created: Instant,
}

fn target(uri: Option<&Value>, workspace: &Path) -> Result<PathBuf, String> {
    const BAD: &str = "workspace edit URI must be a file URI";
    let uri = uri.and_then(Value::as_str).ok_or(BAD)?;
    let rest = uri.get(..5).filter(|s| s.eq_ignore_ascii_case("file:")).map(|_| &uri[5..]);
    let rest = rest.ok_or(BAD)?;
    let path = match rest.strip_prefix("//") {
        Some(rest) => {
            let (host, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
            if !host.is_empty() && host != "localhost" {
                return Err(BAD.into());
            }
            path
        }
        None => rest,
    };
    let path = path.split(['?', '#']).next().unwrap_or_default();
    let path = resolve(Path::new(&percent_decode(path)));
    match path.starts_with(workspace) {
        true => Ok(path),
        false => Err("workspace edit path escapes the workspace".into()),
    }
}

type Entry<'a> = (PathBuf, Option<u64>, &'a Vec<Value>);

fn entries<'a>(edit: &'a Value, workspace: &Path) -> Result<Vec<Entry<'a>>, String> {
    let map = edit.as_object().ok_or("workspace edit must be an object")?;
    let mut out = vec![];
    if let Some(changes) = map.get("changes") {
        if map.contains_key("documentChanges") {
            return Err("workspace edit cannot combine changes and documentChanges".into());
        }
        let changes = changes.as_object().ok_or("workspace edit changes must be an object")?;
        for (uri, edits) in changes {
            let edits = edits.as_array().ok_or("workspace edit changes must contain edit lists")?;
            let path = target(Some(&json!(uri)), workspace)?;
            // Two spellings of one file would each be applied to the same
            // original and the second would overwrite the first. Python
            // lets that through; here it is refused like documentChanges.
            if out.iter().any(|(seen, _, _)| *seen == path) {
                return Err("workspace edit contains a duplicate document URI".into());
            }
            out.push((path, None, edits));
        }
        return Ok(out);
    }
    let changes = map.get("documentChanges").and_then(Value::as_array);
    for entry in changes.ok_or("workspace edit requires changes or documentChanges")? {
        if !entry.is_object() {
            return Err("workspace edit documentChanges entries must be objects".into());
        }
        if matches!(entry["kind"].as_str(), Some("create" | "rename" | "delete")) {
            return Err("workspace edit resource operations are unsupported".into());
        }
        let (Some(document), Some(edits)) = (entry["textDocument"].as_object(), entry["edits"].as_array())
        else {
            return Err("workspace edit documentChanges entry is invalid".into());
        };
        let path = target(document.get("uri"), workspace)?;
        if out.iter().any(|(seen, _, _)| *seen == path) {
            return Err("workspace edit contains a duplicate document URI".into());
        }
        let version = match document.get("version") {
            None | Some(Value::Null) => None,
            Some(version) => Some(version.as_u64().ok_or("workspace edit document version is invalid")?),
        };
        out.push((path, version, edits));
    }
    Ok(out)
}

/// The byte offset of a server position in `text`.
fn offset(text: &str, position: &Value, encoding: &str) -> Result<usize, String> {
    if !position.is_object() {
        return Err("workspace edit range position must be an object".into());
    }
    let (Some(line), Some(character)) = (position["line"].as_u64(), position["character"].as_u64()) else {
        return Err("workspace edit range position is invalid".into());
    };
    let within = convert(text, line, character, encoding, "utf-8")?;
    let before: usize = text.split('\n').take(line as usize).map(|row| row.len() + 1).sum();
    Ok(before + within as usize)
}

fn prepare(
    (path, expected, edits): Entry<'_>,
    workspace: &Path,
    encoding: &str,
    version: &dyn Fn(&Path, &str) -> u64,
) -> Result<File, String> {
    if !path.is_file() {
        return Err("workspace edit target must be an existing regular file".into());
    }
    let bytes = fs::read(&path).map_err(|_| "workspace edit target must be an existing regular file")?;
    let text = String::from_utf8(bytes).map_err(|_| "language-service documents must be UTF-8")?;
    if expected.is_some_and(|expected| expected != version(&path, &text)) {
        return Err("workspace edit document version does not match the open document".into());
    }
    let mut ordered = vec![];
    for (index, edit) in edits.iter().enumerate() {
        let Some(new) = edit.get("newText").and_then(Value::as_str) else {
            return Err("workspace edit text edit is invalid".into());
        };
        let range = edit.get("range").filter(|r| r.is_object()).ok_or("workspace edit range is invalid")?;
        let end = |name: &str| {
            let at = offset(&text, range.get(name).unwrap_or(&Value::Null), encoding);
            at.map_err(|error| format!("workspace edit range is invalid: {error}"))
        };
        let (start, end) = (end("start")?, end("end")?);
        if end < start {
            return Err("workspace edit range end precedes its start".into());
        }
        ordered.push((start, end, index, new));
    }
    ordered.sort_unstable_by_key(|(start, end, index, _)| (*start, *end, *index));
    let (mut last_start, mut last_end) = (None, None);
    for (start, end, _, _) in &ordered {
        if last_end.is_some_and(|last| last > *start)
            || (last_start == Some(*start) && last_end != last_start && end != start)
        {
            return Err("workspace edit ranges overlap".into());
        }
        (last_start, last_end) = (Some(*start), Some(last_end.map_or(*end, |last: usize| last.max(*end))));
    }
    let mut changed = text.clone();
    for (start, end, _, new) in ordered.iter().rev() {
        changed.replace_range(*start..*end, new);
    }
    Ok(File {
        relative: relative(workspace, &path),
        path,
        original_hash: hash(text.as_bytes()),
        target_hash: hash(changed.as_bytes()),
        original: text,
        target: changed,
    })
}

impl Preview {
    /// Check `edit` against the files as they are. `version` gives the
    /// version the server holds of a file with this text.
    pub fn new(
        edit: &Value,
        workspace: &Path,
        encoding: &str,
        generation: u64,
        source: &Path,
        version: &dyn Fn(&Path, &str) -> u64,
    ) -> Result<Self, String> {
        let mut files = vec![];
        for entry in entries(edit, workspace)? {
            files.push(prepare(entry, workspace, encoding, version)?);
        }
        files.sort_by(|a, b| a.relative.cmp(&b.relative));
        let diff = files.iter().map(|f| unified(&f.original, &f.target, &f.relative)).collect();
        Ok(Self {
            token: token("lsp-preview-")?,
            files,
            diff,
            generation,
            source: source.to_owned(),
            created: Instant::now(),
        })
    }

    /// What the model is shown (`tool.py:445-461`).
    pub fn payload(&self) -> Value {
        let files: Vec<Value> = (self.files.iter())
            .map(|file| {
                json!({
                    "path": file.relative,
                    "originalHash": file.original_hash,
                    "targetHash": file.target_hash,
                    "originalBytes": file.original.len(),
                    "targetBytes": file.target.len(),
                })
            })
            .collect();
        json!({
            "previewToken": self.token,
            "files": files,
            "diff": self.diff,
            "serverGeneration": self.generation,
            "configGeneration": 1,
        })
    }

    /// Every file as it must still be for the edit to be written: the same
    /// place, the same bytes, writable. Nothing is changed.
    pub fn stage(&self, workspace: &Path, abort: &AtomicBool) -> Result<Vec<u32>, String> {
        const GONE: &str = "workspace edit target must remain an existing regular file";
        let (mut modes, mut total) = (vec![], 0);
        for file in &self.files {
            if abort.load(Ordering::SeqCst) {
                return Err("workspace edit apply was aborted before mutation".into());
            }
            if file.path.is_symlink() {
                return Err("workspace edit containment changed after preview (symlink)".into());
            }
            let real = file.path.canonicalize().map_err(|_| GONE)?;
            if real != file.path || !real.starts_with(workspace) {
                return Err("workspace edit containment changed after preview".into());
            }
            let mode = |path: &Path| path.metadata().map(|m| m.permissions().mode() & 0o7777);
            let parent = real.parent().map(mode).ok_or(GONE)?.map_err(|_| GONE)?;
            if !real.is_file() {
                return Err(GONE.into());
            }
            let own = mode(&real).map_err(|_| GONE)?;
            if own & 0o222 == 0 || parent & 0o222 == 0 {
                return Err("workspace edit target and parent must be writable".into());
            }
            let current = fs::read(&real).map_err(|_| GONE)?;
            if hash(&current) != file.original_hash {
                let name = &file.relative;
                return Err(format!("workspace edit target '{name}' changed since preview"));
            }
            total += current.len();
            if total > MAX_APPLY {
                return Err("workspace edit original bytes exceed the apply limit".into());
            }
            modes.push(own);
        }
        Ok(modes)
    }

    /// Write every staged file. On a failure or a cancel the files already
    /// written are put back, and the report says which could not be.
    pub fn write(&self, modes: &[u32], abort: &AtomicBool) -> Value {
        let stopped = || abort.load(Ordering::SeqCst);
        let (mut changed, mut failed) = (vec![], false);
        for (file, mode) in self.files.iter().zip(modes) {
            if file.target == file.original {
                continue;
            }
            if stopped() {
                failed = true;
                break;
            }
            if replace(&file.path, file.target.as_bytes(), *mode).is_err() {
                let now = fs::read(&file.path).map(|bytes| hash(&bytes));
                if now.ok().as_ref() != Some(&file.original_hash) {
                    changed.push((file, *mode));
                }
                failed = true;
                break;
            }
            changed.push((file, *mode));
            if stopped() {
                failed = true;
                break;
            }
        }
        let (mut restored, mut unresolved) = (vec![], vec![]);
        if failed {
            for (file, mode) in changed.iter().rev() {
                match replace(&file.path, file.original.as_bytes(), *mode) {
                    Ok(()) => restored.push(file.relative.as_str()),
                    Err(_) => unresolved.push(file.relative.as_str()),
                }
            }
        }
        let changed: Vec<&str> = changed.iter().map(|(file, _)| file.relative.as_str()).collect();
        json!({"applied": !failed, "changed": changed, "restored": restored, "unresolved": unresolved})
    }
}

/// Replace a file's bytes through a sibling so a reader sees the old file
/// or the new one, never part of one.
fn replace(path: &Path, bytes: &[u8], mode: u32) -> std::io::Result<()> {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let unique = token("").map_err(std::io::Error::other)?;
    let sibling = path.with_file_name(format!(".{name}.{unique}.tmp"));
    let written = (|| {
        let mut file = fs::OpenOptions::new().write(true).create_new(true).mode(mode).open(&sibling)?;
        file.set_permissions(fs::Permissions::from_mode(mode))?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&sibling, path)?;
        // The rename itself is kept through a power loss (atomic_file.py:33-37).
        if let Some(parent) = path.parent().and_then(|dir| fs::File::open(dir).ok()) {
            let _ = parent.sync_all();
        }
        Ok(())
    })();
    if written.is_err() {
        let _ = fs::remove_file(&sibling);
    }
    written
}

// ------------------------------------------------------------------- tokens

/// A value kept under a token for a while, the newest thirty-two of them.
pub(super) trait Kept {
    fn token(&self) -> &str;
    fn created(&self) -> Instant;
}
impl Kept for Preview {
    fn token(&self) -> &str {
        &self.token
    }
    fn created(&self) -> Instant {
        self.created
    }
}
impl Kept for Action {
    fn token(&self) -> &str {
        &self.token
    }
    fn created(&self) -> Instant {
        self.created
    }
}
impl Action {
    pub fn new(action: &Value, path: &str, generation: u64) -> Result<Self, String> {
        Ok(Self {
            token: token("lsp-action-")?,
            action: action.clone(),
            path: path.into(),
            generation,
            created: Instant::now(),
        })
    }
}
pub(super) fn keep<T: Kept>(list: &mut Vec<T>, value: T) {
    list.push(value);
    while list.len() > KEEP {
        list.remove(0);
    }
}
/// Where `token` is in `list`; an expired one is dropped. `what` names the
/// kind in the refusal.
pub(super) fn find<T: Kept>(list: &mut Vec<T>, token: &str, what: &str) -> Result<usize, String> {
    let at = list.iter().position(|kept| kept.token() == token);
    let at = at.ok_or(format!("unknown {what} token"))?;
    if list[at].created().elapsed() > TTL {
        list.remove(at);
        return Err(format!("{what} token expired"));
    }
    Ok(at)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edit(path: &Path, edits: Value) -> Value {
        json!({"changes": {format!("file://{}", path.display()): edits}})
    }
    fn span(l1: u64, c1: u64, l2: u64, c2: u64, new: &str) -> Value {
        json!({"range": {"start": {"line": l1, "character": c1}, "end": {"line": l2, "character": c2}}, "newText": new})
    }
    fn preview(edit: &Value, workspace: &Path) -> Result<Preview, String> {
        Preview::new(edit, workspace, "utf-16", 1, workspace, &|_, _| 1)
    }

    // Expected diffs were captured from Python difflib.unified_diff with
    // the same inputs.
    #[test]
    fn diffs_are_the_reference_unified_diffs() {
        assert_eq!(unified("a\nb\n", "a\nb\n", "x"), "");
        assert_eq!(
            unified("one\ntwo\nthree\n", "one\n2\nthree\n", "d/x.py"),
            "--- a/d/x.py\n+++ b/d/x.py\n@@ -1,3 +1,3 @@\n one\n-two\n+2\n three\n"
        );
        assert_eq!(unified("", "new\n", "x"), "--- a/x\n+++ b/x\n@@ -0,0 +1 @@\n+new\n");
        assert_eq!(unified("old", "", "x"), "--- a/x\n+++ b/x\n@@ -1 +0,0 @@\n-old");
        let before: String = (1..=20).map(|n| format!("l{n}\n")).collect();
        let after = before.replace("l2\n", "L2\n").replace("l18\n", "");
        assert_eq!(
            unified(&before, &after, "x"),
            "--- a/x\n+++ b/x\n@@ -1,5 +1,5 @@\n l1\n-l2\n+L2\n l3\n l4\n l5\n\
             @@ -15,6 +15,5 @@\n l15\n l16\n l17\n-l18\n l19\n l20\n"
        );
        assert_eq!(
            unified("a\r\nb\rc", "a\r\nB\rc\n", "x"),
            "--- a/x\n+++ b/x\n@@ -1,3 +1,3 @@\n a\r\n-b\r-c+B\r+c\n"
        );
    }

    #[test]
    fn an_edit_is_checked_shown_and_applied_only_as_previewed() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let (a, b) = (root.join("a.txt"), root.join("b.txt"));
        fs::write(&a, "x🌿name = 1\nname\n").unwrap();
        fs::write(&b, "name\n").unwrap();
        let both = json!({"changes": {
            format!("file://{}", a.display()): [span(0, 3, 0, 7, "title"), span(1, 0, 1, 4, "title")],
            format!("file://{}", b.display()): [span(0, 0, 0, 4, "title")],
        }});
        let made = preview(&both, &root).unwrap();
        let shown = made.payload();
        assert!(shown["previewToken"].as_str().unwrap().starts_with("lsp-preview-"));
        assert_eq!(shown["files"][0]["path"], "a.txt");
        assert_eq!(shown["files"][0]["originalBytes"], 19);
        assert_eq!(shown["files"][0]["targetBytes"], 21);
        assert_eq!(
            shown["diff"],
            "--- a/a.txt\n+++ b/a.txt\n@@ -1,2 +1,2 @@\n-x🌿name = 1\n-name\n+x🌿title = 1\n+title\n\
             --- a/b.txt\n+++ b/b.txt\n@@ -1 +1 @@\n-name\n+title\n"
        );
        // Nothing is written by a preview.
        assert_eq!(fs::read_to_string(&a).unwrap(), "x🌿name = 1\nname\n");

        let still = AtomicBool::new(false);
        let modes = made.stage(&root, &still).unwrap();
        let report = made.write(&modes, &still);
        assert_eq!(
            report,
            json!({"applied": true, "changed": ["a.txt", "b.txt"], "restored": [], "unresolved": []})
        );
        assert_eq!(fs::read_to_string(&a).unwrap(), "x🌿title = 1\ntitle\n");
        assert_eq!(fs::read_to_string(&b).unwrap(), "title\n");

        // A file changed after its preview is not written.
        let again = preview(&edit(&b, json!([span(0, 0, 0, 5, "t")])), &root).unwrap();
        fs::write(&b, "other\n").unwrap();
        assert_eq!(
            again.stage(&root, &still).unwrap_err(),
            "workspace edit target 'b.txt' changed since preview"
        );
        assert_eq!(fs::read_to_string(&b).unwrap(), "other\n");

        // A cancel before the first write leaves every file as it was.
        let made = preview(
            &json!({"changes": {
                format!("file://{}", a.display()): [span(0, 0, 0, 1, "y")],
                format!("file://{}", b.display()): [span(0, 0, 0, 5, "t")],
            }}),
            &root,
        )
        .unwrap();
        let modes = made.stage(&root, &still).unwrap();
        let report = made.write(&modes, &AtomicBool::new(true));
        assert_eq!(
            report,
            json!({"applied": false, "changed": [], "restored": [], "unresolved": []})
        );
        assert_eq!(fs::read_to_string(&a).unwrap(), "x🌿title = 1\ntitle\n");
    }

    #[test]
    fn edits_the_reference_refuses_are_refused_with_its_words() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let a = root.join("a.txt");
        fs::write(&a, "hello\n").unwrap();
        let uri = format!("file://{}", a.display());
        let refused = |edit: Value| preview(&edit, &root).err().unwrap_or_default();
        for (edit, why) in [
            (json!([]), "workspace edit must be an object"),
            (json!({}), "workspace edit requires changes or documentChanges"),
            (
                json!({"changes": {}, "documentChanges": []}),
                "workspace edit cannot combine changes and documentChanges",
            ),
            (json!({"changes": {"http://x/a": []}}), "workspace edit URI must be a file URI"),
            (
                json!({"changes": {uri.clone(): [], uri.replace("a.txt", "%61.txt"): []}}),
                "workspace edit contains a duplicate document URI",
            ),
            (json!({"changes": {"file:///etc/hosts": []}}), "workspace edit path escapes the workspace"),
            (
                json!({"documentChanges": [{"kind": "create", "uri": uri}]}),
                "workspace edit resource operations are unsupported",
            ),
            (
                json!({"documentChanges": [{"textDocument": {"uri": uri, "version": 2}, "edits": []}]}),
                "workspace edit document version does not match the open document",
            ),
            (
                json!({"documentChanges": [
                    {"textDocument": {"uri": uri, "version": null}, "edits": []},
                    {"textDocument": {"uri": uri}, "edits": []},
                ]}),
                "workspace edit contains a duplicate document URI",
            ),
            (
                edit(&root.join("none.txt"), json!([])),
                "workspace edit target must be an existing regular file",
            ),
            (edit(&a, json!([{"range": {}}])), "workspace edit text edit is invalid"),
            (
                edit(&a, json!([span(0, 9, 0, 9, "x")])),
                "workspace edit range is invalid: document position character is out of range",
            ),
            (
                edit(&a, json!([{"range": {"start": 1, "end": 1}, "newText": ""}])),
                "workspace edit range is invalid: workspace edit range position must be an object",
            ),
            (edit(&a, json!([span(0, 3, 0, 1, "x")])), "workspace edit range end precedes its start"),
            (
                edit(&a, json!([span(0, 0, 0, 3, "x"), span(0, 2, 0, 4, "y")])),
                "workspace edit ranges overlap",
            ),
        ] {
            assert_eq!(refused(edit.clone()), why, "{edit}");
        }
        // Two inserts at one place keep the server's order.
        let made = preview(&edit(&a, json!([span(0, 0, 0, 0, "A"), span(0, 0, 0, 0, "B")])), &root);
        assert!(made.unwrap().payload()["diff"].as_str().unwrap().contains("+ABhello\n"));
    }

    #[test]
    fn tokens_are_found_until_they_are_pushed_out() {
        let mut list = vec![];
        let first = Action::new(&json!({"title": "t"}), "a.txt", 1).unwrap();
        let name = first.token.clone();
        keep(&mut list, first);
        assert_eq!(find(&mut list, &name, "code-action"), Ok(0));
        assert_eq!(find(&mut list, "lsp-action-0", "code-action").unwrap_err(), "unknown code-action token");
        for _ in 0..KEEP {
            keep(&mut list, Action::new(&json!({}), "a.txt", 1).unwrap());
        }
        assert_eq!(find(&mut list, &name, "code-action").unwrap_err(), "unknown code-action token");
    }
}
