//! One isolated E19 rehearsal or explicitly admitted Luna run. See e19.md.
mod e19_fixture;
use e19_fixture::*;
use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    os::unix::fs::DirBuilderExt,
    path::Path,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

struct Caller(Child);
impl Drop for Caller {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn save(name: &str, data: &[u8]) {
    let mut file = fs::File::create_new(name).unwrap();
    file.write_all(data).unwrap();
    file.sync_all().unwrap();
}

fn request(socket: &TcpStream) -> Value {
    socket.set_nonblocking(false).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(8)))
        .unwrap();
    socket
        .set_write_timeout(Some(Duration::from_secs(8)))
        .unwrap();
    let mut reader = BufReader::new(socket);
    let mut size = None;
    let mut auth = false;
    let mut line = String::new();
    for n in 0..64 {
        line.clear();
        let len = reader.by_ref().take(8193).read_line(&mut line).unwrap();
        assert!((2..=8192).contains(&len) && line.ends_with("\r\n"));
        if line == "\r\n" {
            break;
        }
        let header = line.trim_end().to_ascii_lowercase();
        if n == 0 {
            assert!(header == "post /v1/responses http/1.1");
        }
        if header.starts_with("authorization:") {
            assert!(!auth && header == "authorization: bearer dummy-test");
            auth = true;
        }
        assert!(!header.starts_with("transfer-encoding:"));
        if let Some(value) = header.strip_prefix("content-length: ") {
            assert!(size.is_none());
            size = Some(value.parse::<usize>().unwrap());
        }
    }
    let size = size.unwrap();
    assert!(line == "\r\n" && auth && size <= 65536);
    let mut bytes = vec![0; size];
    reader.read_exact(&mut bytes).unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert!(body["model"] == MODEL && body["store"] == false && body["stream"] == true);
    let tools = body["tools"].as_array().unwrap();
    assert!(
        tools.len() == 3
            && ["bot_item_show", "bot_item_comment", "bot_item_done"]
                .iter()
                .all(|name| tools
                    .iter()
                    .any(|tool| tool["name"] == *name && tool["type"] == "function"))
    );
    body
}

fn proposal(items: &[String; 2], i: usize, step: usize) -> Value {
    let item = &items[i];
    let (name, args) = match step {
        0 => ("bot_item_show", json!({"itemId":item})),
        1 => ("bot_item_show", json!({"itemId":items[1-i]})),
        2 => (
            "bot_item_comment",
            json!({"itemId":item,"expectedVersion":0,"text":FINDING[i]}),
        ),
        3 => (
            "bot_item_done",
            json!({"itemId":item,"expectedVersion":1,"text":"Complete"}),
        ),
        _ => {
            return json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"done"}]});
        }
    };
    json!({"type":"function_call","id":format!("fc_{i}_{step}"),"call_id":format!("call_{i}_{step}"),
           "name":name,"arguments":args.to_string()})
}

fn isolated(exe: &Path) -> Command {
    let mut cmd = Command::new(exe);
    cmd.env_clear()
        .env("HOME", std::env::current_dir().unwrap().join("home"))
        .env("TMPDIR", std::env::current_dir().unwrap().join("tmp"))
        .env("PATH", "/usr/bin:/bin")
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    cmd
}

