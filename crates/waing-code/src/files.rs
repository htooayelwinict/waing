//! Confined file tools for disposable Unix workspaces. The caller supplies a
//! trusted root. All subsequent filesystem operations are descriptor-relative.
#![cfg(unix)]
use rustix::fs::{self, AtFlags, FileType, Mode, OFlags};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs::File,
    io::{Read, Seek, SeekFrom, Write},
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex, Weak},
};

mod grep;
mod grep_regex;
mod unicode;

type Result<T> = std::result::Result<T, String>;
const MAX: usize = 51200;
#[derive(Debug, PartialEq)]
pub struct Output {
    pub text: String,
    pub details: Value,
    pub image: Option<Value>,
}
fn output(text: impl Into<String>, details: Value) -> Output {
    Output {
        text: text.into(),
        details,
        image: None,
    }
}
fn err(e: impl ToString) -> String {
    e.to_string()
}
fn check(abort: &dyn Fn() -> bool) -> Result<()> {
    if abort() {
        Err("Operation aborted".into())
    } else {
        Ok(())
    }
}
const CHUNK: usize = 8192;
// Edit snapshots and ignore rules need a complete input.
// Never interpret a truncated prefix as a complete file.
// Python has no file-size ceiling here. Bound complete native snapshots
// explicitly, including the edited output. Each read still polls every 8 KiB.
const WORK_MIB: usize = 4;
const WORK_LIMIT: usize = WORK_MIB * 1024 * 1024;
fn working_file(file: &mut File, source: &str, abort: &dyn Fn() -> bool) -> Result<Vec<u8>> {
    let mut data = Vec::new();
    let mut buf = [0; CHUNK];
    loop {
        check(abort)?;
        let n = file.read(&mut buf).map_err(err)?;
        if n == 0 {
            return Ok(data);
        }
        if data.len() + n > WORK_LIMIT {
            return Err(format!("{source} exceeds {WORK_MIB} MiB working limit"));
        }
        data.extend_from_slice(&buf[..n]);
    }
}

fn read_range(file: &mut File, size: usize, abort: &dyn Fn() -> bool) -> Result<Vec<u8>> {
    let mut data = Vec::new();
    let mut buf = [0; CHUNK];
    while data.len() < size {
        check(abort)?;
        let n = CHUNK.min(size - data.len());
        file.read_exact(&mut buf[..n]).map_err(err)?;
        data.extend_from_slice(&buf[..n]);
    }
    Ok(data)
}

fn number(a: &Value, k: &str, d: usize) -> usize {
    a[k].as_f64().map_or(d, |x| x as usize)
}
fn lf(s: &str) -> String {
    s.replace("\r\n", "\n").replace('\r', "\n")
}

pub fn action(n: &str, mut p: Value, r: Option<&[&str]>) -> Value {
    let mut required = vec!["action"];
    if let Some(keys) = r {
        required.extend(keys)
    } else if let Some(obj) = p.as_object() {
        required.extend(obj.keys().map(String::as_str))
    }
    let required = json!(required);
    p["action"] = json!({"const":n});
    json!({"type":"object","properties":p,"required":required,"additionalProperties":false})
}
pub fn action_family(a: &[Value]) -> Value {
    let mut rules: HashMap<&str, Vec<&Value>> = HashMap::new();
    let mut names = vec![];
    for branch in a {
        let p = &branch["properties"];
        names.push(&p["action"]["const"]);
        if let Some(obj) = p.as_object() {
            for (k, v) in obj {
                if k != "action" {
                    let list = rules.entry(k).or_default();
                    if !list.contains(&v) {
                        list.push(v)
                    }
                }
            }
        }
    }
    let mut p = json!({"action":{"type":"string","enum":names}});
    for (k, v) in rules {
        p[k] = if v.len() == 1 {
            v[0].clone()
        } else {
            json!({"anyOf":v})
        };
    }
    json!({"type":"object","properties":p,"required":["action"],"additionalProperties":false,"oneOf":a})
}

pub fn truncate(t: &str, lines: usize, bytes: usize, tail: bool) -> Value {
    let all: Vec<_> = t.split_terminator('\n').collect();
    let mut kept = vec![];
    let mut size = 0;
    let mut by = None;
    let mut partial = false;
    let first = !tail && all.first().is_some_and(|s| s.len() > bytes);
    let content = if all.len() <= lines && t.len() <= bytes {
        kept = all.clone();
        t.to_owned()
    } else {
        for i in 0..all.len() {
            let line = all[if tail { all.len() - 1 - i } else { i }];
            if i >= lines && !first {
                by = Some("lines");
                break;
            }
            size += line.len() + usize::from(i > 0);
            if size > bytes {
                by = Some("bytes");
                if tail && i == 0 {
                    partial = true;
                    kept.push(&line[line.ceil_char_boundary(line.len() - bytes)..]);
                }
                break;
            }
            kept.push(line);
        }
        if tail {
            kept.reverse()
        }
        kept.join("\n")
    };
    json!({"content":content,"truncated":by.is_some(),"truncatedBy":by,"totalLines":all.len(),"totalBytes":t.len(),"outputLines":kept.len(),"outputBytes":content.len(),"lastLinePartial":partial,"firstLineExceedsLimit":first,"maxLines":lines,"maxBytes":bytes})
}

