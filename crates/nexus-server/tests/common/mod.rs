//! 阶段二 e2e 共享测试设施：本地 mock OpenAI 端点 + 临时工作区。

#![allow(dead_code)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};

pub const CALC_BUGGY: &str = "def add(a, b):\n    return a - b\n";
pub const CALC_FIXED: &str = "def add(a, b):\n    return a + b\n";
pub const TEST_CALC: &str = "import unittest\nfrom calc import add\n\nclass T(unittest.TestCase):\n    def test_add(self):\n        self.assertEqual(add(1, 2), 3)\n\nif __name__ == '__main__':\n    unittest.main()\n";
pub const VERIFY_ARG: &str = "python -B -m unittest -q";

pub struct MockOpenAi {
    pub port: u16,
    pub calls: Arc<Mutex<Vec<Value>>>,
    _handle: thread::JoinHandle<()>,
}

impl MockOpenAi {
    pub fn start(replies: Vec<Value>) -> Self {
        Self::start_with_delay(replies, Duration::ZERO)
    }

    pub fn start_with_delay(replies: Vec<Value>, delay: Duration) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
        let port = listener.local_addr().unwrap().port();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let calls_clone = Arc::clone(&calls);
        let handle = thread::spawn(move || {
            for (i, reply) in replies.into_iter().enumerate() {
                let (mut stream, _) = match listener.accept() {
                    Ok(pair) => pair,
                    Err(_) => return,
                };
                if !delay.is_zero() {
                    thread::sleep(delay);
                }
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut head = String::new();
                if reader.read_line(&mut head).unwrap_or(0) == 0 {
                    return;
                }
                let mut content_len = 0usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some((k, v)) = line.split_once(':')
                        && k.eq_ignore_ascii_case("content-length")
                    {
                        content_len = v.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0u8; content_len];
                let _ = reader.read_exact(&mut body);
                if let Ok(req) = serde_json::from_slice::<Value>(&body) {
                    calls_clone.lock().unwrap().push(json!({"index": i, "request": req}));
                }
                let payload = reply.to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    payload.len(),
                    payload
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
        });
        Self {
            port,
            calls,
            _handle: handle,
        }
    }
}

pub fn completion(content: &str, tool: Option<(&str, Value)>) -> Value {
    let mut message = json!({"role": "assistant", "content": content});
    if let Some((name, args)) = tool {
        message["tool_calls"] = json!([{
            "id": format!("call_{}", name),
            "type": "function",
            "function": {"name": name, "arguments": args.to_string()}
        }]);
    }
    json!({
        "model": "mock-model",
        "choices": [{"index": 0, "message": message, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 120, "completion_tokens": 30}
    })
}

pub fn standard_script() -> Vec<Value> {
    vec![
        completion("", Some(("fs_read", json!({"path": "calc.py"})))),
        completion("看起来已经修好了\nREVIEW:PASS", None),
        completion(
            "",
            Some(("fs_write", json!({"path": "calc.py", "content": CALC_FIXED}))),
        ),
        completion("已修复 add 并通过单元测试\nREVIEW:PASS", None),
    ]
}

pub fn workspace(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "nexus-stage2-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis()
    ));
    std::fs::create_dir_all(dir.join("Config")).unwrap();
    std::fs::write(dir.join("calc.py"), CALC_BUGGY).unwrap();
    std::fs::write(dir.join("test_calc.py"), TEST_CALC).unwrap();
    std::fs::write(dir.join("CLAUDE.md"), "# 项目规则\nRULE_MARKER: keep tests green\n").unwrap();
    dir
}

pub fn config_at(dir: &Path, port: u16) -> PathBuf {
    let path = dir.join("Config").join("model.toml");
    std::fs::write(
        &path,
        format!(
            "[local]\nenabled = true\nbase_url = \"http://127.0.0.1:{port}/v1\"\nmodel = \"mock-model\"\n"
        ),
    )
    .unwrap();
    path
}

pub fn base_args(dir: &Path, config: &Path, db: &Path) -> Vec<String> {
    vec![
        "--workspace".into(),
        dir.to_string_lossy().into_owned(),
        "--config".into(),
        config.to_string_lossy().into_owned(),
        "--db".into(),
        db.to_string_lossy().into_owned(),
    ]
}

pub fn run_cli(dir: &Path, args: &[String]) -> (i32, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_nexus-server"))
        .args(args)
        .current_dir(dir)
        .output()
        .expect("spawn nexus-server");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

pub fn spawn_server(dir: &Path, args: &[String]) -> std::process::Child {
    Command::new(env!("CARGO_BIN_EXE_nexus-server"))
        .args(args)
        .current_dir(dir)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn nexus-server")
}

/// 读取 `NexusAgent workbench listening on http://127.0.0.1:PORT/` 取得临时端口。
pub fn wait_for_listening_url(child: &mut std::process::Child) -> String {
    let stdout = child.stdout.take().expect("stdout piped");
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line).expect("read stdout");
        assert!(n > 0, "server exited before printing listening URL");
        if let Some(rest) = line
            .trim()
            .strip_prefix("NexusAgent workbench listening on ")
        {
            return rest.trim_end_matches('/').to_owned();
        }
    }
}

