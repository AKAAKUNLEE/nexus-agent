//! 三层路由器：按隐私级别构建降级链、失败降级、直写审计账本。
//!
//! 路由语义（策划案 L83/L148）：
//! - `Privacy::Local` → 仅本地层（**硬约束，绝不出网**）；
//! - `Privacy::Byok` → byok（配置序）→ local；
//! - `Privacy::Cloud` → platform（仅 enabled）→ byok → local；
//! - `force_tier` 将指定层提到链首（须存在于 privacy 链内），失败仍按链降级；
//! - 降级条件由 [`ProviderErrorKind::can_fallback`] 决定
//!   （网络/超时/限流/5xx/协议失败降级；Http(400) 等立即失败）；
//! - 每次调用写 `model_call` 审计（含目标域名，数据主权要求），
//!   每次降级写 `model_fallback` 审计。

use std::sync::Arc;
use std::time::Instant;

use nexus_protocol::Privacy;
use nexus_store::Store;
use serde_json::{Value, json};

use crate::anthropic::{AnthropicProvider, DEFAULT_TIMEOUT as ANTHROPIC_TIMEOUT};
use crate::config::{ModelConfig, Skipped};
use crate::cost::PriceTable;
use crate::error::{ModelError, Result};
use crate::openai::{DEFAULT_TIMEOUT as OPENAI_TIMEOUT, OpenAiProvider};
use crate::provider::{ChatProvider, Protocol, ProviderError, ProviderErrorKind, Tier};
use crate::types::{ChatRequest, ChatResponse};

/// 审计 kind：单次模型调用。
pub const AUDIT_MODEL_CALL: &str = "model_call";
/// 审计 kind：层级降级。
pub const AUDIT_MODEL_FALLBACK: &str = "model_fallback";
/// 审计 kind：自一致性多候选择优。
pub const AUDIT_SELF_CONSISTENCY: &str = "self_consistency";

/// 路由结果。
#[derive(Debug, Clone)]
pub struct ChatResult {
    pub response: ChatResponse,
    pub tier: Tier,
    pub provider: String,
    /// 归一化 usage（tokens + cost + elapsed），并入终端循环用量账本。
    pub usage: nexus_protocol::Usage,
    pub cost_micros: u64,
    pub latency_ms: u64,
}

/// 三层路由器。`store=None` 时不写审计（纯路由模式）。
pub struct Router {
    local: Vec<Box<dyn ChatProvider>>,
    byok: Vec<Box<dyn ChatProvider>>,
    platform: Vec<Box<dyn ChatProvider>>,
    skipped: Vec<Skipped>,
    store: Option<Arc<Store>>,
    price: PriceTable,
}

impl Router {
    /// 从归一化配置构建。config 层已保证：byok key 可解析、
    /// platform 仅 enabled 时存在；此处按 protocol 实例化 provider。
    pub fn new(config: &ModelConfig, store: Option<Arc<Store>>, price: PriceTable) -> Result<Self> {
        let mut local: Vec<Box<dyn ChatProvider>> = Vec::new();
        if let Some(cfg) = &config.local {
            local.push(Box::new(OpenAiProvider::new(
                Tier::Local,
                "local",
                &cfg.base_url,
                cfg.api_key.clone(),
                cfg.model.clone(),
                OPENAI_TIMEOUT,
            )?));
        }

        let mut byok = Vec::new();
        for cfg in &config.byok {
            let provider: Box<dyn ChatProvider> = match cfg.protocol {
                Protocol::Openai => Box::new(OpenAiProvider::new(
                    Tier::Byok,
                    &cfg.name,
                    &cfg.base_url,
                    Some(cfg.api_key.clone()),
                    cfg.model.clone(),
                    OPENAI_TIMEOUT,
                )?),
                Protocol::Anthropic => Box::new(AnthropicProvider::new(
                    Tier::Byok,
                    &cfg.name,
                    &cfg.base_url,
                    Some(cfg.api_key.clone()),
                    cfg.model.clone(),
                    ANTHROPIC_TIMEOUT,
                )?),
            };
            byok.push(provider);
        }

        let mut platform: Vec<Box<dyn ChatProvider>> = Vec::new();
        if let Some(cfg) = &config.platform {
            // 平台网关为 OpenAI 兼容协议（策划案 T4 范围）。
            platform.push(Box::new(OpenAiProvider::new(
                Tier::Platform,
                "platform",
                &cfg.base_url,
                Some(cfg.api_key.clone()),
                cfg.model.clone(),
                OPENAI_TIMEOUT,
            )?));
        }

        Ok(Self {
            local,
            byok,
            platform,
            skipped: config.skipped.clone(),
            store,
            price,
        })
    }