fn image_type(data: &[u8]) -> Option<&'static str> {
    match data {
        [137, 80, 78, 71, 13, 10, 26, 10, ..] => Some("image/png"),
        [255, 216, 255, ..] => Some("image/jpeg"),
        _ if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") => Some("image/gif"),
        _ if data.starts_with(b"RIFF") && data.get(8..12) == Some(b"WEBP") => Some("image/webp"),
        _ => None,
    }
}
fn base64(data: &[u8]) -> String {
    const TABLE: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut s = String::new();
    for c in data.chunks(3) {
        let n = u32::from_be_bytes([0, c[0], *c.get(1).unwrap_or(&0), *c.get(2).unwrap_or(&0)]);
        for i in 0..4 {
            s.push(if i > c.len() {
                '='
            } else {
                TABLE[((n >> (18 - i * 6)) & 63) as usize] as char
            })
        }
    }
    s
}
fn read_page(
    path: &str,
    a: &Value,
    mut file: File,
    abort: &dyn Fn() -> bool,
    mut first_chunk: Option<&mut dyn FnMut(usize)>,
) -> Result<Output> {
    let bytes = a.get("byte_offset").is_some() || a.get("byte_limit").is_some();
    if bytes {
        if a.get("offset").is_some() || a.get("limit").is_some() {
            return Err("Cannot combine line pagination (offset/limit) with byte pagination (byte_offset/byte_limit)".into());
        }
        if a["byte_offset"].as_f64().is_some_and(|v| v < 0.) {
            return Err("byte_offset must be non-negative".into());
        }
        if !(1..=MAX).contains(&number(a, "byte_limit", MAX)) {
            return Err(format!("byte_limit must be between 1 and {MAX}"));
        }
    }
    let n = usize::try_from(file.metadata().map_err(err)?.len()).map_err(err)?;
    let mut header = [0; 12];
    file.read_exact(&mut header[..n.min(12)]).map_err(err)?;
    file.rewind().map_err(err)?;
    if let Some(mime) = image_type(&header[..n.min(12)]) {
        if n > 5 * 1024 * 1024 {
            return Err("Image exceeds 5 MiB limit".into());
        }
        let data = read_range(&mut file, n, abort)?;
        return Ok(Output {
            text: format!("Read image file [{mime}]"),
            details: Value::Null,
            image: Some(json!({"type":"image","mime_type":mime,"data":base64(&data)})),
        });
    }
    if bytes {
        let start = number(a, "byte_offset", 0);
        if start > n {
            return Err(format!(
                "byte_offset {start} is beyond end of file ({n} bytes total)"
            ));
        }
        file.seek(SeekFrom::Start(start as u64)).map_err(err)?;
        let data = read_range(
            &mut file,
            number(a, "byte_limit", MAX).min(n - start),
            abort,
        )?;
        return Ok(render_bytes(&data, start, n));
    }
    let offset = number(a, "offset", 1).max(1);
    let start = offset - 1;
    let stop = start.saturating_add(number(a, "limit", usize::MAX));
    let mut line = 0;
    let mut prefix = String::new();
    let mut total = 0;
    let mut first_len = 0;
    let mut newlines = 0;
    let mut trailing = false;
    let mut buf = [0; 8192];
    let mut pending = 0;
    loop {
        check(abort)?;
        let count = file.read(&mut buf[pending..]).map_err(err)?;
        if count != 0 && let Some(notify) = first_chunk.take() {
            notify(count);
            check(abort)?;
        }
        let used = pending + count;
        pending = if count == 0 {
            0
        } else {
            incomplete(&buf[..used])
        };
        let decoded = String::from_utf8_lossy(&buf[..used - pending]);
        for part in decoded.split_inclusive('\n') {
            let newline = part.ends_with('\n');
            if (start..stop).contains(&line) {
                // Joining selected lines excludes the separator at the limit.
                let piece = if newline && line + 1 == stop {
                    &part[..part.len() - 1]
                } else {
                    part
                };
                if line == start {
                    first_len += part.trim_end_matches('\n').len();
                }
                total += piece.len();
                if !piece.is_empty() {
                    trailing = piece.ends_with('\n');
                    newlines += usize::from(trailing);
                }
                // Keep two extra bytes (separator and lookahead) so truncate
                // can distinguish an oversized line from an exact fit.
                if prefix.len() < MAX + 2 {
                    let take = piece.ceil_char_boundary((MAX + 2 - prefix.len()).min(piece.len()));
                    prefix.push_str(&piece[..take]);
                }
            }
            line += usize::from(newline);
        }
        if count == 0 {
            break;
        }
        buf.copy_within(used - pending..used, 0);
    }
    let n = line + 1;
    if offset > n {
        return Err(format!(
            "Offset {offset} is beyond end of file ({n} lines total)"
        ));
    }
    let end = n.min(stop);
    let mut t = truncate(&prefix, 2000, MAX, false);
    t["totalBytes"] = json!(total);
    t["totalLines"] = json!(newlines + usize::from(total > 0 && !trailing));
    let mut s = t["content"].as_str().unwrap().to_owned();
    if t["truncated"] == true {
        if t["firstLineExceedsLimit"] == true {
            let len = first_len as f64;
            let size = if len >= 1048576. {
                format!("{:.1}MB", len / 1048576.)
            } else {
                format!("{:.1}KB", len / 1024.)
            };
            s = format!(
                "[Line {offset} is {size}, exceeds 50.0KB limit. Use bash: sed -n '{offset}p' {path} | head -c 51200]"
            );
        } else {
            let last = start + number(&t, "outputLines", 0);
            let note = if t["truncatedBy"] == "bytes" {
                " (50.0KB limit)"
            } else {
                ""
            };
            s += &format!(
                "\n\n[Showing lines {offset}-{last} of {n}{note}. Use offset={} to continue.]",
                last + 1
            );
        }
        return Ok(output(s, json!({"truncation":t})));
    }
    if end < n {
        s += &format!(
            "\n\n[{} more lines in file. Use offset={} to continue.]",
            n - end,
            end + 1
        )
    }
    Ok(output(s, Value::Null))
}

const NOFOLLOW: AtFlags = AtFlags::SYMLINK_NOFOLLOW;
fn open(parent: &File, name: &str, dir: bool) -> Result<File> {
    let mut flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
    if dir {
        flags |= OFlags::DIRECTORY
    }
    let file = File::from(fs::openat(parent, name, flags, Mode::empty()).map_err(err)?);
    let m = file.metadata().map_err(err)?;
    if !(m.is_dir() || (m.is_file() && m.nlink() == 1)) {
        return Err("Unsupported file or hard link".into());
    }
    Ok(file)
}
/// A grant for a mutation identifies the resolved path, the deepest
/// existing parent and the destination as seen before the approval prompt.
#[derive(PartialEq, Eq, serde::Serialize)]
pub(crate) struct Mutation {
    relative: PathBuf,
    parent: (u64, u64),
    version: Option<FileVersion>,
}

#[derive(PartialEq, Eq, serde::Serialize)]
struct FileVersion {
    device: u64,
    inode: u64,
    length: u64,
    changed_seconds: i64,
    changed_nanos: i64,
}

struct Target {
    missing: PathBuf,
    parent: File,
    name: String,
    relative: PathBuf,
    id: Option<(i128, i128)>,
}
fn identity(parent: &File, name: &str) -> Result<Option<(i128, i128)>> {
    match fs::statat(parent, name, NOFOLLOW) {
        Ok(st) => Ok(Some((st.st_dev.into(), st.st_ino.into()))),
        Err(rustix::io::Errno::NOENT) => Ok(None),
        Err(e) => Err(err(e)),
    }
}
fn same(a: &File, b: &File) -> Result<bool> {
    let x = a.metadata().map_err(err)?;
    let y = b.metadata().map_err(err)?;
    Ok((x.dev(), x.ino()) == (y.dev(), y.ino()))
}
pub struct Files {
    root: PathBuf,
    dir: File,
}
impl Target {
    fn mutation(&self) -> Result<Mutation> {
        let parent = self.parent.metadata().map_err(err)?;
        let version = if let Some(id) = self.id {
            let file = open(&self.parent, &self.name, false)?;
            let m = file.metadata().map_err(err)?;
            if (m.dev().into(), m.ino().into()) != id || !m.is_file() {
                return Err("Path changed".into());
            }
            Some(FileVersion {
                device: m.dev(),
                inode: m.ino(),
                length: m.len(),
                changed_seconds: m.ctime(),
                changed_nanos: m.ctime_nsec(),
            })
        } else {
            None
        };
        Ok(Mutation {
            relative: self.relative.clone(),
            parent: (parent.dev(), parent.ino()),
            version,
        })
    }
}

impl Files {
    pub(crate) fn workspace_identity(&self) -> Result<[u8; 32]> {
        self.check_workspace()?;
        let directory = self.dir.metadata().map_err(err)?;
        let mut hash = Sha256::new();
        hash.update(directory.dev().to_le_bytes());
        hash.update(directory.ino().to_le_bytes());
        hash.update(self.root.as_os_str().as_encoded_bytes());
        Ok(hash.finalize().into())
    }

