//! 阶段一进程级端到端验收：脚本化本地模型 + 真实工具 + 真实验证命令。
//!
//! 覆盖 Claude Code 式闭环：感知（CLAUDE.md + 工作区地图）→ fs_read 观察
//! → 编辑 fs_write → 验证命令退出码硬判定 → 诊断回喂自修 → REVIEW:PASS 收口，
//! 并检查审计账本、会话记录与审批门禁。

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::thread;

use serde_json::{Value, json};

const CALC_BUGGY: &str = "def add(a, b):\n    return a - b\n";
const CALC_FIXED: &str = "def add(a, b):\n    return a + b\n";
const TEST_CALC: &str = "import unittest\nfrom calc import add\n\nclass T(unittest.TestCase):\n    def test_add(self):\n        self.assertEqual(add(1, 2), 3)\n\nif __name__ == '__main__':\n    unittest.main()\n";

struct MockOpenAi {
    port: u16,
    calls: Arc<Mutex<Vec<Value>>>,
    _handle: thread::JoinHandle<()>,
}

impl MockOpenAi {
    fn start(replies: Vec<Value>) -> Self {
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

fn completion(content: &str, tool: Option<(&str, Value)>) -> Value {
    let mut message = json!({"role": "assistant", "content": content});
    if let Some((name, args)) = tool {
        message["tool_calls"] = json!([{
            "id": format!("call_{}", name),
            "type": "function",
            "function": {
                "name": name,
                "arguments": args.to_string(),
            }
        }]);
    }
    json!({
        "model": "mock-model",
        "choices": [{"index": 0, "message": message, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 120, "completion_tokens": 30}
    })
}

fn workspace() -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "nexus-stage1-e2e-{}-{}",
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

fn config_at(dir: &Path, port: u16) -> PathBuf {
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

fn run_cli(dir: &Path, config: &Path, args: &[&str]) -> (i32, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_nexus-server"))
        .args(args)
        .env("NEXUS_CONFIG", config)
        .current_dir(dir)
        .output()
        .expect("spawn nexus-server");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn last_json_line(stdout: &str) -> Value {
    stdout
        .lines()
        .rev()
        .find(|l| l.trim().starts_with('{'))
        .and_then(|l| serde_json::from_str(l).ok())
        .expect("final JSON outcome line")
}

#[test]
fn autonomous_loop_reads_edits_verifies_and_self_repairs() {
    let dir = workspace();
    let read_calc = completion(
        "",
        Some((
            "fs_read",
            json!({"path": "calc.py"}),
        )),
    );
    let premature = completion("看起来已经修好了\nREVIEW:PASS", None);
    let write_fix = completion(
        "",
        Some((
            "fs_write",
            json!({"path": "calc.py", "content": CALC_FIXED}),
        )),
    );
    let final_pass = completion("已修复 add 并通过单元测试\nREVIEW:PASS", None);
    let mock = MockOpenAi::start(vec![read_calc, premature, write_fix, final_pass]);
    let config = config_at(&dir, mock.port);
    let db = dir.join("Data").join("nexus.db");
    let db_s = db.to_string_lossy().into_owned();
    let cfg_s = config.to_string_lossy().into_owned();
    let dir_s = dir.to_string_lossy().into_owned();

    let (code, stdout, stderr) = run_cli(
        &dir,
        &config,
        &[
            "run",
            "--goal",
            "fix calc.py so add(1, 2) == 3",
            "--workspace",
            &dir_s,
            "--db",
            &db_s,
            "--config",
            &cfg_s,
            "--verify",
            "python -B -m unittest -q",
            "--approval",
            "always",
            "--yes",
            "--json",
            "--session",
            "e2e-self-repair",
        ],
    );
    assert_eq!(code, 0, "stdout={stdout}\nstderr={stderr}");

    let parsed = last_json_line(&stdout);
    let outcome = &parsed["outcome"];
    assert_eq!(outcome["status"], "done");
    assert_eq!(outcome["evidence"]["passed"], true);
    assert_eq!(outcome["evidence"]["exit_code"], 0);
    assert!(outcome["evidence"]["rounds"].as_u64().unwrap_or(0) >= 1);
    assert_eq!(std::fs::read_to_string(dir.join("calc.py")).unwrap(), CALC_FIXED);

    // 感知注入 + 自修诊断回喂。
    let calls = mock.calls.lock().unwrap();
    assert_eq!(calls.len(), 4);
    let first = &calls[0]["request"]["messages"];
    assert!(first[0]["content"].as_str().unwrap().contains("RULE_MARKER: keep tests green"));
    let third = &calls[2]["request"]["messages"];
    assert!(third
        .as_array()
        .unwrap()
        .iter()
        .any(|m| m["content"].as_str().unwrap_or("").contains("验证未通过")));

    // 审计账本与会话记录落库。
    let (audit_code, audit_out, audit_err) = run_cli(
        &dir,
        &config,
        &[
            "audit",
            "--db",
            &db_s,
            "--session",
            "e2e-self-repair",
            "--limit",
            "200",
        ],
    );
    assert_eq!(audit_code, 0, "stderr={audit_err}");
    let audit: Value = serde_json::from_str(&audit_out).unwrap();
    let kinds: Vec<&str> = audit["entries"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["kind"].as_str())
        .collect();
    assert!(kinds.contains(&"loop_event"));
    assert!(kinds.contains(&"model_call"));
    assert!(kinds.contains(&"tool_call"));
    assert!(kinds.contains(&"approval_requested"));
    assert!(kinds.contains(&"approval_decision"));
    assert!(kinds.contains(&"verification"));
    let event_kinds: Vec<&str> = audit["entries"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["kind"] == "loop_event")
        .filter_map(|e| e["payload"]["kind"].as_str())
        .collect();
    assert!(event_kinds.contains(&"loop_start"));
    assert!(event_kinds.contains(&"loop_end"));
    let verifications: Vec<&Value> = audit["entries"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["kind"] == "verification")
        .collect();
    assert!(verifications.len() >= 2, "expected failed then passed verification");
    assert_eq!(verifications[0]["payload"]["passed"], false);
    assert_eq!(verifications.last().unwrap()["payload"]["passed"], true);

    let (tr_code, tr_out, _) = run_cli(
        &dir,
        &config,
        &[
            "transcript",
            "--db",
            &db_s,
            "--session",
            "e2e-self-repair",
        ],
    );
    assert_eq!(tr_code, 0);
    let tr: Value = serde_json::from_str(&tr_out).unwrap();
    assert!(tr["count"].as_u64().unwrap() > 5);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn denied_approval_blocks_high_risk_tool() {
    let dir = workspace();
    let write_call = completion(
        "",
        Some((
            "fs_write",
            json!({"path": "calc.py", "content": CALC_FIXED}),
        )),
    );
    let final_text = completion("blocked by policy\nREVIEW:PASS", None);
    let mock = MockOpenAi::start(vec![write_call, final_text]);
    let config = config_at(&dir, mock.port);
    let db = dir.join("Data").join("deny.db");
    let db_s = db.to_string_lossy().into_owned();
    let cfg_s = config.to_string_lossy().into_owned();
    let dir_s = dir.to_string_lossy().into_owned();

    let (code, stdout, stderr) = run_cli(
        &dir,
        &config,
        &[
            "run",
            "--goal",
            "modify calc.py",
            "--workspace",
            &dir_s,
            "--db",
            &db_s,
            "--config",
            &cfg_s,
            "--approval",
            "always",
            "--gate",
            "deny",
            "--json",
        ],
    );
    assert_eq!(code, 0, "stdout={stdout}\nstderr={stderr}");
    let parsed = last_json_line(&stdout);
    assert_eq!(parsed["outcome"]["evidence"]["approval_denied"].as_array().unwrap().len(), 1);
    assert_eq!(std::fs::read_to_string(dir.join("calc.py")).unwrap(), CALC_BUGGY);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn doctor_reports_ready_local_provider() {
    let dir = workspace();
    let mock = MockOpenAi::start(vec![]);
    let config = config_at(&dir, mock.port);
    let cfg_s = config.to_string_lossy().into_owned();
    let dir_s = dir.to_string_lossy().into_owned();
    let (code, stdout, _) = run_cli(
        &dir,
        &config,
        &["doctor", "--workspace", &dir_s, "--config", &cfg_s],
    );
    assert_eq!(code, 0);
    let value: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(value["provider_ready"], true);
    assert_eq!(value["protocol_version"], "v2");
    let _ = std::fs::remove_dir_all(&dir);
}