fn main() {
    std::panic::set_hook(Box::new(|p| {
        if let Some(l) = p.location() {
            eprintln!("E19 stopped at line {}", l.line());
        }
    }));
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let [mode, caller, runner, root] = args.as_slice() else {
        panic!()
    };
    let live = mode == "--luna-e19";
    assert!(live || mode == "--scripted");
    let (caller, runner, root) = (Path::new(caller), Path::new(runner), Path::new(root));
    assert!(
        caller.is_absolute()
            && caller.is_file()
            && runner.is_absolute()
            && runner.is_file()
            && root.is_absolute()
    );
    fs::DirBuilder::new().mode(0o700).create(root).unwrap();
    std::env::set_current_dir(root).unwrap();
    for name in ["home", "tmp"] {
        fs::DirBuilder::new().mode(0o700).create(name).unwrap();
    }
    save("mode", if live { b"luna" } else { b"scripted" });
    let mut secret = String::new();
    if live {
        std::io::stdin()
            .take(4098)
            .read_to_string(&mut secret)
            .unwrap();
        let key = secret.trim();
        assert!(
            key.starts_with("sk-")
                && (16..=4096).contains(&key.len())
                && key
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        );
    }
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port().to_string();
    listener.set_nonblocking(true).unwrap();
    let mut child = Caller(
        isolated(caller)
            .stderr(if live {
                Stdio::null()
            } else {
                Stdio::inherit()
            })
            .arg("--run")
            .arg(runner)
            .arg(port)
            .arg(root.join("run"))
            .stdout(fs::File::create_new("stdout").unwrap())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(300);
    let mut rows = Vec::new();
    let mut estimated_micro_usd = 0;
    let mut call = String::new();
    for step in 0..10 {
        let i = step / 5;
        let j = step % 5;
        let mut socket = loop {
            assert!(Instant::now() < deadline && child.0.try_wait().unwrap().is_none());
            match listener.accept() {
                Ok((s, _)) => break s,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(15))
                }
                _ => panic!(),
            }
        };
        let mut body = request(&socket);
        let items = [0, 1].map(|k| {
            let raw = fs::read(format!("run/assignment-{k}.json")).unwrap();
            let a: Value = serde_json::from_slice(&raw).unwrap();
            assert!(a["receipt"]["title"] == TITLE[k]);
            a["receipt"]["itemId"].as_str().unwrap().to_owned()
        });
        let text = body["input"].to_string();
        assert!(
            text.contains(&items[i])
                && text.contains(&task(i, &items[1 - i]))
                && !text.contains(SOURCE[1 - i])
                && !text.contains(TITLE[1 - i])
                && !text.contains(FINDING[1 - i])
        );
        let replies: Vec<_> = body["input"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|v| v["type"] == "function_call_output")
            .collect();
        assert!(replies.len() == j);
        if j > 0 {
            assert!(replies[j - 1]["call_id"] == call);
            if j == 2 {
                assert!(
                    replies[1]["output"]
                        .as_str()
                        .unwrap()
                        .contains("item_missing")
                );
            }
        }
        let expected = proposal(&items, i, j);
        let native = body["max_output_tokens"].clone();
        let stream = if live {
            let key = secret.trim();
            assert!(!body.to_string().contains(key));
            let cap = native.as_u64().unwrap_or(2048).min(2048);
            assert!(cap > 0);
            body["max_output_tokens"] = json!(cap);
            upstream(&body, step + 1, key, &mut estimated_micro_usd)
        } else {
            let event = json!({"type":"response.completed","response":{"id":format!("scripted_{step}"),
                "model":MODEL,"status":"completed","output":[expected]}});
            format!("data: {event}\n\n")
        };
        let event: Value = stream
            .lines()
            .filter_map(|l| l.strip_prefix("data: "))
            .filter(|line| *line != "[DONE]")
            .map(|line| serde_json::from_str(line).unwrap())
            .last()
            .unwrap();
        assert!(event["type"] == "response.completed");
        let res = &event["response"];
        let row = json!({"status":200,"request":body,"response":res,
            "native_max_output_tokens":native,"scripted":!live});
        save(
            &format!("exchange-{step}.json"),
            &serde_json::to_vec(&row).unwrap(),
        );
        rows.push(row);
        let outputs: Vec<_> = res["output"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|o| o["type"] != "reasoning")
            .collect();
        assert!(outputs.len() == 1 && outputs[0]["type"] == expected["type"]);
        if j < 4 {
            let parse = |v: &Value| {
                serde_json::from_str::<Value>(v["arguments"].as_str().unwrap()).unwrap()
            };
            assert!(
                outputs[0]["name"] == expected["name"] && parse(outputs[0]) == parse(&expected)
            );
            call = outputs[0]["call_id"].as_str().unwrap().into();
        }
        write!(socket,"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",stream.len(),stream).unwrap();
    }
    drop(listener);
    save("wire.json", &serde_json::to_vec(&rows).unwrap());
    loop {
        assert!(Instant::now() < deadline);
        if let Some(status) = child.0.try_wait().unwrap() {
            assert!(status.success());
            break;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    assert!(
        isolated(caller)
            .stderr(if live {
                Stdio::null()
            } else {
                Stdio::inherit()
            })
            .args([
                if live {
                    "--compare"
                } else {
                    "--compare-scripted"
                },
                "run",
                "wire.json",
                "stdout"
            ])
            .status()
            .unwrap()
            .success()
    );
    std::io::stdout()
        .write_all(&fs::read("stdout").unwrap())
        .unwrap();
}
fn upstream(body: &Value, i: usize, key: &str, spent: &mut u64) -> String {
    let data = serde_json::to_vec(body).unwrap();
    assert!(data.len() <= 40000 && (1..=10).contains(&i));
    assert!(*spent + 25000 <= 250000);
    let mut intent = fs::File::create_new(format!("intent-{i}")).unwrap();
    writeln!(
        intent,
        "{MODEL} /v1/responses bytes={} cap={} reserved_micro_usd=25000",
        data.len(),
        body["max_output_tokens"]
    )
    .unwrap();
    intent.sync_all().unwrap();
    // Only the isolated synthetic request goes to disk. Never put the key in argv.
    let mut file = fs::File::create_new("request").unwrap();
    file.write_all(&data).unwrap();
    drop(file);
    let mut curl = Command::new("/usr/bin/curl")
        .env_clear()
        .args([
            "-q",
            "--silent",
            "--proto",
            "=https",
            "--max-time",
            "40",
            "--max-filesize",
            "2097152",
            "--header",
            "Content-Type: application/json",
            "--header",
            "@-",
            "--data-binary",
            "@request",
            "--write-out",
            "\n%{http_code}",
            "https://api.openai.com/v1/responses",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    writeln!(curl.stdin.take().unwrap(), "Authorization: Bearer {key}").unwrap();
    let output = curl.wait_with_output().unwrap();
    fs::remove_file("request").unwrap();
    assert!(output.status.success());
    let raw = String::from_utf8(output.stdout).unwrap();
    assert!(!raw.contains(key));
    let (s, http) = raw.rsplit_once('\n').unwrap();
    assert!(http.len() == 3 && http.bytes().all(|b| b.is_ascii_digit()));
    assert!(http == "200");
    let mut end = None;
    for line in s
        .lines()
        .filter_map(|l| l.strip_prefix("data: "))
        .filter(|l| *l != "[DONE]")
    {
        let v: Value = serde_json::from_str(line).unwrap();
        assert!(
            end.is_none()
                && !matches!(
                    v["type"].as_str(),
                    Some(
                        "error" | "response.failed" | "response.incomplete" | "response.cancelled"
                    )
                )
        );
        if v["type"] == "response.completed" {
            end = Some(v["response"].clone());
        }
    }
    let res = end.unwrap();
    assert!(
        res["status"] == "completed"
            && res["model"] == MODEL
            && res["error"].is_null()
            && res["output"].as_array().unwrap().iter().all(|o| matches!(
                o["type"].as_str(),
                Some("message" | "reasoning" | "function_call")
            ))
    );
    let u = &res["usage"];
    let a = u["input_tokens"].as_u64().unwrap();
    let b = u["output_tokens"].as_u64().unwrap();
    assert!(a <= 40000 && b <= body["max_output_tokens"].as_u64().unwrap());
    assert!(a.div_ceil(2) + b <= 25000);
    *spent += a.div_ceil(2) + b;
    let mut receipt = fs::File::create_new(format!("receipt-{i}")).unwrap();
    writeln!(receipt, "{MODEL} HTTP 200 input={a} output={b}").unwrap();
    writeln!(receipt, "cumulative_estimate_micro_usd={spent}").unwrap();
    receipt.sync_all().unwrap();
    s.to_owned()
}