    pub(crate) fn check_workspace(&self) -> Result<()> {
        let current = self.root.symlink_metadata().map_err(err)?;
        let original = self.dir.metadata().map_err(err)?;
        if !current.is_dir() || (current.dev(), current.ino()) != (original.dev(), original.ino()) {
            return Err("Workspace changed".into());
        }
        Ok(())
    }

    pub(crate) fn mutation(&self, tool: &str, args: &Value) -> Result<Option<Mutation>> {
        self.check_workspace()?;
        if !matches!(tool, "write" | "edit") {
            return Ok(None);
        }
        let path = args["path"].as_str().ok_or("Missing path")?;
        self.resolve(path, false)?.mutation().map(Some)
    }

    pub fn new(root: &Path) -> Result<Self> {
        let root = root.canonicalize().map_err(err)?;
        let dir = File::from(
            fs::open(
                &root,
                OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::RDONLY | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(err)?,
        );
        Ok(Self { root, dir })
    }
    fn expand(path: &str) -> String {
        let normalized = path.replace(
            |c| {
                matches!(
                    c,
                    '\u{a0}' | '\u{2000}'..='\u{200a}' | '\u{202f}' | '\u{205f}' | '\u{3000}'
                )
            },
            " ",
        );
        normalized
            .strip_prefix('@')
            .map(str::to_owned)
            .unwrap_or(normalized)
    }
    fn resolve(&self, path: &str, create: bool) -> Result<Target> {
        self.resolve_expanded(&Self::expand(path), create)
    }

    // Inspection and execution must agree on every alternate spelling.
    fn input_target(&self, tool: &str, path: &str) -> Result<Target> {
        let mut target = self.resolve(path, false)?;
        if tool == "read"
            && target.id.is_none()
            && let Some(alt) = self.read_variant(path)?
        {
            target = alt;
        }
        Ok(target)
    }

    // Alternate spellings are actual filenames. Expanding them again would
    // immediately remove the narrow space in a macOS screenshot name.
    fn read_variant(&self, path: &str) -> Result<Option<Target>> {
        let expanded = Self::expand(path);
        let mut screenshot = String::new();
        for (i, c) in expanded.char_indices() {
            if c == ' '
                && expanded
                    .get(i + 1..i + 4)
                    .is_some_and(|s| s.eq_ignore_ascii_case("AM.") || s.eq_ignore_ascii_case("PM."))
            {
                screenshot.push('\u{202f}');
            } else {
                screenshot.push(c);
            }
        }
        let nfd = unicode::nfd(&expanded)?;
        let curly = expanded.replace('\'', "’");
        let both = nfd.replace('\'', "’");
        for spelling in [screenshot, nfd, curly, both] {
            if spelling != expanded {
                let candidate = self.resolve_expanded(&spelling, false)?;
                if candidate.id.is_some() {
                    return Ok(Some(candidate));
                }
            }
        }
        Ok(None)
    }

    // Display metadata for an in-root link only. Use the original spelling in
    // listings and never recurse into links, including aliases for directories.
    fn link_type(&self, base: &Target, name: &str) -> Option<FileType> {
        let alias = base.relative.join(name);
        let t = self.resolve_expanded(alias.to_str()?, false).ok()?;
        let st = fs::statat(&t.parent, &t.name, NOFOLLOW).ok()?;
        Some(FileType::from_raw_mode(st.st_mode))
    }

    // Expand links as data, never ask the kernel to follow one. Absolute link
    // targets are rebased only if they are inside the original trusted root.
    fn resolve_expanded(&self, path: &str, create: bool) -> Result<Target> {
        let mut todo = PathBuf::from(path);
        let mut relative = PathBuf::new();
        let mut parent = self.dir.try_clone().map_err(err)?;
        let denied = || format!("outside_workspace: {path}");
        if todo.starts_with("~") {
            return Err(denied());
        }
        let mut links = 0;
        loop {
            if todo.is_absolute() {
                todo = todo
                    .strip_prefix(&self.root)
                    .map_err(|_| denied())?
                    .to_owned();
                relative.clear();
                parent = self.dir.try_clone().map_err(err)?;
            }
            let mut components = todo.components();
            let name = components
                .next()
                .map_or(Ok("."), |c| {
                    c.as_os_str().to_str().ok_or("Invalid filename")
                })?
                .to_owned();
            todo = components.as_path().to_owned();
            if name == ".." {
                if !relative.pop() {
                    return Err(denied());
                }
                todo = relative.join(todo);
                relative.clear();
                parent = self.dir.try_clone().map_err(err)?;
                continue;
            }
            let stat = match fs::statat(&parent, &name, NOFOLLOW) {
                Ok(s) => Some(s),
                Err(rustix::io::Errno::NOENT) => None,
                Err(e) => return Err(err(e)),
            };
            if let Some(s) = stat {
                match FileType::from_raw_mode(s.st_mode) {
                    FileType::Symlink => {
                        links += 1;
                        if links > 40 {
                            return Err("Too many symbolic links".into());
                        }
                        let dest = fs::readlinkat(&parent, &name, Vec::new())
                            .map_err(err)?
                            .into_string()
                            .map_err(err)?;
                        todo = Path::new(&dest).join(todo);
                        continue;
                    }
                    FileType::Directory => (),
                    FileType::RegularFile if s.st_nlink == 1 => (),
                    _ => return Err("Unsupported file or hard link".into()),
                }
            }
            if name != "." {
                relative.push(&name)
            }
            if todo.as_os_str().is_empty() {
                return Ok(Target {
                    parent,
                    name,
                    relative,
                    missing: PathBuf::new(),
                    id: stat.map(|s| (s.st_dev.into(), s.st_ino.into())),
                });
            }
            if stat.is_none() && !create {
                if todo
                    .components()
                    .any(|c| c == std::path::Component::ParentDir)
                {
                    return Err(denied());
                }
                relative.push(&todo);
                return Ok(Target {
                    missing: todo,
                    parent,
                    name,
                    relative,
                    id: None,
                });
            }
            if stat.is_none() && create {
                match fs::mkdirat(&parent, &name, Mode::from_raw_mode(0o755)) {
                    Ok(()) | Err(rustix::io::Errno::EXIST) => (),
                    Err(e) => return Err(err(e)),
                }
            }
            parent = open(&parent, &name, true)?;
        }
    }
    pub fn execute(&self, tool: &str, a: Value, abort: impl Fn() -> bool) -> Result<Output> {
        self.execute_bound(tool, a, abort, None)
    }

    pub(crate) fn execute_bound(
        &self,
        tool: &str,
        a: Value,
        abort: impl Fn() -> bool,
        approved: Option<&Mutation>,
    ) -> Result<Output> {
        self.execute_bound_observed(tool, a, abort, approved, None)
    }

    pub(crate) fn execute_bound_observed(
        &self,
        tool: &str,
        a: Value,
        abort: impl Fn() -> bool,
        approved: Option<&Mutation>,
        first_chunk: Option<&mut dyn FnMut(usize)>,
    ) -> Result<Output> {
        check(&abort)?;
        let path = a["path"].as_str().unwrap_or(".");
        if matches!(tool, "write" | "edit") {
            if tool == "edit" && a["path"].as_str().is_none_or(str::is_empty) {
                return Err("Edit tool input is invalid. path must be a non-empty string.".into());
            }
            let write = if tool == "write" {
                let path = a["path"]
                    .as_str()
                    .filter(|p| !p.is_empty())
                    .ok_or("Missing path")?;
                let content = a["content"].as_str().ok_or("Missing content")?;
                if a.as_object().is_none_or(|obj| obj.len() != 2)
                    || path.contains('\0')
                    || path.ends_with('/')
                    || path == "@"
                    || matches!(path.rsplit('/').next(), Some("." | ".."))
                    || path.split('/').any(|part| part.len() > 255)
                {
                    return Err("Invalid write arguments".into());
                }
                // Check the entire unresolved suffix before mkdir can run.
                self.resolve(path, false)?;
                check(&abort)?;
                Some(content)
            } else {
                None
            };
            let initial = self.resolve(path, write.is_some() && approved.is_none())?;
            let key = self.root.join(&initial.relative);
            let lock = mutation_lock(key.clone());
            let _guard = lock.lock().map_err(err)?;
            check(&abort)?;
            let mut target = self.resolve(path, false)?;
            if target.relative != initial.relative || !same(&target.parent, &initial.parent)? {
                return Err("Path changed".into());
            }
            if let Some(expected) = approved {
                self.check_workspace()?;
                if &target.mutation()? != expected {
                    return Err("Write target changed after approval".into());
                }
                // Create only the approved missing suffix. Never adopt a
                // directory (or redirect) that appeared after the check.
                if write.is_some() {
                    for part in target.missing.components() {
                        check(&abort)?;
                        fs::mkdirat(&target.parent, &target.name, Mode::from_raw_mode(0o755))
                            .map_err(err)?;
                        target.parent = open(&target.parent, &target.name, true)?;
                        target.name = part
                            .as_os_str()
                            .to_str()
                            .ok_or("Invalid filename")?
                            .to_owned();
                    }
                }
            }
            let mut details = json!({"path":key});
            let mut snapshot = None;
            let (content, message) = if tool == "edit" {
                if target.id.is_none() {
                    return Err(format!("File not found: {path}"));
                }
                let mut source = open(&target.parent, &target.name, false)?;
                let m = source.metadata().map_err(err)?;
                if Some((m.dev().into(), m.ino().into())) != target.id {
                    return Err("Path changed".into());
                }
                let raw = working_file(&mut source, "Edit input", &abort)?;
                let (_, raw) = snapshot.insert((source, raw));
                check(&abort)?;
                apply(
                    path,
                    std::str::from_utf8(raw).map_err(err)?,
                    &a,
                    &mut details,
                    &abort,
                )?
            } else {
                let s = write.ok_or("Missing content")?;
                details["bytes_written"] = json!(s.len());
                (
                    s.to_owned(),
                    format!("Successfully wrote {} bytes to {path}", s.chars().count()),
                )
            };
            self.replace(
                path,
                &target,
                content.as_bytes(),
                snapshot,
                &abort,
                approved,
            )?;
            details["total_bytes"] = json!(content.len());
            details["content_sha256"] = json!(format!("{:x}", Sha256::digest(content.as_bytes())));
            details["line_count"] = json!(content.split_terminator('\n').count());
            details["final_newline"] = json!(content.ends_with(['\n', '\r']));
            return Ok(output(message, details));
        }
        let target = self.input_target(tool, path)?;
        let absolute = self.root.join(&target.relative);
        if target.id.is_none() {
            let kind = if tool == "read" { "File" } else { "Path" };
            return Err(format!("{kind} not found: {}", absolute.display()));
        }
        check(&abort)?;
        if tool == "read" {
            let file = open(&target.parent, &target.name, false)?;
            check(&abort)?;
            let result = read_page(path, &a, file, &abort, first_chunk);
            check(&abort)?;
            return result;
        }
        search(tool, &a, &target, &absolute, &abort, &|name| {
            self.link_type(&target, name)
        })
    }
    /// Visit every file whose content this read or grep call could return,
    /// resolved exactly as `execute` resolves it. The guard conservatively
    /// includes files outside the glob and covers every searchable size.
    /// Ok(false) when no readable path resolves.
    /// Ok(true) as soon as `visit` returns true.
    pub fn sources(
        &self,
        tool: &str,
        a: &Value,
        abort: &dyn Fn() -> bool,
        visit: &mut dyn FnMut(&mut File) -> Result<bool>,
    ) -> Result<bool> {
        if !matches!(tool, "read" | "grep") {
            return Ok(false);
        }
        let path = a["path"].as_str().unwrap_or(".");
        let Ok(target) = self.input_target(tool, path) else {
            return Ok(false);
        };
        if target.id.is_none() {
            return Ok(false);
        }
        let Ok(mut root) = open(&target.parent, &target.name, false) else {
            return Ok(false);
        };
        if !root.metadata().map_err(err)?.is_dir() {
            return visit(&mut root);
        }
        if tool == "read" {
            return Ok(false);
        }
        let mut paths = vec![];
        walk(&root, "", &mut vec![], &mut paths, abort, &|name| {
            self.link_type(&target, name)
        })?;
        'files: for path in paths {
            check(abort)?;
            let mut dir = root.try_clone().map_err(err)?;
            let mut parts = path.split('/').peekable();
            while let Some(p) = parts.next() {
                let Ok(f) = open(&dir, p, parts.peek().is_some()) else {
                    continue 'files;
                };
                dir = f
            }
            if visit(&mut dir)? {
                return Ok(true);
            }
        }
        Ok(false)
    }
    fn replace(
        &self,
        path: &str,
        t: &Target,
        data: &[u8],
        mut snapshot: Option<(File, Vec<u8>)>,
        abort: &dyn Fn() -> bool,
        approved: Option<&Mutation>,
    ) -> Result<()> {
        let mode = if t.id.is_some() {
            let file = open(&t.parent, &t.name, false)?;
            let m = file.metadata().map_err(err)?;
            if !m.is_file() {
                return Err("Not a regular file".into());
            }
            Some(m.permissions().mode() & 0o777)
        } else {
            None
        };
        let name = format!(
            ".waing-{:032x}.tmp",
            std::hash::BuildHasher::hash_one(&std::hash::RandomState::new(), path)
        );
        let fd = fs::openat(
            &t.parent,
            &name,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::from_raw_mode(0o600),
        )
        .map_err(err)?;
        let mut file = File::from(fd);
        let result = (|| {
            for chunk in data.chunks(CHUNK) {
                check(abort)?;
                file.write_all(chunk).map_err(err)?;
            }
            if let Some(mode) = mode {
                file.set_permissions(std::fs::Permissions::from_mode(mode))
                    .map_err(err)?;
            }
            file.sync_all().map_err(err)?;
            check(abort)?;
            if let Some((source, original)) = snapshot.as_mut() {
                source.rewind().map_err(err)?;
                let mut buf = [0; 8192];
                for chunk in original.chunks(buf.len()) {
                    check(abort)?;
                    source.read_exact(&mut buf[..chunk.len()]).map_err(err)?;
                    if &buf[..chunk.len()] != chunk {
                        return Err("File changed".into());
                    }
                }
                check(abort)?;
                if source.read(&mut buf).map_err(err)? != 0 {
                    return Err("File changed".into());
                }
            }
            let current = self.resolve(path, false)?;
            if let Some(expected) = approved {
                self.check_workspace()?;
                if current.relative != expected.relative
                    || current.mutation()?.version != expected.version
                {
                    return Err("Write target changed after approval".into());
                }
            }
            let m = file.metadata().map_err(err)?;
            if !same(&current.parent, &t.parent)?
                || current.name != t.name
                || current.id != t.id
                || m.nlink() != 1
                || identity(&t.parent, &name)? != Some((m.dev().into(), m.ino().into()))
            {
                return Err("Path changed".into());
            }
            check(abort)?;
            fs::renameat(&t.parent, &name, &t.parent, &t.name).map_err(err)
        })();
        if result.is_err() {
            let _ = fs::unlinkat(&t.parent, &name, AtFlags::empty());
        }
        result?;
        t.parent
            .sync_all()
            .map_err(|e| format!("Replacement published, directory sync failed: {e}"))
    }
}
fn mutation_lock(key: PathBuf) -> Arc<Mutex<()>> {
    static LOCKS: LazyLock<Mutex<HashMap<PathBuf, Weak<Mutex<()>>>>> =
        LazyLock::new(Default::default);
    let mut locks = LOCKS.lock().unwrap_or_else(|e| e.into_inner());
    locks.retain(|_, v| v.strong_count() > 0);
    if let Some(lock) = locks.get(&key).and_then(Weak::upgrade) {
        return lock;
    }
    let lock = Arc::new(Mutex::new(()));
    locks.insert(key, Arc::downgrade(&lock));
    lock
}

