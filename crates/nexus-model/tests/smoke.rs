//! 真实联通冒烟测试（`#[ignore]`，手动触发：`cargo test -p nexus-model -- --ignored`）。
//!
//! 环境变量：
//! - `NEXUS_SMOKE_OLLAMA`（默认 `http://127.0.0.1:11434/v1`）本地 Ollama OpenAI 兼容端点
//! - `NEXUS_SMOKE_OLLAMA_MODEL` 可选；未设时自动从 `/api/tags` 选第一个已拉取模型
//! - `NEXUS_SMOKE_BYOK_URL` / `NEXUS_SMOKE_BYOK_KEY` / `NEXUS_SMOKE_BYOK_MODEL`
//!   BYOK 真实端点（三者均必填）
//! - `smoke_config`：无需额外 env，读取仓库根 `Config/model.toml`；
//!   local 层声明的 `api_key_env`（如 `STRATA_API_KEY`）须已设置到环境
//!
//! 常规 `cargo test --workspace` 不触发本文件用例（不依赖外部环境）。
//! 短 prompt + 小 max_tokens 控制费用；平台层无真实端点，协议验证由
//! tests/router.rs 的 mock 测试覆盖。

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use nexus_model::openai::OpenAiProvider;
use nexus_model::provider::{ChatProvider, Tier};
use nexus_model::{AUDIT_MODEL_CALL, ChatMessage, ChatRequest, ModelConfig, PriceTable, Router};
use nexus_protocol::Privacy;
use nexus_store::Store;

/// 单次短调用：断言非空返回并打印用量。
fn run_smoke(provider: &impl ChatProvider, privacy: Privacy, model: Option<&str>) {
    let mut req = ChatRequest::new(
        privacy,
        vec![ChatMessage::user("Reply with exactly one word: OK")],
    );
    req.model = model.map(str::to_owned);
    req.max_tokens = Some(16);
    req.temperature = Some(0.0);

    let resp = provider.chat(&req).expect("smoke chat failed");
    println!(
        "provider={} model={} content={:?} usage={:?}",
        provider.name(),
        resp.model,
        resp.content,
        resp.usage
    );
    assert!(
        !resp.content.trim().is_empty(),
        "smoke response content is empty"
    );
}

/// 本地层：Ollama 真实 chat。
#[test]
#[ignore = "requires local Ollama; run: cargo test -p nexus-model -- --ignored smoke_ollama"]
fn smoke_ollama() {
    let base_url = std::env::var("NEXUS_SMOKE_OLLAMA")
        .unwrap_or_else(|_| "http://127.0.0.1:11434/v1".to_owned());
    let model = match std::env::var("NEXUS_SMOKE_OLLAMA_MODEL") {
        Ok(m) => Some(m),
        Err(_) => fetch_first_ollama_model(&base_url),
    }
    .or_else(|| {
        eprintln!("no model available: set NEXUS_SMOKE_OLLAMA_MODEL or pull a model in Ollama");
        None
    });
    let model = model.expect("cannot determine model (see error above)");

    let provider = OpenAiProvider::new(
        Tier::Local,
        "smoke-ollama",
        &base_url,
        None,
        Some(model.clone()),
        Duration::from_secs(120),
    )
    .expect("build provider");
    run_smoke(&provider, Privacy::Local, Some(&model));
}

/// 从 Ollama 原生端点 /api/tags 取第一个模型（base_url 去掉尾部 /v1 即 origin）。
fn fetch_first_ollama_model(base_url: &str) -> Option<String> {
    let origin = base_url.trim_end_matches('/').trim_end_matches("/v1");
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .ok()?;
    let resp = client
        .get(format!("{origin}/api/tags"))
        .send()
        .ok()?
        .error_for_status()
        .ok()?;
    let json: serde_json::Value = resp.json().ok()?;
    json["models"][0]["name"].as_str().map(str::to_owned)
}

