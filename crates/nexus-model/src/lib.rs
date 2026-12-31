//! NexusAgent 模型层（T4）：混合三层模型路由。
//!
//! 三层是配置概念（local / byok / platform），provider 是协议实例
//! （OpenAI 兼容 / Anthropic）。Router 按隐私级别构建降级链，
//! 直写审计账本（含目标域名，数据主权要求），只计量成本不熔断
//! （预算强制执行属 T6 runtime 职责）。

pub mod anthropic;
pub mod config;
pub mod cost;
pub mod error;
pub mod openai;
pub mod provider;
pub mod router;
pub mod sse;
pub mod types;

pub use anthropic::AnthropicProvider;
pub use config::{
    DEFAULT_CONFIG_PATH, LocalCfg, ModelConfig, PlatformCfg, ProviderCfg, Skipped,
    default_config_path,
};
pub use cost::{Price, PriceTable};
pub use error::{ModelError, Result};
pub use openai::OpenAiProvider;
pub use provider::{ChatProvider, Protocol, ProviderError, ProviderErrorKind, Tier};
pub use router::{AUDIT_MODEL_CALL, AUDIT_MODEL_FALLBACK, ChatResult, Router};
pub use sse::{SseStreamParser, parse_sse};
pub use types::{ChatMessage, ChatRequest, ChatResponse, TokenUsage};
