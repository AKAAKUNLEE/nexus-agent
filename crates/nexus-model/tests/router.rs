//! 三层路由集成测试⑧–⑯（mock HTTP 服务器 + 内存审计账本，全离线）。

mod common;

use std::sync::Arc;

use common::{MockResponse, MockServer};
use nexus_model::config::ModelConfig;
use nexus_model::cost::{Price, PriceTable};
use nexus_model::provider::Tier;
use nexus_model::router::{AUDIT_MODEL_CALL, AUDIT_MODEL_FALLBACK, Router};
use nexus_model::{ChatMessage, ChatRequest, ModelError};
use nexus_protocol::Privacy;
use nexus_store::Store;

fn ok_body(model: &str) -> String {
    format!(
        r#"{{"model":"{model}","choices":[{{"message":{{"role":"assistant","content":"ok"}},"finish_reason":"stop"}}],"usage":{{"prompt_tokens":10,"completion_tokens":5}}}}"#
    )
}

fn store() -> Arc<Store> {
    Arc::new(Store::open_in_memory().expect("store"))
}

fn req(privacy: Privacy) -> ChatRequest {
    ChatRequest::new(privacy, vec![ChatMessage::user("hi")])
}

/// 动态构造配置 TOML（明文 api_key，避免 env 依赖）。
fn make_config(
    local: Option<String>,
    byok: Vec<(String, String)>,
    platform: Option<(String, bool)>,
) -> ModelConfig {
    let mut toml = String::new();
    if let Some(url) = &local {
        toml.push_str(&format!(
            "[local]\nenabled = true\nbase_url = \"{url}\"\nmodel = \"local-model\"\n\n"
        ));
    }
    for (name, url) in &byok {
        toml.push_str(&format!(
            "[[byok]]\nname = \"{name}\"\nprotocol = \"openai\"\nbase_url = \"{url}\"\napi_key = \"sk-test\"\nmodel = \"byok-model\"\n\n"
        ));
    }
    if let Some((url, enabled)) = &platform {
        toml.push_str(&format!(
            "[platform]\nenabled = {enabled}\nbase_url = \"{url}\"\napi_key = \"sk-platform\"\nmodel = \"platform-model\"\n\n"
        ));
    }
    ModelConfig::from_toml_str(&toml).expect("config parse")
}

/// 已释放的临时端口：连接必被拒绝（模拟端点不可达）。
fn dead_url() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    drop(listener);
    format!("http://127.0.0.1:{port}/v1")
}

/// ⑧ privacy=Local 只调本地（byok/platform mock 请求数 = 0）。
#[test]
fn test08_local_privacy_only_local() {
    let local = MockServer::start(|_| MockResponse::json(200, ok_body("m-local")));
    let byok = MockServer::start(|_| MockResponse::json(200, ok_body("m-byok")));
    let plat = MockServer::start(|_| MockResponse::json(200, ok_body("m-plat")));
    let cfg = make_config(
        Some(local.url.clone()),
        vec![("b1".to_owned(), byok.url.clone())],
        Some((plat.url.clone(), true)),
    );
    let router = Router::new(&cfg, Some(store()), PriceTable::with_defaults()).unwrap();

    let result = router.chat(&req(Privacy::Local), None).unwrap();
    assert_eq!(result.tier, Tier::Local);
    assert_eq!(result.provider.as_str(), "local");
    assert_eq!(local.request_count(), 1);
    assert_eq!(byok.request_count(), 0);
    assert_eq!(plat.request_count(), 0);
}

/// ⑨ privacy=Byok byok 优先；端点拒连 → 降级 local 成功 + model_fallback 审计。
#[test]
fn test09_byok_unreachable_falls_back_to_local() {
    let local = MockServer::start(|_| MockResponse::json(200, ok_body("m-local")));
    let dead = dead_url();
    let cfg = make_config(Some(local.url.clone()), vec![("b1".to_owned(), dead)], None);
    let st = store();
    let router = Router::new(&cfg, Some(Arc::clone(&st)), PriceTable::with_defaults()).unwrap();

    let result = router.chat(&req(Privacy::Byok), None).unwrap();
    assert_eq!(result.tier, Tier::Local);
    assert_eq!(local.request_count(), 1);

    let calls = st.query_audit(None, Some(AUDIT_MODEL_CALL), 100).unwrap();
    assert_eq!(calls.len(), 2, "失败 + 成功各一条");
    assert_eq!(calls[0].payload["tier"], "byok");
    assert_eq!(calls[0].payload["ok"], false);
    assert_eq!(calls[1].payload["tier"], "local");
    assert_eq!(calls[1].payload["ok"], true);

    let fallbacks = st
        .query_audit(None, Some(AUDIT_MODEL_FALLBACK), 100)
        .unwrap();
    assert_eq!(fallbacks.len(), 1);
    assert_eq!(fallbacks[0].payload["from_tier"], "byok");
    assert_eq!(fallbacks[0].payload["from_provider"], "b1");
    assert_eq!(fallbacks[0].payload["to_tier"], "local");
    assert_eq!(fallbacks[0].payload["to_provider"], "local");
}