/// BYOK 层：用户自备 key 端点真实 chat（OpenAI 兼容协议）。
#[test]
#[ignore = "requires BYOK credentials; run: cargo test -p nexus-model -- --ignored smoke_byok"]
fn smoke_byok() {
    let url = std::env::var("NEXUS_SMOKE_BYOK_URL").expect("set NEXUS_SMOKE_BYOK_URL");
    let key = std::env::var("NEXUS_SMOKE_BYOK_KEY").expect("set NEXUS_SMOKE_BYOK_KEY");
    let model = std::env::var("NEXUS_SMOKE_BYOK_MODEL").expect("set NEXUS_SMOKE_BYOK_MODEL");

    let provider = OpenAiProvider::new(
        Tier::Byok,
        "smoke-byok",
        &url,
        Some(key),
        Some(model.clone()),
        Duration::from_secs(120),
    )
    .expect("build provider");
    run_smoke(&provider, Privacy::Byok, Some(&model));
}

/// 端到端冒烟：`Config/model.toml` → Router → 真实调用 → 审计校验（数据主权验收）。
///
/// 前置：仓库根存在 `Config/model.toml`；local 层声明的 `api_key_env`
/// （如 `STRATA_API_KEY`）须已设置，否则配置解析会跳过 local 层，
/// 本测试 fail-fast 并打印原因。
#[test]
#[ignore = "requires Config/model.toml + local API key env; run: cargo test -p nexus-model -- --ignored smoke_config"]
fn smoke_config() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../Config/model.toml");
    let config = ModelConfig::load(&path).unwrap_or_else(|e| panic!("load config: {e}"));
    let local = match config.local.as_ref() {
        Some(l) => l,
        None => panic!("local tier unavailable; skipped: {:?}", config.skipped),
    };
    let base_url = local.base_url.clone();
    let api_key = local.api_key.clone();

    // model 为空时兜底自动发现（应对 Strata 换模型/改名）。
    let model = local
        .model
        .clone()
        .filter(|m| !m.trim().is_empty())
        .or_else(|| fetch_first_openai_model(&base_url, api_key.as_deref()))
        .expect("cannot determine model: set [local].model or check GET <base_url>/models");

    let store = Arc::new(Store::open_in_memory().expect("store"));
    let router = Router::new(&config, Some(store.clone()), PriceTable::with_defaults())
        .expect("build router");

    let mut req = ChatRequest::new(
        Privacy::Local,
        vec![ChatMessage::user("Reply with exactly one word: OK")],
    );
    req.model = Some(model.clone());
    req.max_tokens = Some(16);
    req.temperature = Some(0.0);

    let result = router.chat(&req, None).expect("smoke chat failed");
    assert_eq!(
        result.tier,
        Tier::Local,
        "Privacy::Local must route to local tier"
    );
    assert!(
        !result.response.content.trim().is_empty(),
        "smoke response content is empty"
    );
    println!(
        "provider={} model={} content={:?} usage={:?} latency_ms={} cost_micros={}",
        result.provider,
        result.response.model,
        result.response.content,
        result.usage,
        result.latency_ms,
        result.cost_micros
    );

    // 审计校验：model_call ok=true、tier=local、domain=base_url 的 host。
    let entries = store
        .query_audit(None, Some(AUDIT_MODEL_CALL), 10)
        .expect("query audit");
    let entry = entries
        .iter()
        .find(|e| e.kind == AUDIT_MODEL_CALL)
        .expect("model_call audit entry");
    let host = reqwest::Url::parse(&base_url)
        .expect("parse base_url")
        .host_str()
        .expect("base_url host")
        .to_owned();
    assert_eq!(entry.payload["ok"], serde_json::json!(true));
    assert_eq!(entry.payload["tier"], serde_json::json!("local"));
    assert_eq!(
        entry.payload["domain"],
        serde_json::json!(host),
        "audit domain must match base_url host"
    );
}

/// 从 OpenAI 兼容 `/models` 端点取第一个模型 id（base_url 已含 `/v1`）。
fn fetch_first_openai_model(base_url: &str, api_key: Option<&str>) -> Option<String> {
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(8))
        .build()
        .ok()?;
    let mut request = client.get(format!("{}/models", base_url.trim_end_matches('/')));
    if let Some(key) = api_key {
        request = request.bearer_auth(key);
    }
    let json: serde_json::Value = request.send().ok()?.error_for_status().ok()?.json().ok()?;
    json["data"][0]["id"].as_str().map(str::to_owned)
}