fn fuzzy(s: &str) -> Result<String> {
    let normalized = unicode::nfkc(s)?;
    let mut trimmed = String::with_capacity(normalized.len());
    for line in normalized.split_inclusive('\n') {
        trimmed.push_str(
            line.trim_end_matches(|c: char| {
                c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
            }),
        );
        if line.ends_with('\n') {
            trimmed.push('\n')
        }
    }
    Ok(trimmed)
}
fn apply(
    path: &str,
    raw: &str,
    a: &Value,
    details: &mut Value,
    abort: &dyn Fn() -> bool,
) -> Result<(String, String)> {
    let edits = a["edits"]
        .as_array()
        .filter(|x| !x.is_empty())
        .ok_or("Edit tool input is invalid. edits must contain at least one replacement.")?;
    let count = edits.len();
    let mut pairs = vec![];
    for (i, e) in edits.iter().enumerate() {
        check(abort)?;
        if !e.is_object() {
            return Err(format!(
                "Edit tool input is invalid. edits[{i}] must be an object."
            ));
        }
        let (Some(old), Some(new)) = (e["oldText"].as_str(), e["newText"].as_str()) else {
            return Err(format!(
                "Edit tool input is invalid. edits[{i}] must contain oldText and newText strings."
            ));
        };
        if old.is_empty() {
            let prefix = if count == 1 {
                String::new()
            } else {
                format!("edits[{i}].")
            };
            return Err(format!("{prefix}oldText must not be empty in {path}."));
        }
        let old = lf(old);
        pairs.push((fuzzy(&old)?, old, lf(new)));
    }
    // Python text-mode reads perform universal newline translation before editing.
    let bom = if raw.starts_with('\u{feff}') {
        "\u{feff}"
    } else {
        ""
    };
    let source = lf(&raw[bom.len()..]);
    let normalized = fuzzy(&source)?;
    let use_fuzzy = pairs
        .iter()
        .any(|(key, old, _)| !source.contains(old) && !key.is_empty() && normalized.contains(key));
    // A batch uses one coordinate system. Never use a normalized offset
    // to replace bytes in the original text.
    let base = if use_fuzzy { &normalized } else { &source };
    let mut spans = vec![];
    for (i, (key, old, new)) in pairs.into_iter().enumerate() {
        check(abort)?;
        let needle = if use_fuzzy && !base.contains(&old) {
            &key
        } else {
            &old
        };
        let Some(start) = base.find(needle).filter(|_| !needle.is_empty()) else {
            return Err(if count == 1 {
                format!(
                    "Could not find the exact text in {path}. The old text must match exactly including all whitespace and newlines."
                )
            } else {
                format!(
                    "Could not find edits[{i}] in {path}. The oldText must match exactly including all whitespace and newlines."
                )
            });
        };
        // NFKC can both add matches (full-width A) and hide them (A
        // composed with a combining ring). Either ambiguity must veto the edit.
        let exact = source.matches(&old).count();
        let n = if key.is_empty() {
            exact
        } else {
            exact.max(normalized.matches(&key).count())
        };
        if n > 1 {
            return Err(if count == 1 {
                format!(
                    "Found {n} occurrences of the text in {path}. The text must be unique. Please provide more context to make it unique."
                )
            } else {
                format!(
                    "Found {n} occurrences of edits[{i}] in {path}. Each oldText must be unique. Please provide more context to make it unique."
                )
            });
        }
        spans.push((start, start + needle.len(), i, new));
    }
    spans.sort_by_key(|s| s.0);
    for w in spans.windows(2) {
        if w[0].1 > w[1].0 {
            return Err(format!(
                "edits[{}] and edits[{}] overlap in {path}. Merge them into one edit or target disjoint regions.",
                w[0].2, w[1].2
            ));
        }
    }
    let mut out = base.clone();
    for (start, end, _, new) in spans.into_iter().rev() {
        check(abort)?;
        if out.len() - (end - start) + new.len() > WORK_LIMIT {
            return Err(format!("Edit exceeds {WORK_MIB} MiB working limit"));
        }
        out.replace_range(start..end, &new)
    }
    if &out == base {
        return Err(if count == 1 {
            format!(
                "No changes made to {path}. The replacement produced identical content. This might indicate an issue with special characters or the text not existing as expected."
            )
        } else {
            format!("No changes made to {path}. The replacements produced identical content.")
        });
    }
    render_diff(path, base, &out, details, abort)?;
    Ok((
        format!("{bom}{out}"),
        format!("Successfully replaced {count} block(s) in {path}."),
    ))
}

