// A package from a local Git repository. The git program reads the
// repository and writes only inside a private stage. It runs with no user or
// system configuration, no hooks, no filters and no network protocol, so
// nothing from the package runs. The package files are then copied by the
// same rules as a local directory.
use super::{PackageError as Error, Result, require};
use std::{
    fs::File,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

/// A parsed `git+` source on this machine.
pub(super) struct Git {
    /// The repository's canonical directory.
    pub path: PathBuf,
    pub revision: Option<String>,
}
/// How a revision may change between installs.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Pin {
    /// No revision or a branch: the newest commit is taken.
    Follow,
    /// A tag or a full commit ID: the commit may never change.
    Fixed,
}
pub(super) struct Fetched {
    pub commit: String,
    /// The exported files, without any Git data.
    pub tree: PathBuf,
}

fn hex(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|c| c.is_ascii_hexdigit())
}
/// A branch or tag name that cannot be read as an option, a refspec or a
/// revision expression.
fn plain(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._/-".contains(&c))
        && !value.starts_with(['-', '.', '/'])
        && !value.ends_with(['/', '.'])
        && !value.ends_with(".lock")
        && !value.contains("..")
        && !value.contains("//")
        && !value.contains("/.")
}

/// Classify a `git+` source. `None` for any other source. Only a local
/// repository is supported; another transport is `Unsupported`, and offline
/// mode refuses Git before anything starts.
pub(super) fn parse(raw: &str, offline: bool) -> Result<Option<Git>> {
    let Some(rest) = raw.trim().strip_prefix("git+") else {
        return Ok(None);
    };
    if offline {
        return Err(Error::Offline);
    }
    let (location, revision) = match rest.rsplit_once('@') {
        Some((path, rev))
            if !rev.is_empty() && (path.ends_with(".git") || path.contains(".git/")) =>
        {
            (path, Some(rev))
        }
        _ => (rest, None),
    };
    let path = match location.strip_prefix("file://") {
        Some(path) => path,
        None if location.starts_with('/') => location,
        None => return Err(Error::Unsupported),
    };
    // No host part, no URL escapes, no query.
    if !path.starts_with('/') || path.contains(['%', '?', '#', '\n', '\r', '\0']) {
        return Err(Error::Unsupported);
    }
    if let Some(rev) = revision
        && !hex(rev)
        && !plain(rev)
    {
        return Err(Error::Invalid);
    }
    let path = Path::new(path).canonicalize().map_err(|_| Error::Invalid)?;
    require(path.is_dir()).map_err(|_| Error::Invalid)?;
    Ok(Some(Git {
        path,
        revision: revision.map(|r| {
            if hex(r) {
                r.to_ascii_lowercase()
            } else {
                r.to_owned()
            }
        }),
    }))
}

/// The git program named by `PATH`, if it has the May 2024 fixes for local
/// clones (CVE-2024-32004 and related). Before them a crafted repository
/// could run code in `upload-pack`, which reads the source repository's own
/// configuration. Absent or older means unavailable, before staging.
pub(super) fn client() -> Result<PathBuf> {
    let paths = std::env::var_os("PATH").ok_or(Error::Unavailable)?;
    let program = std::env::split_paths(&paths)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join("git"))
        .find(|file| file.is_file())
        .ok_or(Error::Unavailable)?;
    let output = sanitized(&program, Path::new("/"), Path::new("/"))
        .arg("--version")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()?;
    let text = String::from_utf8_lossy(&output.stdout);
    require(output.status.success() && fixed(&text)).map_err(|_| Error::Unavailable)?;
    Ok(program)
}
/// Whether `git --version` names a release with the local clone fixes:
/// 2.45.1 and later, or the maintenance releases made with it.
fn fixed(version: &str) -> bool {
    let Some(number) = version.trim().strip_prefix("git version ") else {
        return false;
    };
    let parts: Vec<u32> = number
        .split(|c: char| !c.is_ascii_digit())
        .take(3)
        .map_while(|n| n.parse().ok())
        .collect();
    let [major, minor, patch] = parts[..] else {
        return false;
    };
    let backport = |m, p| minor == m && patch >= p;
    major > 2
        || major == 2
            && (minor > 45
                || backport(45, 1)
                || backport(44, 1)
                || backport(43, 4)
                || backport(42, 2)
                || backport(41, 1)
                || backport(40, 2)
                || backport(39, 4))
}

/// Every git program starts from this environment, so the version that was
/// checked is the one that runs (on macOS `DEVELOPER_DIR` picks the git).
fn sanitized(program: &Path, home: &Path, dir: &Path) -> Command {
    let mut command = Command::new(program);
    command.env_clear();
    for key in ["PATH", "TMPDIR", "DEVELOPER_DIR"] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    command
        .env("HOME", home)
        .env("LC_ALL", "C")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_PROTOCOL_FROM_USER", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_NO_LAZY_FETCH", "1")
        .current_dir(dir);
    command
}

