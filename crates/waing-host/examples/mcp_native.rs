//! M2 / M6 offline fixture. Stage the single example executable outside the
//! product. The approved child speaks newline-delimited JSON-RPC on stdio.
use serde_json::{Value, json};
use std::{
    fs::{self, File, OpenOptions},
    io::{BufRead, Write},
    sync::atomic::{AtomicBool, Ordering::SeqCst},
    time::{Duration, Instant},
};
use waing_host::integrations::{config::register_packaged_server, proxy::Proxy};

const CONFIG: &str = r#"{"mcpServers":{"native":{"command":"/never/launch/configured-peer"}}}"#;

fn exercise() {
    assert!(!rustix::process::getuid().is_root());
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().canonicalize().unwrap();
    let exe = std::env::current_exe().unwrap().canonicalize().unwrap();
    register_packaged_server("native", exe.parent().unwrap(), &exe, &["--stdio"], Some(10_000)).unwrap();
    let file = home.join(".waing/agent/mcp.json");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(&file, CONFIG).unwrap();
    File::create_new(home.join("active")).unwrap();
    File::create_new(home.join("events")).unwrap();
    let mut proxy = Proxy::new(&home, &home, false, None, Box::new(|_| None));
    let abort = AtomicBool::new(false);
    let status = proxy.call(&json!({}), &abort);
    assert_eq!(status.details.unwrap()["waingMcp"]["shadowedConfiguredServers"], json!(["native"]));
    assert_eq!(fs::metadata(home.join("events")).unwrap().len(), 0);
    let request = |name:&str| json!({"server":"native","operation":"tools.call","name":name,"arguments":{}});
    let first = std::thread::scope(|scope| {
        scope.spawn(|| {
            let deadline = Instant::now() + Duration::from_secs(8);
            while !home.join("partial").exists() {
                assert!(Instant::now() < deadline, "no partial frame");
                std::thread::sleep(Duration::from_millis(5));
            }
            abort.store(true, SeqCst);
        });
        proxy.call(&request("partial"), &abort)
    });
    assert!(first.is_error && !first.tool_result_received());
    assert!(first.text.contains("cancelled"));
    File::open(home.join("active")).unwrap().try_lock().unwrap();
    abort.store(false, SeqCst);
    let restart = proxy.call(&json!({"server":"native","operation":"reconnect"}), &abort);
    assert!(!restart.is_error);
    let second = proxy.call(&request("echo"), &abort);
    assert!(second.tool_result_received() && !second.is_error);
    assert_eq!(second.text, "received");
    proxy.close();
    File::open(home.join("active")).unwrap().try_lock().unwrap();
    assert_eq!(fs::read_to_string(home.join("events")).unwrap(), "start\npartial\nstart\necho\n");
    assert_eq!(fs::read_to_string(file).unwrap(), CONFIG);
    println!("native-mcp starts=2 calls=2 active=0");
}

fn serve() {
    // Only serve inside the isolated fixture directory created by exercise.
    assert!(fs::read_to_string(".waing/agent/mcp.json").is_ok_and(|text| text == CONFIG));
    let open = |path:&str| {
        assert!(fs::symlink_metadata(path).unwrap().is_file());
        OpenOptions::new().append(true).open(path).unwrap()
    };
    let lease = open("active");
    lease.try_lock().unwrap();
    let mut events = open("events");
    writeln!(events, "start").unwrap();
    let mut out = std::io::stdout().lock();
    for line in std::io::stdin().lock().lines() {
        let q: Value = serde_json::from_str(&line.unwrap()).unwrap();
        let result = match q["method"].as_str().unwrap() {
            "initialize" => json!({"protocolVersion":"2025-06-18","capabilities":{"tools":{}}}),
            "notifications/initialized" => continue,
            "tools/list" => json!({"tools":[
                {"name":"partial","inputSchema":{"type":"object"}},
                {"name":"echo","inputSchema":{"type":"object"}}
            ]}),
            "tools/call" => match q["params"]["name"].as_str().unwrap() {
                "partial" => {
                    writeln!(events, "partial").unwrap();
                    out.write_all(br#"{"jsonrpc":"2.0","id":"#).unwrap();
                    out.flush().unwrap();
                    File::create_new("partial").unwrap();
                    continue;
                }
                "echo" => {
                    writeln!(events, "echo").unwrap();
                    json!({"content":[{"type":"text","text":"received"}]})
                }
                _ => panic!("unknown tool"),
            },
            _ => panic!("unknown method"),
        };
        writeln!(out,"{}",json!({"jsonrpc":"2.0","id":q["id"],"result":result})).unwrap();
        out.flush().unwrap();
    }
}

fn main() {
    match std::env::args().nth(1).as_deref() {
        Some("--exercise") => exercise(),
        Some("--stdio") => serve(),
        _ => std::process::exit(2),
    }
}