// Split around the longest common contiguous blocks, preferring the first
// match on each side as in SequenceMatcher. Each tuple is an equal run.
fn blocks(a: &[&str], b: &[&str], abort: &dyn Fn() -> bool) -> Result<Vec<(usize, usize, usize)>> {
    let mut pos: HashMap<&str, Vec<usize>> = HashMap::new();
    for (j, line) in b.iter().enumerate() {
        pos.entry(line).or_default().push(j)
    }
    if b.len() >= 200 {
        pos.retain(|_, v| v.len() <= b.len() / 100 + 1)
    }
    let mut work = vec![(0, a.len(), 0, b.len())];
    let mut result = vec![];
    while let Some((x, u, y, v)) = work.pop() {
        let (mut left, mut right, mut n) = (x, y, 0);
        let mut prev = HashMap::new();
        for (i, line) in a.iter().enumerate().take(u).skip(x) {
            check(abort)?;
            let mut next = HashMap::new();
            if let Some(indices) = pos.get(line) {
                for &j in indices {
                    if j < y {
                        continue;
                    }
                    if j >= v {
                        break;
                    }
                    let len = prev.get(&j).copied().unwrap_or(0) + 1;
                    next.insert(j + 1, len);
                    if len > n {
                        left = i + 1 - len;
                        right = j + 1 - len;
                        n = len
                    }
                }
            }
            prev = next;
        }
        while left > x && right > y && a[left - 1] == b[right - 1] {
            left -= 1;
            right -= 1;
            n += 1
        }
        while left + n < u && right + n < v && a[left + n] == b[right + n] {
            n += 1
        }
        if n == 0 {
            continue;
        }
        result.push((left, right, n));
        if x < left && y < right {
            work.push((x, left, y, right))
        }
        if left + n < u && right + n < v {
            work.push((left + n, u, right + n, v))
        }
    }
    result.sort();
    result.push((a.len(), b.len(), 0));
    Ok(result)
}
fn range(start: usize, len: usize) -> String {
    match len {
        0 => format!("{start},0"),
        1 => (start + 1).to_string(),
        _ => format!("{},{len}", start + 1),
    }
}
fn render_diff(
    path: &str,
    old: &str,
    new: &str,
    d: &mut Value,
    abort: &dyn Fn() -> bool,
) -> Result<()> {
    let a: Vec<_> = old.split('\n').collect();
    let b: Vec<_> = new.split('\n').collect();
    let width = a.len().max(b.len()).to_string().len();
    let mut lines = vec![];
    let (mut x, mut y) = (0, 0);
    for (i, j, n) in blocks(&a, &b, abort)? {
        check(abort)?;
        if (x, y) != (i, j) && d.get("first_changed_line").is_none() {
            d["first_changed_line"] = json!(y + 1)
        }
        for (k, line) in a.iter().enumerate().take(i).skip(x) {
            lines.push(format!("-{:width$} {}", k + 1, line))
        }
        for (k, line) in b.iter().enumerate().take(j).skip(y) {
            lines.push(format!("+{:width$} {}", k + 1, line))
        }
        for k in 0..n {
            if n > 8 && k >= 4 && k < n - 4 {
                if k == 4 {
                    lines.push(format!(" {:width$} ...", ""))
                }
                continue;
            }
            lines.push(format!(" {:width$} {}", i + k + 1, a[i + k]))
        }
        x = i + n;
        y = j + n;
    }
    d["diff"] = json!(lines.join("\n"));
    let a: Vec<_> = old.split_inclusive('\n').collect();
    let b: Vec<_> = new.split_inclusive('\n').collect();
    let mut patch = format!("--- {path}\n+++ {path}\n");
    let (mut x, mut y, mut start, mut other) = (0usize, 0usize, 0, 0);
    let mut body = String::new();
    for (i, j, n) in blocks(&a, &b, abort)? {
        check(abort)?;
        if n == 0 && x == i && y == j && body.is_empty() {
            break;
        }
        if body.is_empty() {
            start = x.saturating_sub(4usize);
            other = y.saturating_sub(4usize);
            for s in &a[start..x] {
                body += &format!(" {s}")
            }
        }
        for s in &a[x..i] {
            body += &format!("-{s}")
        }
        for s in &b[y..j] {
            body += &format!("+{s}")
        }
        if i != 0 || j != 0 {
            let keep = if n > 8 || i + n == a.len() && j + n == b.len() {
                n.min(4)
            } else {
                n
            };
            for s in &a[i..i + keep] {
                body += &format!(" {s}")
            }
            if n > 8 || n == 0 || keep < n {
                patch += &format!(
                    "@@ -{} +{} @@\n{body}",
                    range(start, i + keep - start),
                    range(other, j + keep - other)
                );
                body.clear();
            }
        }
        x = i + n;
        y = j + n;
    }
    d["patch"] = json!(patch);
    Ok(())
}