    /// 执行一次模型调用：按 privacy（+ force_tier）构建链，逐层尝试直到成功。
    pub fn chat(&self, req: &ChatRequest, force_tier: Option<Tier>) -> Result<ChatResult> {
        let session_id = req.session_id.as_deref();
        let chain = self.build_chain(req.privacy, force_tier);
        if chain.is_empty() {
            return Err(ModelError::NoProvider(describe_unavailable(
                req.privacy,
                &self.skipped,
            )));
        }

        let mut idx = 0;
        let mut last_failure: Option<(Tier, String, ProviderError)> = None;

        while idx < chain.len() {
            let (tier, provider) = chain[idx];
            let model = resolved_model(req, provider);
            let start = Instant::now();

            match provider.chat(req) {
                Ok(response) => {
                    let latency_ms = start.elapsed().as_millis() as u64;
                    let tokens = response.usage.unwrap_or_default();
                    // 计费模型名：响应回传的 model 优先，缺省用请求解析值。
                    let billed_model = if response.model.trim().is_empty() {
                        model.clone()
                    } else {
                        response.model.clone()
                    };
                    let price_known = self.price.price_for(&billed_model).is_some();
                    let cost_micros = self.price.cost_micros(&billed_model, tokens).unwrap_or(0);

                    self.audit_call(
                        session_id,
                        tier,
                        provider,
                        &billed_model,
                        true,
                        latency_ms,
                        tokens.input_tokens,
                        tokens.output_tokens,
                        cost_micros,
                        price_known,
                        None,
                    );

                    return Ok(ChatResult {
                        response,
                        tier,
                        provider: provider.name().to_owned(),
                        usage: nexus_protocol::Usage {
                            tokens_in: tokens.input_tokens,
                            tokens_out: tokens.output_tokens,
                            cost_micros,
                            elapsed_ms: latency_ms,
                        },
                        cost_micros,
                        latency_ms,
                    });
                }
                Err(err) => {
                    let latency_ms = start.elapsed().as_millis() as u64;
                    self.audit_call(
                        session_id,
                        tier,
                        provider,
                        &model,
                        false,
                        latency_ms,
                        0,
                        0,
                        0,
                        false,
                        Some(&err),
                    );

                    // 不可降级（如 Http(400)）：立即失败，不换层。
                    if !err.kind.can_fallback() {
                        return Err(map_provider_error(&err));
                    }

                    // 可降级：记录 fallback 审计（指向下一层）后继续。
                    if let Some(&(next_tier, next_provider)) = chain.get(idx + 1) {
                        self.audit_fallback(
                            session_id,
                            tier,
                            provider.name(),
                            next_tier,
                            next_provider.name(),
                            &err,
                        );
                    }
                    last_failure = Some((tier, provider.name().to_owned(), err));
                    idx += 1;
                }
            }
        }

        // 链耗尽：全部失败。
        let (tier, name, err) = last_failure.expect("non-empty chain always records failure");
        Err(exhausted_error(chain.len(), tier, &name, &err))
    }

    /// 当前隐私链是否存在可用 provider（供规划器决定是否尝试 LLM 规划）。
    pub fn has_provider_for(&self, privacy: Privacy) -> bool {
        !self.build_chain(privacy, None).is_empty()
    }

