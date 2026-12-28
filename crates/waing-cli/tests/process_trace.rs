#![cfg(all(
    target_os = "linux",
    any(target_arch = "aarch64", target_arch = "x86_64")
))]
//! The process tree and the loaded files of the program on Linux (26.17,
//! migration risk 5: "packaging accidentally invokes a legacy CLI, Python
//! helper or embedded runtime").
//!
//! The program is started under `ptrace` by this test itself, so the record
//! does not depend on a tracing tool being installed: every process and
//! thread it starts is followed, every image any of them runs is recorded,
//! and the files mapped into each are read from `/proc/<pid>/maps` when it
//! ends. Run with `--nocapture` to print the record.
//!
//! One test only: the tracer waits for any child of this test process.
use std::{
    collections::BTreeSet,
    os::unix::process::CommandExt,
    path::Path,
    process::{Command, Stdio},
};

const STORE: &[u8] = include_bytes!("coordination_reference/store.bin");
const CASES: &str = include_str!("coordination_reference/cases.json");

#[derive(Debug, Default)]
struct Trace {
    /// Every image a process of the tree ran, in order, with its arguments.
    /// The first is the traced command itself.
    execs: Vec<(i32, String, Vec<String>)>,
    /// Every process started below the first: parent and child.
    children: Vec<(i32, i32)>,
    threads: usize,
    /// Every file that was mapped into a process of the tree when it ended.
    mapped: BTreeSet<String>,
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

fn image(pid: i32) -> (String, Vec<String>) {
    let exe = std::fs::read_link(format!("/proc/{pid}/exe"))
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap();
    let line = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap();
    let argv = line
        .split(|b| *b == 0)
        .filter(|a| !a.is_empty())
        .map(|a| String::from_utf8_lossy(a).into_owned())
        .collect();
    (exe, argv)
}

fn mapped(pid: i32, into: &mut BTreeSet<String>) {
    let maps = std::fs::read_to_string(format!("/proc/{pid}/maps")).unwrap();
    for line in maps.lines() {
        if let Some(at) = line.find('/') {
            into.insert(line[at..].trim_end_matches(" (deleted)").to_owned());
        }
    }
}

fn resume(pid: i32, signal: i32) {
    // SAFETY: a plain system call on a process this thread traces.
    let rc = unsafe { libc::ptrace(libc::PTRACE_CONT, pid, 0usize, signal as usize) };
    assert_eq!(rc, 0, "resume {pid}: {}", std::io::Error::last_os_error());
}

/// Run `command` to its end and record what it and everything below it did.
fn trace(command: &mut Command) -> Trace {
    let out = tempfile::NamedTempFile::new().unwrap();
    let err = tempfile::NamedTempFile::new().unwrap();
    command
        .stdin(Stdio::null())
        .stdout(out.reopen().unwrap())
        .stderr(err.reopen().unwrap());
    // SAFETY: only an async-signal-safe system call between fork and exec.
    unsafe {
        command.pre_exec(|| {
            if libc::ptrace(libc::PTRACE_TRACEME, 0, 0usize, 0usize) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let root = command.spawn().expect("start under ptrace").id() as i32;
    let mut trace = Trace::default();
    let mut seen = BTreeSet::new();
    loop {
        let mut status = 0;
        // SAFETY: waits for the children of this test process.
        let pid = unsafe { libc::waitpid(-1, &mut status, libc::__WALL) };
        if pid == -1 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            assert_eq!(err.raw_os_error(), Some(libc::ECHILD), "{err}");
            break;
        }
        if libc::WIFEXITED(status) || libc::WIFSIGNALED(status) {
            if pid == root {
                trace.code = libc::WIFEXITED(status).then(|| libc::WEXITSTATUS(status));
            }
            continue;
        }
        if !libc::WIFSTOPPED(status) {
            continue;
        }
        let signal = libc::WSTOPSIG(status);
        let event = status >> 16;
        if pid == root && seen.insert(pid) {
            // The stop after the first image is in place.
            assert_eq!(signal, libc::SIGTRAP, "first stop of the traced command");
            let (exe, argv) = image(pid);
            trace.execs.push((pid, exe, argv));
            let options = libc::PTRACE_O_TRACEFORK
                | libc::PTRACE_O_TRACEVFORK
                | libc::PTRACE_O_TRACECLONE
                | libc::PTRACE_O_TRACEEXEC
                | libc::PTRACE_O_TRACEEXIT
                | libc::PTRACE_O_EXITKILL;
            // SAFETY: a plain system call on the stopped process.
            let set =
                unsafe { libc::ptrace(libc::PTRACE_SETOPTIONS, pid, 0usize, options as usize) };
            assert_eq!(set, 0, "{}", std::io::Error::last_os_error());
            resume(pid, 0);
            continue;
        }
        match event {
            libc::PTRACE_EVENT_FORK | libc::PTRACE_EVENT_VFORK | libc::PTRACE_EVENT_CLONE => {
                let mut child: libc::c_ulong = 0;
                // SAFETY: writes one integer into `child`.
                let rc = unsafe { libc::ptrace(libc::PTRACE_GETEVENTMSG, pid, 0usize, &mut child) };
                assert_eq!(rc, 0, "event {pid}: {}", std::io::Error::last_os_error());
                let thread = event == libc::PTRACE_EVENT_CLONE
                    && Path::new(&format!("/proc/{pid}/task/{child}")).exists();
                match thread {
                    true => trace.threads += 1,
                    false => trace.children.push((pid, child as i32)),
                }
                resume(pid, 0);
            }
            libc::PTRACE_EVENT_EXEC => {
                let (exe, argv) = image(pid);
                trace.execs.push((pid, exe, argv));
                resume(pid, 0);
            }
            libc::PTRACE_EVENT_EXIT => {
                mapped(pid, &mut trace.mapped);
                resume(pid, 0);
            }
            // A process or thread the tree started stops once before it runs.
            _ if signal == libc::SIGSTOP && seen.insert(pid) => resume(pid, 0),
            _ if signal == libc::SIGTRAP => resume(pid, 0),
            _ => resume(pid, signal),
        }
    }
    trace.stdout = std::fs::read_to_string(out.path()).unwrap();
    trace.stderr = std::fs::read_to_string(err.path()).unwrap();
    trace
}

/// A path that belongs to the Python reference, an interpreter or another
/// runtime the native program must not start or load.
fn foreign(path: &str) -> bool {
    let lowered = path.to_lowercase();
    let name = lowered.rsplit('/').next().unwrap_or_default();
    lowered.contains("python")
        || lowered.contains("site-packages")
        || lowered.contains("node_modules")
        || name.ends_with(".py")
        || name.ends_with(".pyc")
        || [
            "node",
            "nodejs",
            "npm",
            "npx",
            "pip",
            "pip3",
            "uv",
            "waing",
            "waing.pyz",
        ]
        .contains(&name)
}

fn report(name: &str, trace: &Trace) {
    println!("== {name}");
    println!(
        "exit: {:?}; threads: {}; child processes: {}",
        trace.code,
        trace.threads,
        trace.children.len()
    );
    for (pid, exe, argv) in &trace.execs {
        println!("exec {pid}: {exe} {argv:?}");
    }
    for (parent, child) in &trace.children {
        println!("process {child} from {parent}");
    }
    for path in &trace.mapped {
        println!("mapped: {path}");
    }
}

fn program() -> String {
    Path::new(env!("CARGO_BIN_EXE_waing"))
        .canonicalize()
        .unwrap()
        .to_string_lossy()
        .into_owned()
}

fn nothing_foreign(name: &str, trace: &Trace) {
    let native = program();
    // The expected executable also has the legacy launcher's basename.
    // Only the exact native image and its argv[0] may use that name.
    for (_, exe, argv) in &trace.execs {
        assert!(exe == &native || !foreign(exe), "{name}: ran {exe}");
        assert!(!argv.iter().enumerate().any(|(index, arg)|
            !(index == 0 && arg == &native) && foreign(arg)), "{name}: ran {argv:?}");
    }
    for path in &trace.mapped {
        assert!(path == &native || !foreign(path), "{name}: loaded {path}");
    }
    assert!(
        trace.mapped.contains(&native),
        "{name}: {:?}",
        trace.mapped
    );
}

#[test]
fn foreign_runtime_filter_still_rejects_other_launchers() {
    for name in ["waing", "/another/bin/waing", "waing.pyz", "/usr/bin/python3", "/usr/bin/node"] {
        assert!(foreign(name), "{name}");
    }
}

/// The command is one process: it starts no other and runs no other image.
fn alone(name: &str, trace: &Trace) {
    nothing_foreign(name, trace);
    assert_eq!(trace.children, [], "{name}");
    assert_eq!(trace.execs.len(), 1, "{name}: {:?}", trace.execs);
    assert_eq!(trace.execs[0].1, program(), "{name}");
}

#[test]
#[ignore = "requires Linux ptrace and procfs; run explicitly for gate 26.17"]
fn status_and_peek_run_as_one_native_process() {
    // The tracer is not blind: a shell that starts a program twice is seen
    // to start processes and to run that image.
    let seen = trace(
        Command::new("/bin/sh")
            .env_clear()
            .args(["-c", "/bin/true; /bin/true; printf control >&2; exit 3"]),
    );
    report(
        "tracer check: /bin/sh -c '/bin/true; /bin/true; printf control >&2; exit 3'",
        &seen,
    );
    assert_eq!(seen.code, Some(3));
    assert_eq!(seen.stderr, "control");
    assert!(seen.stdout.is_empty());
    assert!(!seen.children.is_empty(), "{seen:?}");
    let ran = |name: &str| {
        seen.execs
            .iter()
            .any(|(_, _, argv)| argv.first().is_some_and(|a| a == name))
    };
    assert!(ran("/bin/sh") && ran("/bin/true"), "{seen:?}");
    assert!(seen.mapped.iter().any(|p| p.contains("libc")), "{seen:?}");

    let home = tempfile::tempdir().unwrap();
    let home = home.path().canonicalize().unwrap();
    // `coordination status` and `peek` on the store the reference wrote:
    // every case of `coordination_cli.rs`, with the reference's output.
    let agent = home.join("agent");
    std::fs::create_dir_all(agent.join("coordination")).unwrap();
    std::fs::write(agent.join("coordination/state.sqlite3"), STORE).unwrap();
    let cases: serde_json::Value = serde_json::from_str(CASES).unwrap();
    let cases = cases.as_array().unwrap();
    assert_eq!(cases.len(), 13);
    for case in cases {
        let argv: Vec<&str> = case["argv"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a.as_str().unwrap())
            .collect();
        let name = format!("coordination {}", argv.join(" "));
        let mut command = Command::new(program());
        command
            .arg("coordination")
            .args(&argv)
            .env_clear()
            .env("WAING_CODING_AGENT_DIR", &agent)
            .env("PATH", "")
            .current_dir(&agent);
        let found = trace(&mut command);
        report(&name, &found);
        assert_eq!(found.code.map(i64::from), case["code"].as_i64(), "{name}");
        assert_eq!(
            std::fs::read(agent.join("coordination/state.sqlite3"))
                .unwrap()
                .as_slice(),
            STORE,
            "{name}: store changed"
        );
        let entries: Vec<_> = std::fs::read_dir(agent.join("coordination"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(entries, ["state.sqlite3"], "{name}: unexpected sidecar");
        assert_eq!(found.stderr, "", "{name}");
        assert_eq!(found.stdout, case["stdout"].as_str().unwrap(), "{name}");
        alone(&name, &found);
    }
}