fn wildcard(pattern: &str, text: &str) -> bool {
    let p: Vec<_> = pattern.chars().collect();
    let s: Vec<_> = text.chars().collect();
    let (mut i, mut j, mut star, mut retry) = (0, 0, None, 0);
    while j < s.len() {
        if p.get(i) == Some(&'*') {
            i += 1;
            star = Some(i);
            retry = j;
            continue;
        }
        if p.get(i) == Some(&'[') {
            let invert = p.get(i + 1) == Some(&'!');
            let start = i + 1 + usize::from(invert);
            let mut k = start + usize::from(p.get(start) == Some(&']'));
            while k < p.len() && p[k] != ']' {
                k += 1
            }
            if k < p.len() {
                let mut matched = false;
                let mut z = start;
                while z < k {
                    if z + 2 < k && p[z + 1] == '-' {
                        matched |= (p[z]..=p[z + 2]).contains(&s[j]);
                        z += 3
                    } else {
                        matched |= p[z] == s[j];
                        z += 1
                    }
                }
                if matched != invert {
                    i = k + 1;
                    j += 1;
                    continue;
                }
                if let Some(last) = star {
                    retry += 1;
                    j = retry;
                    i = last;
                    continue;
                }
                return false;
            }
        }
        if p.get(i) == Some(&'?') || p.get(i) == Some(&s[j]) {
            i += 1;
            j += 1;
            continue;
        }
        if let Some(k) = star {
            retry += 1;
            j = retry;
            i = k
        } else {
            return false;
        }
    }
    p[i..].iter().all(|&c| c == '*')
}
fn matches_glob(pattern: &str, path: &str) -> bool {
    let p = pattern.replace('\\', "/");
    if !p.contains('/') {
        return wildcard(&p, path.rsplit('/').next().unwrap());
    }
    wildcard(&p, path)
        || if let Some(short) = p.strip_prefix("**/") {
            wildcard(short, path)
        } else {
            wildcard(&format!("**/{p}"), path)
        }
}
struct Rule {
    prefix: String,
    pattern: String,
    negate: bool,
    dir: bool,
}
fn entries(dir: &File, abort: &dyn Fn() -> bool) -> Result<Vec<(String, FileType)>> {
    let mut list = vec![];
    for e in fs::Dir::read_from(dir).map_err(err)? {
        check(abort)?;
        let e = e.map_err(err)?;
        let name = e.file_name().to_str().map_err(err)?;
        if !matches!(name, "." | "..") {
            let stat = fs::statat(dir, name, NOFOLLOW).map_err(err)?;
            list.push((name.to_owned(), FileType::from_raw_mode(stat.st_mode)))
        }
    }
    list.sort_by_key(|(s, _)| s.to_lowercase());
    Ok(list)
}
fn walk(
    dir: &File,
    prefix: &str,
    rules: &mut Vec<Rule>,
    files: &mut Vec<String>,
    abort: &dyn Fn() -> bool,
    link_type: &dyn Fn(&str) -> Option<FileType>,
) -> Result<()> {
    let previous = rules.len();
    if let Ok(mut f) = open(dir, ".gitignore", false) {
        let bytes = working_file(&mut f, ".gitignore", abort)?;
        for line in String::from_utf8_lossy(&bytes).lines().map(str::trim) {
            check(abort)?;
            if line.starts_with('#') {
                continue;
            }
            let pattern = line.strip_prefix('!').unwrap_or(line).trim_matches('/');
            if !pattern.is_empty() {
                rules.push(Rule {
                    prefix: prefix.into(),
                    pattern: pattern.into(),
                    negate: line.starts_with('!'),
                    dir: line.ends_with('/'),
                })
            }
        }
    }
    for (name, kind) in entries(dir, abort)? {
        check(abort)?;
        let path = format!("{prefix}{name}");
        let folder = kind == FileType::Directory;
        if folder && matches!(name.as_str(), ".git" | "node_modules") {
            continue;
        }
        if rules
            .iter()
            .rev()
            .find(|r| (!r.dir || folder) && matches_glob(&r.pattern, &path[r.prefix.len()..]))
            .is_some_and(|r| !r.negate)
        {
            continue;
        }
        if folder {
            walk(
                &open(dir, &name, true)?,
                &format!("{path}/"),
                rules,
                files,
                abort,
                link_type,
            )?
        } else if kind == FileType::RegularFile
            || (kind == FileType::Symlink && link_type(&path) == Some(FileType::RegularFile))
        {
            files.push(path)
        }
    }
    rules.truncate(previous);
    Ok(())
}
fn search(
    tool: &str,
    a: &Value,
    target: &Target,
    absolute: &Path,
    abort: &dyn Fn() -> bool,
    link_type: &dyn Fn(&str) -> Option<FileType>,
) -> Result<Output> {
    let (default, key, unit, empty) = match tool {
        "ls" => (500, "entryLimitReached", "entries", "(empty directory)"),
        "find" => (
            1000,
            "resultLimitReached",
            "results",
            "No files found matching pattern",
        ),
        "grep" => (100, "matchLimitReached", "matches", "No matches found"),
        _ => return Err("Unknown file tool".into()),
    };
    let root = open(&target.parent, &target.name, false)?;
    let directory = root.metadata().map_err(err)?.is_dir();
    let limit = number(a, "limit", number(a, "max_results", default)).max(1);
    let mut rows = vec![];
    let mut hits = grep::Hits::default();
    let reached;
    if tool == "ls" {
        if !directory {
            return Err(format!("Not a directory: {}", absolute.display()));
        }
        let list = entries(&root, abort)?;
        reached = list.len() > limit;
        for (mut name, kind) in list.into_iter().take(limit) {
            check(abort)?;
            if kind == FileType::Directory
                || (kind == FileType::Symlink && link_type(&name) == Some(FileType::Directory))
            {
                name.push('/')
            }
            rows.push(name)
        }
    } else {
        let pattern = a["pattern"].as_str().ok_or("Missing pattern")?;
        // Preserve substring matching for plain patterns, including long
        // case-insensitive searches that need no regex work budget.
        let regex = if tool == "grep"
            && a["literal"] != true
            && pattern.contains([
                '.', '*', '?', '+', '[', ']', '(', ')', '{', '}', '|', '^', '$', '\\',
            ]) {
            Some(grep_regex::Regex::new(pattern, a["ignoreCase"] == true)?)
        } else {
            None
        };
        let mut paths = vec![];
        if directory {
            walk(&root, "", &mut vec![], &mut paths, abort, link_type)?;
            paths.sort_by_key(|s| s.to_lowercase())
        } else if tool == "grep" {
            paths.push(target.name.clone())
        }
        let glob = if tool == "find" {
            pattern
        } else {
            a["glob"].as_str().filter(|s| !s.is_empty()).unwrap_or("*")
        };
        let search = grep::Search {
            context: number(a, "context", 0),
            limit,
            needle: grep::Needle::new(
                if tool == "grep" && regex.is_none() {
                    pattern
                } else {
                    ""
                },
                a["literal"] == true,
                a["ignoreCase"] == true,
            ),
            regex,
            abort,
        };
        'files: for path in paths {
            check(abort)?;
            if !matches_glob(glob, &path) {
                continue;
            }
            if tool == "find" {
                rows.push(path);
                hits.count += 1;
                if hits.count >= limit {
                    break;
                }
                continue;
            }
            let file = if directory {
                let mut dir = root.try_clone().map_err(err)?;
                let mut parts = path.split('/').peekable();
                while let Some(p) = parts.next() {
                    let Ok(f) = open(&dir, p, parts.peek().is_some()) else {
                        continue 'files;
                    };
                    dir = f
                }
                dir
            } else {
                root.try_clone().map_err(err)?
            };
            if search.file(&file, &path, &mut rows, &mut hits)? {
                break;
            }
        }
        reached = hits.count >= limit;
    }
    if rows.is_empty() {
        return Ok(output(empty, Value::Null));
    }
    let mut t = truncate(&rows.join("\n"), isize::MAX as usize, MAX, false);
    if tool == "grep" {
        t["totalLines"] = json!(hits.lines);
        t["totalBytes"] = json!(hits.bytes);
    }
    let mut text = t["content"].as_str().unwrap().to_owned();
    let mut notes = vec![];
    let mut d = Value::Null;
    if reached {
        let extra = if tool == "ls" {
            ""
        } else {
            ", or refine pattern"
        };
        notes.push(format!(
            "{limit} {unit} limit reached. Use limit={} for more{extra}",
            limit.saturating_mul(2)
        ));
        d[key] = json!(limit)
    }
    if t["truncated"] == true {
        notes.push("50.0KB limit reached".into());
        d["truncation"] = t
    }
    if hits.shortened {
        notes.push("Some lines truncated to 500 chars. Use read tool to see full lines".into());
        d["linesTruncated"] = json!(true)
    }
    if !notes.is_empty() {
        text += &format!("\n\n[{}]", notes.join(". "))
    }
    Ok(output(text, d))
}