    /// 自一致性多候选择优（M8-C）：在同一隐私链内采样 `candidates` 次，
    /// 按「相同答复多数票 + 完整性得分」择优；usage/cost 汇总计入预算。
    ///
    /// 仅用于无工具调用的终答轮（含工具调用时应走正常 agent 循环），
    /// 且绝不改变隐私链（每次候选仍经 [`Self::chat`] 逐级降级）。
    pub fn chat_consistent(
        &self,
        req: &ChatRequest,
        candidates: usize,
    ) -> Result<ChatResult> {
        let n = candidates.clamp(1, 5);
        if n == 1 {
            return self.chat(req, None);
        }
        let mut results = Vec::with_capacity(n);
        for _ in 0..n {
            results.push(self.chat(req, None)?);
        }

        let mut votes: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
        for r in &results {
            let key = normalize_answer(&r.response.content);
            *votes.entry(key).or_insert(0) += 1;
        }
        let best_idx = results
            .iter()
            .enumerate()
            .max_by(|(i, a), (j, b)| {
                let ka = normalize_answer(&a.response.content);
                let kb = normalize_answer(&b.response.content);
                let sa = answer_quality(&a.response.content)
                    + 3.0 * (*votes.get(&ka).unwrap_or(&1) as f64);
                let sb = answer_quality(&b.response.content)
                    + 3.0 * (*votes.get(&kb).unwrap_or(&1) as f64);
                sa.total_cmp(&sb)
                    .then_with(|| j.cmp(i)) // 平分取较晚（更充分）的候选
            })
            .map(|(i, _)| i)
            .unwrap_or(0);

        let mut chosen = results.remove(best_idx);
        for r in results {
            chosen.usage.tokens_in = chosen.usage.tokens_in.saturating_add(r.usage.tokens_in);
            chosen.usage.tokens_out = chosen.usage.tokens_out.saturating_add(r.usage.tokens_out);
            chosen.usage.cost_micros = chosen.usage.cost_micros.saturating_add(r.usage.cost_micros);
            chosen.usage.elapsed_ms = chosen.usage.elapsed_ms.saturating_add(r.usage.elapsed_ms);
            chosen.cost_micros = chosen.cost_micros.saturating_add(r.cost_micros);
            chosen.latency_ms = chosen.latency_ms.saturating_add(r.latency_ms);
        }
        self.audit(
            req.session_id.as_deref(),
            AUDIT_SELF_CONSISTENCY,
            json!({
                "privacy": format!("{:?}", req.privacy),
                "candidates": n,
                "chosen": best_idx,
                "distinct_answers": votes.len(),
                "tokens_in": chosen.usage.tokens_in,
                "tokens_out": chosen.usage.tokens_out,
                "cost_micros": chosen.cost_micros,
            }),
        );
        Ok(chosen)
    }

    /// 按 privacy 构建 provider 链；`force_tier` 存在时将其提到链首。
    /// 强制层不在 privacy 链内（如 Local 硬约束下 force Byok）→ 空链。
    fn build_chain(
        &self,
        privacy: Privacy,
        force_tier: Option<Tier>,
    ) -> Vec<(Tier, &dyn ChatProvider)> {
        let tier_order: &[Tier] = match privacy {
            Privacy::Local => &[Tier::Local],
            Privacy::Byok => &[Tier::Byok, Tier::Local],
            Privacy::Cloud => &[Tier::Platform, Tier::Byok, Tier::Local],
        };
        let mut chain: Vec<(Tier, &dyn ChatProvider)> = Vec::new();
        for tier in tier_order {
            let list: &[Box<dyn ChatProvider>] = match tier {
                Tier::Local => &self.local,
                Tier::Byok => &self.byok,
                Tier::Platform => &self.platform,
            };
            for p in list {
                chain.push((*tier, p.as_ref()));
            }
        }
        if let Some(force) = force_tier {
            let forced: Vec<(Tier, &dyn ChatProvider)> =
                chain.iter().copied().filter(|(t, _)| *t == force).collect();
            if forced.is_empty() {
                return Vec::new();
            }
            let rest: Vec<(Tier, &dyn ChatProvider)> =
                chain.iter().copied().filter(|(t, _)| *t != force).collect();
            chain = forced.into_iter().chain(rest).collect();
        }
        chain
    }