struct Runner<'a> {
    program: PathBuf,
    git_dir: PathBuf,
    home: PathBuf,
    /// The private stage area, as the working directory.
    stage: PathBuf,
    /// Inherited as standard error by git and every program it starts, so
    /// the package scope stays busy until all of them have exited.
    hold: &'a File,
}
impl Runner<'_> {
    fn run(&self, args: &[&str]) -> Result<String> {
        let mut command = sanitized(&self.program, &self.home, &self.stage);
        for setting in [
            "protocol.allow=never",
            "protocol.file.allow=always",
            "core.hooksPath=/dev/null",
            "core.fsmonitor=false",
            "core.symlinks=true",
            "core.autocrlf=false",
            "core.attributesFile=/dev/null",
            "transfer.fsckObjects=true",
            "submodule.recurse=false",
            "maintenance.auto=false",
            "gc.auto=0",
        ] {
            command.args(["-c", setting]);
        }
        let output = command
            .arg("--git-dir")
            .arg(&self.git_dir)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::from(self.hold.try_clone()?))
            .output()?;
        require(output.status.success()).map_err(|_| Error::Invalid)?;
        String::from_utf8(output.stdout).map_err(|_| Error::Invalid)
    }
}

/// Export the revision's files into `scratch/tree`. Git data stays in
/// `scratch/git`. `previous` is the commit installed for this same source;
/// a fixed revision that now names another commit is refused.
pub(super) fn export(
    source: &Git,
    scratch: &Path,
    hold: &File,
    previous: Option<&str>,
) -> Result<Fetched> {
    let runner = Runner {
        program: client()?,
        git_dir: scratch.join("git"),
        home: scratch.join("home"),
        stage: scratch.to_owned(),
        hold,
    };
    let tree = scratch.join("tree");
    std::fs::create_dir(&tree)?;
    let repository = source.path.to_str().ok_or(Error::Invalid)?;
    runner.run(&["init", "-q", "--bare", "--template="])?;
    // The package's own attributes may not rewrite bytes on export. This
    // file takes precedence over every .gitattributes in the tree.
    let info = runner.git_dir.join("info");
    std::fs::create_dir(&info)?;
    std::fs::write(
        info.join("attributes"),
        "* -text -eol -ident -filter -working-tree-encoding\n",
    )?;
    let (commit, pin) = match &source.revision {
        Some(rev) if hex(rev) => (rev.clone(), Pin::Fixed),
        revision => {
            let listed = runner.run(&["ls-remote", "--", repository])?;
            let refs: Vec<(&str, &str)> = listed
                .lines()
                .filter_map(|line| line.split_once('\t'))
                .collect();
            let find = |name: &str| refs.iter().find(|(_, r)| *r == name).map(|(id, _)| *id);
            let found = match revision {
                None => find("HEAD").map(|id| (id, Pin::Follow)),
                Some(rev) => find(&format!("refs/tags/{rev}^{{}}"))
                    .or_else(|| find(&format!("refs/tags/{rev}")))
                    .map(|id| (id, Pin::Fixed))
                    .or_else(|| find(&format!("refs/heads/{rev}")).map(|id| (id, Pin::Follow))),
            };
            let (id, pin) = found.ok_or(Error::Invalid)?;
            require(hex(id)).map_err(|_| Error::Invalid)?;
            (id.to_owned(), pin)
        }
    };
    if pin == Pin::Fixed && previous.is_some_and(|old| old != commit) {
        return Err(Error::Invalid);
    }
    runner.run(&[
        "fetch",
        "-q",
        "--no-tags",
        "--no-recurse-submodules",
        "--",
        repository,
        &commit,
    ])?;
    let fetched = runner.run(&[
        "rev-parse",
        "--verify",
        "--end-of-options",
        "FETCH_HEAD^{commit}",
    ])?;
    require(fetched.trim() == commit).map_err(|_| Error::Invalid)?;
    let work_tree = format!("--work-tree={}", tree.to_str().ok_or(Error::Invalid)?);
    runner.run(&[&work_tree, "read-tree", "--end-of-options", &commit])?;
    runner.run(&[&work_tree, "checkout-index", "-a"])?;
    Ok(Fetched { commit, tree })
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_releases_with_the_local_clone_fixes_are_accepted() {
        for (text, ok) in [
            ("git version 2.45.1", true),
            ("git version 2.45.0", false),
            ("git version 2.54.0 (Apple Git-157)", true),
            ("git version 2.39.5 (Apple Git-154)", true),
            ("git version 2.39.3 (Apple Git-146)", false),
            ("git version 2.39.4", true),
            ("git version 2.40.1", false),
            ("git version 2.40.2", true),
            ("git version 2.44.0", false),
            ("git version 2.44.1", true),
            ("git version 2.43.0", false),
            ("git version 3.0.0", true),
            ("git version 2.46", false),
            ("hub version 2.50.0", false),
            ("", false),
        ] {
            assert_eq!(super::fixed(text), ok, "{text}");
        }
    }
}