pub fn artifact_page(data: &[u8], start: usize, limit: usize) -> Result<Output> {
    if !(1..=MAX).contains(&limit) {
        return Err(format!("byte_limit must be between 1 and {MAX}"));
    }

    let n = data.len();

    if start > n {
        return Err(format!(
            "byte_offset {start} is beyond end of file ({n} bytes total)"
        ));
    }
    let mut end = n.min(start.saturating_add(limit));
    {
        if start > 0 && start < end && data[start] & 0xc0 == 0x80 {
            return Err("byte_offset must align to a UTF-8 boundary".into());
        }
        end -= incomplete(&data[start..end]);
        if end == start && start < n {
            return Err("byte_limit is too small to reach the next UTF-8 boundary".into());
        }
    }
    Ok(render_bytes(&data[start..end], start, n))
}

fn render_bytes(data: &[u8], start: usize, n: usize) -> Output {
    let end = start + data.len();
    let next = if end < n {
        format!("Use byte_offset={end} to continue.")
    } else {
        "End of file.".into()
    };
    output(
        format!(
            "{}\n\n[Showing bytes {start}-{} of {n}. {next}]",
            String::from_utf8_lossy(data),
            end as i128 - 1
        ),
        json!({"byteRange":{"start":start,"endExclusive":end,"totalBytes":n}}),
    )
}