pub fn http_json(method: &str, url: &str, body: Option<&Value>) -> (u16, Value) {
    http_json_with_token(method, url, body, None)
}

pub fn http_json_with_token(
    method: &str,
    url: &str,
    body: Option<&Value>,
    token: Option<&str>,
) -> (u16, Value) {
    let mut cmd = Command::new("curl");
    cmd.args(["-s", "-S", "-X", method, "-w", "\n%{http_code}", url]);
    if let Some(t) = token {
        cmd.args(["-H", &format!("Authorization: Bearer {t}")]);
    }
    if let Some(v) = body {
        cmd.args(["-H", "Content-Type: application/json", "--data-binary", &v.to_string()]);
    }
    let out = cmd.output().expect("spawn curl");
    let text = String::from_utf8_lossy(&out.stdout);
    let (payload, code) = text
        .rsplit_once('\n')
        .expect("curl status line");
    (
        code.trim().parse().unwrap_or(0),
        serde_json::from_str(payload).unwrap_or(Value::String(payload.to_owned())),
    )
}

pub fn http_text(url: &str) -> String {
    let out = Command::new("curl")
        .args(["-s", "-S", url])
        .output()
        .expect("spawn curl");
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// 向 stdio 桥发送 NDJSON 帧并收集响应/通知（关闭 stdin 后一次读尽 stdout）。
pub fn run_ndjson(dir: &Path, args: &[String], frames: &[Value]) -> (i32, Vec<Value>, String) {
    use std::io::Write;
    let mut child = Command::new(env!("CARGO_BIN_EXE_nexus-server"))
        .args(args)
        .current_dir(dir)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn nexus-server ide");
    {
        let stdin = child.stdin.take().expect("stdin piped");
        let mut writer = std::io::BufWriter::new(stdin);
        for frame in frames {
            writeln!(writer, "{}", frame).expect("write frame");
        }
        writer.flush().expect("flush frames");
    }
    let out = child.wait_with_output().expect("wait ide bridge");
    let lines = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .collect();
    (
        out.status.code().unwrap_or(-1),
        lines,
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

pub fn wait_until<F>(timeout: Duration, mut pred: F) -> bool
where
    F: FnMut() -> bool,
{
    let deadline = std::time::Instant::now() + timeout;
    while std::time::Instant::now() < deadline {
        if pred() {
            return true;
        }
        thread::sleep(Duration::from_millis(80));
    }
    pred()
}

/// 归一化事件序列：剔除时间戳、序号、审批码与耗时等运行时波动字段，用于跨形态同源回放比对。
pub fn normalize_events(events: &[Value]) -> Vec<Value> {
    events
        .iter()
        .map(|e| {
            json!({
                "kind": e["kind"],
                "payload": scrub(&e["payload"]),
            })
        })
        .collect()
}

fn scrub(v: &Value) -> Value {
    match v {
        Value::Object(map) => Value::Object(
            map.iter()
                .filter(|(k, _)| {
                    !matches!(
                        k.as_str(),
                        "code" | "elapsed_ms" | "ts_ms" | "seq" | "created_ms" | "updated_ms"
                    )
                })
                .map(|(k, val)| {
                    let value = if matches!(k.as_str(), "stderr_tail" | "stdout_tail") {
                        val.as_str()
                            .map(scrub_tail)
                            .map(Value::String)
                            .unwrap_or_else(|| scrub(val))
                    } else {
                        scrub(val)
                    };
                    (k.clone(), value)
                })
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(scrub).collect()),
        other => other.clone(),
    }
}

/// 剔除 Python unittest 输出中的临时工作区绝对路径与耗时。
fn scrub_tail(text: &str) -> String {
    let mut out = String::new();
    for line in text.lines() {
        let mut line = line.to_owned();
        if let (Some(start), Some(end)) = (line.find("File \""), line.find("test_calc.py\""))
            && start + 6 <= end
        {
            line.replace_range(start + 6..end, "<WORKSPACE>/");
        }
        if let Some(pos) = line.find("in 0.") {
            let tail = &line[pos + 5..];
            let digits = tail.bytes().take_while(|b| b.is_ascii_digit()).count();
            if tail.as_bytes().get(digits) == Some(&b's') {
                line.replace_range(pos + 5..pos + 5 + digits, "<T>");
            }
        }
        out.push_str(&line);
        out.push('\n');
    }
    out
}