    fn audit(&self, session_id: Option<&str>, kind: &str, payload: Value) {
        if let Some(store) = &self.store {
            // 审计尽力而为：写失败不阻断模型调用主流程。
            let _ = store.append_audit(kind, session_id, Some("router"), &payload);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn audit_call(
        &self,
        session_id: Option<&str>,
        tier: Tier,
        provider: &dyn ChatProvider,
        model: &str,
        ok: bool,
        latency_ms: u64,
        tokens_in: u64,
        tokens_out: u64,
        cost_micros: u64,
        price_known: bool,
        error: Option<&ProviderError>,
    ) {
        let payload = json!({
            "tier": tier.as_str(),
            "provider": provider.name(),
            "model": model,
            "base_url": provider.base_url(),
            "domain": domain_of(provider.base_url()),
            "ok": ok,
            "latency_ms": latency_ms,
            "tokens_in": tokens_in,
            "tokens_out": tokens_out,
            "cost_micros": cost_micros,
            "price_known": price_known,
            "error": error.map(|e| e.message.clone()),
        });
        self.audit(session_id, AUDIT_MODEL_CALL, payload);
    }

    fn audit_fallback(
        &self,
        session_id: Option<&str>,
        from_tier: Tier,
        from_provider: &str,
        to_tier: Tier,
        to_provider: &str,
        err: &ProviderError,
    ) {
        let payload = json!({
            "from_tier": from_tier.as_str(),
            "from_provider": from_provider,
            "to_tier": to_tier.as_str(),
            "to_provider": to_provider,
            "reason": format!("{:?}", err.kind),
            "error": err.message,
        });
        self.audit(session_id, AUDIT_MODEL_FALLBACK, payload);
    }
}

fn normalize_answer(content: &str) -> String {
    content
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// 完整性启发式：空答/占位符/错误文本降权，适度详尽与明确结论加分。
fn answer_quality(content: &str) -> f64 {
    let trimmed = content.trim();
    if trimmed.is_empty()
        || trimmed.contains("[未支持的消息类型]")
        || trimmed.to_lowercase().starts_with("error:")
    {
        return -10.0;
    }
    let chars = trimmed.chars().count();
    let completeness = (chars as f64 / 200.0).min(2.0);
    let has_verdict = f64::from(
        trimmed.starts_with("REVIEW:PASS") || trimmed.starts_with("REVIEW:REJECT"),
    );
    completeness + has_verdict
}

/// 请求解析后的模型名：请求显式指定优先，否则 provider 默认。
fn resolved_model(req: &ChatRequest, provider: &dyn ChatProvider) -> String {
    req.model
        .clone()
        .filter(|m| !m.trim().is_empty())
        .unwrap_or_else(|| provider.default_model().to_owned())
}

/// 从 base_url 提取目标域名（数据主权审计要求；复用 reqwest 再导出的 Url）。
fn domain_of(base_url: &str) -> Option<String> {
    reqwest::Url::parse(base_url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_owned))
}

fn map_provider_error(err: &ProviderError) -> ModelError {
    match &err.kind {
        ProviderErrorKind::Timeout => ModelError::Timeout(err.message.clone()),
        ProviderErrorKind::Protocol => ModelError::Protocol(err.message.clone()),
        _ => ModelError::Http(err.message.clone()),
    }
}

/// 链耗尽错误：保留最后一次的错误类别，消息附全链失败上下文。
fn exhausted_error(chain_len: usize, tier: Tier, name: &str, err: &ProviderError) -> ModelError {
    let detail = format!(
        "all {chain_len} provider(s) failed; last ({}/{tier}): {}",
        name, err.message
    );
    match &err.kind {
        ProviderErrorKind::Timeout => ModelError::Timeout(detail),
        ProviderErrorKind::Protocol => ModelError::Protocol(detail),
        _ => ModelError::Http(detail),
    }
}

/// NoProvider 消息：privacy 约束 + 配置期跳过原因（如缺 key/未启用）。
fn describe_unavailable(privacy: Privacy, skipped: &[Skipped]) -> String {
    let label = match privacy {
        Privacy::Local => "local",
        Privacy::Byok => "byok",
        Privacy::Cloud => "cloud",
    };
    let mut msg = format!("no providers for privacy '{label}'");
    if !skipped.is_empty() {
        let reasons: Vec<String> = skipped
            .iter()
            .map(|s| format!("{} ({})", s.name, s.reason))
            .collect();
        msg.push_str("; config skipped: ");
        msg.push_str(&reasons.join("; "));
    }
    msg
}