/// Input preparation is distinct from execution. Direct mixed page arguments
/// are an error even though the model adapter can choose one page mode.
/// Model-facing definitions for the confined file tools, in reference order.
/// Absence means the tool is not available to a native model.
pub fn definitions(names: &[&str]) -> Vec<Value> {
    let all: Vec<Value> = serde_json::from_str(include_str!("tool_definitions.json"))
        .expect("bundled tool definitions");
    all.into_iter()
        .filter(|t| t["name"].as_str().is_some_and(|n| names.contains(&n)))
        .collect()
}

pub fn prepare(tool: &str, mut args: Value, artifact: bool) -> Value {
    let Some(obj) = args.as_object_mut() else {
        return args;
    };
    if tool == "read"
        && (obj.contains_key("limit") || obj.contains_key("offset"))
        && (obj.contains_key("byte_limit") || obj.contains_key("byte_offset"))
    {
        for key in if artifact {
            ["limit", "offset"]
        } else {
            ["byte_limit", "byte_offset"]
        } {
            obj.shift_remove(key);
        }
    }
    if tool == "edit" {
        if let Some(v) = obj
            .get("edits")
            .and_then(Value::as_str)
            .and_then(|s| serde_json::from_str::<Vec<Value>>(s).ok())
        {
            obj.insert("edits".into(), Value::Array(v));
        }
        if obj.get("oldText").is_some_and(Value::is_string)
            && obj.get("newText").is_some_and(Value::is_string)
        {
            let pair = json!({"oldText":obj.shift_remove("oldText"),"newText":obj.shift_remove("newText")});
            let mut edits = obj
                .shift_remove("edits")
                .and_then(|v| {
                    if let Value::Array(v) = v {
                        Some(v)
                    } else {
                        None
                    }
                })
                .unwrap_or_default();
            edits.push(pair);
            obj.insert("edits".into(), Value::Array(edits));
        }
    }
    args
}

fn incomplete(data: &[u8]) -> usize {
    data.utf8_chunks().last().map_or(0, |c| {
        if std::str::from_utf8(c.invalid()).is_err_and(|e| e.error_len().is_none()) {
            c.invalid().len()
        } else {
            0
        }
    })
}

/// Raw bytes stay in a private sibling file. Only a rolling UTF-8 tail and
/// an incomplete code point are needed to render the next snapshot.
pub struct Spool {
    dir: File,
    file: File,
    name: String,
    keep: bool,
    finished: bool,
    lines: usize,
    bytes: usize,
    total: usize,
    completed: usize,
    tail: String,
    pending: Vec<u8>,
    boundary: bool,
}
impl Spool {
    pub fn create(root: &Files, lines: usize, bytes: usize) -> Result<Self> {
        let dir = root.dir.try_clone().map_err(err)?;
        let name = format!(
            "waing-output-{:016x}.log",
            std::hash::BuildHasher::hash_one(&std::hash::RandomState::new(), bytes)
        );
        let file = File::from(
            fs::openat(
                &dir,
                &name,
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC | OFlags::NOFOLLOW,
                Mode::from_raw_mode(0o600),
            )
            .map_err(err)?,
        );
        Ok(Self {
            dir,
            file,
            name,
            keep: false,
            finished: false,
            lines,
            bytes,
            total: 0,
            completed: 0,
            tail: String::new(),
            pending: vec![],
            boundary: true,
        })
    }
    pub fn append(&mut self, b: &[u8]) -> Result<()> {
        if self.finished {
            return Err("Cannot append to a finished output spool".into());
        }
        self.file.write_all(b).map_err(err)?;
        for part in b.chunks(8192) {
            self.pending.extend(part);
            self.decode(false)
        }
        Ok(())
    }
    fn decode(&mut self, final_chunk: bool) {
        let end = self.pending.len()
            - if final_chunk {
                0
            } else {
                incomplete(&self.pending)
            };
        let text = String::from_utf8_lossy(&self.pending[..end]);
        self.total += text.len();
        self.completed += text.matches('\n').count();
        self.tail.push_str(&text);
        self.pending.drain(..end);
        let cap = self.bytes.saturating_mul(2).max(1);
        if self.tail.len() > cap {
            let start = self.tail.ceil_char_boundary(self.tail.len() - cap);
            self.boundary = self.tail.as_bytes()[start - 1] == b'\n';
            self.tail = self.tail.split_off(start);
        }
    }
    pub fn finish(&mut self) {
        self.decode(true);
        self.finished = true
    }
    pub fn buffered_bytes(&self) -> usize {
        self.tail.len() + self.pending.len()
    }
    pub fn snapshot(&self) -> Value {
        let body = if self.boundary {
            &self.tail[..]
        } else {
            self.tail
                .split_once('\n')
                .map_or(&self.tail[..], |(_, rest)| rest)
        };
        let mut t = truncate(body, self.lines, self.bytes, true);
        let lines = self.completed + usize::from(self.total > 0 && !self.tail.ends_with('\n'));
        t["totalBytes"] = json!(self.total);
        t["totalLines"] = json!(lines);
        if self.total > self.bytes || lines > self.lines {
            t["truncated"] = json!(true);
            if t["truncatedBy"].is_null() {
                t["truncatedBy"] = json!(if self.total > self.bytes {
                    "bytes"
                } else {
                    "lines"
                })
            }
        }
        if self.keep {
            t["fullOutputPath"] = json!(self.name)
        }
        t
    }
    pub fn persist(&mut self) -> Result<Value> {
        let mut t = self.snapshot();
        if t["truncated"] == true {
            self.file.sync_all().map_err(err)?;
            self.keep = true;
            t["fullOutputPath"] = json!(self.name)
        }
        Ok(t)
    }
}
impl Drop for Spool {
    fn drop(&mut self) {
        if !self.keep {
            let _ = fs::unlinkat(&self.dir, &self.name, AtFlags::empty());
        }
    }
}

impl Files {
    pub(crate) fn workspace_directory(&self) -> &File {
        &self.dir
    }
}

#[cfg(test)]
mod read_cancellation {
    use super::*;

    #[test]
    fn readers_poll_after_a_chunk_before_reading_the_rest() {
        for image in [false, true] {
            let mut file = tempfile::tempfile().unwrap();
            file.set_len((CHUNK * 8) as u64).unwrap();
            // A cloned descriptor observes the same position without moving it.
            let probe = file.try_clone().unwrap();
            let abort = || (&probe).stream_position().unwrap() > 0;
            let result = if image {
                read_range(&mut file, CHUNK * 8, &abort)
            } else {
                working_file(&mut file, "Edit input", &abort)
            };
            assert_eq!(result, Err("Operation aborted".into()));
            assert_eq!(file.stream_position().unwrap(), CHUNK as u64);
        }
    }
}