/// ⑩ byok 500 → 降级 local 成功。
#[test]
fn test10_byok_500_falls_back() {
    let local = MockServer::start(|_| MockResponse::json(200, ok_body("m-local")));
    let byok = MockServer::start(|_| MockResponse::json(500, r#"{"error":"boom"}"#));
    let cfg = make_config(
        Some(local.url.clone()),
        vec![("b1".to_owned(), byok.url.clone())],
        None,
    );
    let st = store();
    let router = Router::new(&cfg, Some(Arc::clone(&st)), PriceTable::with_defaults()).unwrap();

    let result = router.chat(&req(Privacy::Byok), None).unwrap();
    assert_eq!(result.tier, Tier::Local);
    assert_eq!(byok.request_count(), 1);
    assert_eq!(local.request_count(), 1);
    let fallbacks = st
        .query_audit(None, Some(AUDIT_MODEL_FALLBACK), 100)
        .unwrap();
    assert_eq!(fallbacks.len(), 1);
    assert!(
        fallbacks[0].payload["reason"]
            .as_str()
            .unwrap()
            .contains("Http(500)")
    );
}

/// ⑪ byok 400 → 立即失败（local 未被调用，无 fallback 审计）。
#[test]
fn test11_byok_400_fails_fast() {
    let local = MockServer::start(|_| MockResponse::json(200, ok_body("m-local")));
    let byok = MockServer::start(|_| MockResponse::json(400, r#"{"error":"bad"}"#));
    let cfg = make_config(
        Some(local.url.clone()),
        vec![("b1".to_owned(), byok.url.clone())],
        None,
    );
    let st = store();
    let router = Router::new(&cfg, Some(Arc::clone(&st)), PriceTable::with_defaults()).unwrap();

    let err = router
        .chat(&req(Privacy::Byok), None)
        .expect_err("400 must fail");
    assert!(matches!(err, ModelError::Http(_)), "got {err:?}");
    assert_eq!(local.request_count(), 0, "400 不降级");
    let fallbacks = st
        .query_audit(None, Some(AUDIT_MODEL_FALLBACK), 100)
        .unwrap();
    assert!(fallbacks.is_empty());
}

/// ⑫ platform 关闭 + privacy=Cloud → 链从 byok 起。
#[test]
fn test12_platform_disabled_cloud_starts_byok() {
    let local = MockServer::start(|_| MockResponse::json(200, ok_body("m-local")));
    let byok = MockServer::start(|_| MockResponse::json(200, ok_body("m-byok")));
    let plat = MockServer::start(|_| MockResponse::json(200, ok_body("m-plat")));
    let cfg = make_config(
        Some(local.url.clone()),
        vec![("b1".to_owned(), byok.url.clone())],
        Some((plat.url.clone(), false)),
    );
    let router = Router::new(&cfg, Some(store()), PriceTable::with_defaults()).unwrap();

    let result = router.chat(&req(Privacy::Cloud), None).unwrap();
    assert_eq!(result.tier, Tier::Byok);
    assert_eq!(plat.request_count(), 0, "关闭的平台层不被调用");
    assert_eq!(byok.request_count(), 1);
    assert_eq!(local.request_count(), 0);
}

/// ⑬ force_tier 显式指定层作为起点；privacy 硬约束下强制链外层次 → NoProvider。
#[test]
fn test13_force_tier() {
    let local = MockServer::start(|_| MockResponse::json(200, ok_body("m-local")));
    let byok = MockServer::start(|_| MockResponse::json(200, ok_body("m-byok")));
    let plat = MockServer::start(|_| MockResponse::json(200, ok_body("m-plat")));
    let cfg = make_config(
        Some(local.url.clone()),
        vec![("b1".to_owned(), byok.url.clone())],
        Some((plat.url.clone(), true)),
    );
    let router = Router::new(&cfg, Some(store()), PriceTable::with_defaults()).unwrap();

    // Cloud 默认链 platform→byok→local；force Byok 提到链首
    let result = router.chat(&req(Privacy::Cloud), Some(Tier::Byok)).unwrap();
    assert_eq!(result.tier, Tier::Byok);
    assert_eq!(byok.request_count(), 1);
    assert_eq!(plat.request_count(), 0);
    assert_eq!(local.request_count(), 0);

    // force Local
    let result = router
        .chat(&req(Privacy::Cloud), Some(Tier::Local))
        .unwrap();
    assert_eq!(result.tier, Tier::Local);
    assert_eq!(local.request_count(), 1);

    // Local 硬约束 + force 链外的 Byok → NoProvider
    let err = router
        .chat(&req(Privacy::Local), Some(Tier::Byok))
        .expect_err("force tier outside privacy chain must fail");
    assert!(matches!(err, ModelError::NoProvider(_)), "got {err:?}");
}

/// ⑭ 全层不可用 → NoProvider 消息含各 provider 跳过原因。
#[test]
fn test14_no_provider_lists_reasons() {
    let toml = r#"
[[byok]]
name = "no-key"
base_url = "https://api.example.com/v1"

[platform]
enabled = false
base_url = "https://gw.example.com/v1"
api_key = "sk-x"
"#;
    let cfg = ModelConfig::from_toml_str(toml).unwrap();
    let router = Router::new(&cfg, None, PriceTable::with_defaults()).unwrap();

    let err = router
        .chat(&req(Privacy::Byok), None)
        .expect_err("must fail");
    let ModelError::NoProvider(msg) = &err else {
        panic!("expected NoProvider, got {err:?}");
    };
    assert!(msg.contains("byok:no-key"), "{msg}");
    assert!(msg.contains("missing API key"), "{msg}");
    assert!(msg.contains("platform"), "{msg}");
}

/// ⑮ model_call 字段完整（含 domain 提取、usage、cost、price_known）。
#[test]
fn test15_model_call_audit_fields() {
    let byok = MockServer::start(|_| MockResponse::json(200, ok_body("m1")));
    let byok_url = byok.url.clone();
    let cfg = make_config(None, vec![("b1".to_owned(), byok_url.clone())], None);
    let st = store();
    let mut price = PriceTable::with_defaults();
    price.insert(
        "m1",
        Price {
            per_1m_input: 1_000_000,
            per_1m_output: 2_000_000,
        },
    );
    let router = Router::new(&cfg, Some(Arc::clone(&st)), price).unwrap();

    let result = router.chat(&req(Privacy::Byok), None).unwrap();

    let calls = st.query_audit(None, Some(AUDIT_MODEL_CALL), 100).unwrap();
    assert_eq!(calls.len(), 1);
    let p = &calls[0].payload;
    assert_eq!(p["tier"], "byok");
    assert_eq!(p["provider"], "b1");
    assert_eq!(p["model"], "m1");
    assert_eq!(p["base_url"], byok_url);
    assert_eq!(p["domain"], "127.0.0.1", "域名提取（数据主权）");
    assert_eq!(p["ok"], true);
    assert!(p["latency_ms"].is_number());
    assert_eq!(p["tokens_in"], 10);
    assert_eq!(p["tokens_out"], 5);
    assert_eq!(p["price_known"], true);
    assert_eq!(p["cost_micros"], 10 + 10); // 10*1M/1M + 5*2M/1M
    assert_eq!(result.cost_micros, 20);
    assert_eq!(calls[0].actor.as_deref(), Some("router"));
}

/// ⑯ 账本对账：audit 中成功调用 cost_micros 之和 == Router 返回累计值。
#[test]
fn test16_cost_ledger_reconciliation() {
    let local = MockServer::start(|_| MockResponse::json(200, ok_body("m-local")));
    let byok = MockServer::start(|_| MockResponse::json(200, ok_body("m1")));
    let plat_bad = MockServer::start(|_| MockResponse::json(500, r#"{"error":"down"}"#));
    let cfg = make_config(
        Some(local.url.clone()),
        vec![("b1".to_owned(), byok.url.clone())],
        Some((plat_bad.url.clone(), true)),
    );
    let st = store();
    let mut price = PriceTable::with_defaults();
    price.insert(
        "m1",
        Price {
            per_1m_input: 1_000_000,
            per_1m_output: 2_000_000,
        },
    ); // cost 20
    price.insert(
        "m-local",
        Price {
            per_1m_input: 500_000,
            per_1m_output: 1_000_000,
        },
    ); // cost 10
    let router = Router::new(&cfg, Some(Arc::clone(&st)), price).unwrap();

    let mut total = 0u64;
    // 1: Byok → m1（20）
    total += router.chat(&req(Privacy::Byok), None).unwrap().cost_micros;
    // 2: Byok 再次 → m1（20）
    total += router.chat(&req(Privacy::Byok), None).unwrap().cost_micros;
    // 3: Local → m-local（10）
    total += router.chat(&req(Privacy::Local), None).unwrap().cost_micros;
    // 4: Cloud → platform 500 → 降级 byok m1（20）
    total += router.chat(&req(Privacy::Cloud), None).unwrap().cost_micros;
    assert_eq!(total, 70);

    let calls = st.query_audit(None, Some(AUDIT_MODEL_CALL), 1000).unwrap();
    assert_eq!(calls.len(), 5, "4 次成功 + 1 次 platform 失败");
    let ledger: u64 = calls
        .iter()
        .filter(|e| e.payload["ok"] == true)
        .map(|e| e.payload["cost_micros"].as_u64().unwrap())
        .sum();
    assert_eq!(ledger, total, "账本对账：audit 求和 == Router 累计");
    // 失败调用入账 cost=0（不污染对账）
    assert!(
        calls
            .iter()
            .any(|e| e.payload["ok"] == false && e.payload["cost_micros"] == 0)
    );
}
