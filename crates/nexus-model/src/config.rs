//! 模型配置加载：TOML → 校验/归一化后的配置；API key 解析（env 优先、明文兜底）。
//!
//! 安全约束：`api_key` 字段在 `Debug` 输出一律掩码，
//! 确保配置对象被记录到日志/审计时不会泄露 key 明文。

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::cost::Price;
use crate::error::{ModelError, Result};
use crate::provider::Protocol;

/// 默认配置文件路径（相对工作目录）；`NEXUS_CONFIG` 环境变量可覆盖完整路径。
pub const DEFAULT_CONFIG_PATH: &str = "Config/model.toml";

/// 配置路径：`NEXUS_CONFIG` 环境变量优先，否则 [`DEFAULT_CONFIG_PATH`]。
pub fn default_config_path() -> PathBuf {
    std::env::var_os("NEXUS_CONFIG")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_CONFIG_PATH))
}

/// 本地层 provider（Ollama / llama.cpp / 局域网 Strata 等 OpenAI 兼容端点）。
///
/// key 可选：部分本地端点（如 Strata）需要认证；两个 key 字段都未配置时
/// 为无 key local（Ollama 等），行为向后兼容。
#[derive(Clone, PartialEq, Eq)]
pub struct LocalCfg {
    pub base_url: String,
    /// 解析后的 key（env 优先、明文兜底）；`Debug` 掩码；无 key local 为 `None`。
    pub api_key: Option<String>,
    pub model: Option<String>,
}

impl fmt::Debug for LocalCfg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LocalCfg")
            .field("base_url", &self.base_url)
            .field("api_key", &self.api_key.as_ref().map(|_| MASK))
            .field("model", &self.model)
            .finish()
    }
}

/// BYOK provider（用户自备 key）。`api_key` 为解析后的 key。
#[derive(Clone, PartialEq, Eq)]
pub struct ProviderCfg {
    pub name: String,
    pub protocol: Protocol,
    pub base_url: String,
    /// 解析后的 key（env 优先、明文兜底）；`Debug` 掩码。
    pub api_key: String,
    pub model: Option<String>,
}

/// 平台兜底层（仅显式启用时可用；本地版商业边界默认关闭）。
#[derive(Clone, PartialEq, Eq)]
pub struct PlatformCfg {
    pub enabled: bool,
    pub base_url: String,
    /// `Debug` 掩码。
    pub api_key: String,
    pub model: Option<String>,
}

/// 解析时被跳过的 provider 及原因（用于 `NoProvider` 错误消息）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skipped {
    /// 展示名，如 `byok:deepseek` / `local` / `platform`。
    pub name: String,
    pub reason: String,
}

/// 归一化后的模型配置。`byok` 保持配置顺序（即优先级）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelConfig {
    pub local: Option<LocalCfg>,
    pub byok: Vec<ProviderCfg>,
    pub platform: Option<PlatformCfg>,
    pub skipped: Vec<Skipped>,
    /// 价目覆盖（`[prices.<model>]`，按模型名字典序；优先于内置价目）。
    pub prices: Vec<(String, Price)>,
}

/// key 掩码（Debug 输出专用）。
const MASK: &str = "***";

impl fmt::Debug for ProviderCfg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProviderCfg")
            .field("name", &self.name)
            .field("protocol", &self.protocol)
            .field("base_url", &self.base_url)
            .field("api_key", &MASK)
            .field("model", &self.model)
            .finish()
    }
}

impl fmt::Debug for PlatformCfg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PlatformCfg")
            .field("enabled", &self.enabled)
            .field("base_url", &self.base_url)
            .field("api_key", &MASK)
            .field("model", &self.model)
            .finish()
    }
}

// ---------------------------------------------------------------------------
// TOML 原始结构
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize, Default)]
struct RawConfig {
    #[serde(default)]
    local: Option<RawLocal>,
    #[serde(default)]
    byok: Vec<RawProvider>,
    #[serde(default)]
    platform: Option<RawPlatform>,
    /// 价目覆盖表（BTreeMap 保证解析顺序确定）。
    #[serde(default)]
    prices: BTreeMap<String, RawPrice>,
}

#[derive(Debug, Deserialize)]
struct RawPrice {
    /// 每百万输入 token 价目（微美肌）。
    per_1m_input: u64,
    /// 每百万输出 token 价目（微美肌）。
    per_1m_output: u64,
}

#[derive(Debug, Deserialize)]
struct RawLocal {
    /// 缺省启用（本地层是默认能力）。
    #[serde(default = "default_true")]
    enabled: bool,
    base_url: String,
    /// 明文 key（兜底）。
    #[serde(default)]
    api_key: Option<String>,
    /// 环境变量名引用（优先）。
    #[serde(default)]
    api_key_env: Option<String>,
    #[serde(default)]
    model: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawProvider {
    name: String,
    /// `openai`（默认）| `anthropic`
    #[serde(default = "default_protocol")]
    protocol: String,
    base_url: String,
    /// 明文 key（兜底）。
    #[serde(default)]
    api_key: Option<String>,
    /// 环境变量名引用（优先）。
    #[serde(default)]
    api_key_env: Option<String>,
    #[serde(default)]
    model: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawPlatform {
    /// 缺省关闭（本地版商业边界：平台层仅显式开启时可用）。
    #[serde(default)]
    enabled: bool,
    base_url: String,
    #[serde(default)]
    api_key: Option<String>,
    #[serde(default)]
    api_key_env: Option<String>,
    #[serde(default)]
    model: Option<String>,
}

fn default_true() -> bool {
    true
}

fn default_protocol() -> String {
    "openai".to_owned()
}

/// key 解析：`api_key_env` 环境变量优先，明文 `api_key` 兜底。
fn resolve_key(plaintext: Option<&str>, env_name: Option<&str>) -> Option<String> {
    if let Some(name) = env_name
        && let Ok(value) = std::env::var(name)
        && !value.trim().is_empty()
    {
        return Some(value);
    }
    plaintext
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

impl ModelConfig {
    /// 从文件加载配置。
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| ModelError::Config(format!("read config {}: {e}", path.display())))?;
        Self::from_toml_str(&text)
    }

    /// 从默认路径加载（`NEXUS_CONFIG` 或 [`DEFAULT_CONFIG_PATH`]）。
    pub fn load_default() -> Result<Self> {
        Self::load(&default_config_path())
    }

    /// 解析 TOML 文本并归一化：校验 base_url、protocol、key 解析；
    /// 不合法的 provider 跳过并记录原因（不阻断其余层）。
    pub fn from_toml_str(text: &str) -> Result<Self> {
        let raw: RawConfig =
            toml::from_str(text).map_err(|e| ModelError::Config(format!("parse config: {e}")))?;
        let mut skipped = Vec::new();

        let local = match raw.local {
            Some(l) if l.enabled => {
                if l.base_url.trim().is_empty() {
                    skipped.push(Skipped {
                        name: "local".to_owned(),
                        reason: "base_url is empty".to_owned(),
                    });
                    None
                } else {
                    let wants_key = l.api_key.is_some() || l.api_key_env.is_some();
                    match resolve_key(l.api_key.as_deref(), l.api_key_env.as_deref()) {
                        Some(key) => Some(LocalCfg {
                            base_url: l.base_url,
                            api_key: Some(key),
                            model: l.model,
                        }),
                        // 声明了 key 但解析不出：跳过并记录原因（优于运行时裸 401）。
                        None if wants_key => {
                            skipped.push(Skipped {
                                name: "local".to_owned(),
                                reason: match l.api_key_env {
                                    Some(env) => format!(
                                        "missing API key: env var '{env}' is not set and no plaintext key"
                                    ),
                                    None => {
                                        "missing API key: set api_key_env or api_key".to_owned()
                                    }
                                },
                            });
                            None
                        }
                        // 两 key 字段都未配置：无 key local（Ollama 等），向后兼容。
                        None => Some(LocalCfg {
                            base_url: l.base_url,
                            api_key: None,
                            model: l.model,
                        }),
                    }
                }
            }
            Some(_) => {
                skipped.push(Skipped {
                    name: "local".to_owned(),
                    reason: "local tier not enabled".to_owned(),
                });
                None
            }
            None => None,
        };

        let mut byok = Vec::new();
        for p in raw.byok {
            let label = format!("byok:{}", p.name);
            if p.base_url.trim().is_empty() {
                skipped.push(Skipped {
                    name: label,
                    reason: "base_url is empty".to_owned(),
                });
                continue;
            }
            let protocol = match p.protocol.as_str() {
                "openai" => Protocol::Openai,
                "anthropic" => Protocol::Anthropic,
                other => {
                    skipped.push(Skipped {
                        name: label,
                        reason: format!(
                            "unknown protocol '{other}' (supported: openai / anthropic)"
                        ),
                    });
                    continue;
                }
            };
            match resolve_key(p.api_key.as_deref(), p.api_key_env.as_deref()) {
                Some(key) => byok.push(ProviderCfg {
                    name: p.name,
                    protocol,
                    base_url: p.base_url,
                    api_key: key,
                    model: p.model,
                }),
                None => skipped.push(Skipped {
                    name: label,
                    reason: match p.api_key_env {
                        Some(env) => format!(
                            "missing API key: env var '{env}' is not set and no plaintext key"
                        ),
                        None => "missing API key: set api_key_env or api_key".to_owned(),
                    },
                }),
            }
        }

        let platform = match raw.platform {
            Some(p) if p.enabled => {
                if p.base_url.trim().is_empty() {
                    skipped.push(Skipped {
                        name: "platform".to_owned(),
                        reason: "base_url is empty".to_owned(),
                    });
                    None
                } else {
                    match resolve_key(p.api_key.as_deref(), p.api_key_env.as_deref()) {
                        Some(key) => Some(PlatformCfg {
                            enabled: true,
                            base_url: p.base_url,
                            api_key: key,
                            model: p.model,
                        }),
                        None => {
                            skipped.push(Skipped {
                                name: "platform".to_owned(),
                                reason: "missing API key for platform tier".to_owned(),
                            });
                            None
                        }
                    }
                }
            }
            Some(_) => {
                skipped.push(Skipped {
                    name: "platform".to_owned(),
                    reason: "platform tier not enabled (local edition boundary)".to_owned(),
                });
                None
            }
            None => None,
        };

        let prices = raw
            .prices
            .into_iter()
            .map(|(model, p)| {
                (
                    model,
                    Price {
                        per_1m_input: p.per_1m_input,
                        per_1m_output: p.per_1m_output,
                    },
                )
            })
            .collect();

        Ok(ModelConfig {
            local,
            byok,
            platform,
            skipped,
            prices,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 唯一 env 名，避免并行测试互相污染（每个测试用独立的变量名）。
    const ENV_KEY: &str = "NEXUS_T4A_TEST_KEY_X9";
    const ENV_KEY_MASK: &str = "NEXUS_T4A_MASK_KEY_V3";
    const ENV_KEY_PLATFORM: &str = "NEXUS_T4A_PLATFORM_KEY_W7";
    /// 确认不存在的 env 名（缺 key 跳过测试用）。
    const UNSET_ENV: &str = "NEXUS_T4A_DEFINITELY_UNSET_QZ";

    fn set_env(name: &str, value: &str) {
        // edition 2024: set_var 为 unsafe（进程级副作用），测试用唯一变量名隔离。
        unsafe { std::env::set_var(name, value) };
    }

    const FULL_TOML: &str = r#"
[local]
enabled = true
base_url = "http://127.0.0.1:11434/v1"
model = "qwen2.5:7b"

[[byok]]
name = "deepseek"
protocol = "openai"
base_url = "https://api.deepseek.com/v1"
api_key_env = "NEXUS_T4A_TEST_KEY_X9"
model = "deepseek-chat"

[[byok]]
name = "anthropic-official"
protocol = "anthropic"
base_url = "https://api.anthropic.com"
api_key = "sk-ant-plain"
model = "claude-sonnet-4-5"

[platform]
enabled = false
base_url = "https://gateway.example.com/v1"
api_key_env = "NEXUS_PLATFORM_KEY"
model = "nexus-pro"
"#;

    /// ⑰ TOML 解析：local/byok 数组与顺序、env key 解析、明文兜底、platform 缺省关闭。
    #[test]
    fn test17_parses_full_config() {
        set_env(ENV_KEY, "sk-env-resolved");
        let cfg = ModelConfig::from_toml_str(FULL_TOML).expect("parse");

        let local = cfg.local.as_ref().expect("local");
        assert_eq!(local.base_url, "http://127.0.0.1:11434/v1");
        assert_eq!(local.model.as_deref(), Some("qwen2.5:7b"));

        assert_eq!(cfg.byok.len(), 2, "byok 顺序即优先级");
        assert_eq!(cfg.byok[0].name, "deepseek");
        assert_eq!(cfg.byok[0].protocol, Protocol::Openai);
        assert_eq!(cfg.byok[0].api_key, "sk-env-resolved", "env key 优先解析");
        assert_eq!(cfg.byok[1].name, "anthropic-official");
        assert_eq!(cfg.byok[1].protocol, Protocol::Anthropic);
        assert_eq!(cfg.byok[1].api_key, "sk-ant-plain", "明文 key 兜底");

        assert!(cfg.platform.is_none(), "platform enabled=false 不进链");
        assert!(
            cfg.skipped
                .iter()
                .any(|s| s.name == "platform" && s.reason.contains("not enabled")),
            "skipped 记录 platform 关闭原因"
        );
    }

    /// ⑰b 缺 key 的 provider 跳过并记录原因；未知 protocol 跳过；坏 TOML 报错。
    #[test]
    fn test17b_skips_unusable_providers() {
        let toml = format!(
            r#"
[[byok]]
name = "no-key"
base_url = "https://api.example.com/v1"
api_key_env = "{UNSET_ENV}"

[[byok]]
name = "bad-proto"
protocol = "gemini"
base_url = "https://api.example.com/v1"
api_key = "sk-x"

[[byok]]
name = "empty-url"
protocol = "openai"
base_url = ""
api_key = "sk-x"
"#
        );
        let cfg = ModelConfig::from_toml_str(&toml).expect("parse");
        assert!(cfg.byok.is_empty(), "三个 provider 均被跳过");
        assert_eq!(cfg.skipped.len(), 3);
        assert!(cfg.skipped[0].reason.contains(&format!("'{UNSET_ENV}'")));
        assert!(cfg.skipped[1].reason.contains("unknown protocol 'gemini'"));
        assert!(cfg.skipped[2].reason.contains("base_url is empty"));

        let bad = ModelConfig::from_toml_str("this is not toml [[[");
        assert!(matches!(bad, Err(ModelError::Config(_))));
    }

    /// ⑰c platform 显式启用且 key 可解析时进链；local 缺省启用。
    #[test]
    fn test17c_platform_enabled_and_defaults() {
        set_env(ENV_KEY_PLATFORM, "sk-platform");
        let toml = format!(
            r#"
[platform]
enabled = true
base_url = "https://gateway.example.com/v1"
api_key_env = "{ENV_KEY_PLATFORM}"
model = "nexus-pro"
"#
        );
        let cfg = ModelConfig::from_toml_str(&toml).expect("parse");
        assert!(
            cfg.local.is_none(),
            "未配置 local 层时安静跳过，不进 skipped"
        );
        let platform = cfg.platform.as_ref().expect("platform");
        assert!(platform.enabled);
        assert_eq!(platform.api_key, "sk-platform");
        assert_eq!(platform.model.as_deref(), Some("nexus-pro"));
        assert!(cfg.skipped.is_empty());
    }

    /// ⑰d `[prices.<model>]` 价目覆盖解析。
    #[test]
    fn test17d_parses_price_overrides() {
        let toml = r#"
[prices."qwen2.5:7b"]
per_1m_input = 111
per_1m_output = 222

[prices."gpt-4o"]
per_1m_input = 1
per_1m_output = 2
"#;
        let cfg = ModelConfig::from_toml_str(toml).expect("parse");
        assert_eq!(
            cfg.prices,
            vec![
                (
                    "gpt-4o".to_owned(),
                    Price {
                        per_1m_input: 1,
                        per_1m_output: 2
                    }
                ),
                (
                    "qwen2.5:7b".to_owned(),
                    Price {
                        per_1m_input: 111,
                        per_1m_output: 222
                    }
                ),
            ],
            "BTreeMap 字典序"
        );
    }

    /// ⑰e 本地层可选 key：env 解析 / 无 key local 兼容 / 缺 key 跳过 / Debug 掩码。
    #[test]
    fn test17e_local_optional_key() {
        const ENV_LOCAL: &str = "NEXUS_T4A_LOCAL_KEY_K5";

        // 1) env key 解析成功（Strata 场景）。
        set_env(ENV_LOCAL, "sk-strata-local");
        let toml_env = format!(
            r#"
[local]
base_url = "http://192.168.31.212:47832/v1"
api_key_env = "{ENV_LOCAL}"
model = "qwen4-35b-a3b-ud-q6_k_xl"
"#
        );
        let cfg = ModelConfig::from_toml_str(&toml_env).expect("parse");
        let local = cfg.local.as_ref().expect("local with env key");
        assert_eq!(local.api_key.as_deref(), Some("sk-strata-local"));
        assert!(cfg.skipped.is_empty());

        // 2) 两 key 字段都未配置 → 无 key local，不跳过（Ollama 向后兼容）。
        let cfg_nokey = ModelConfig::from_toml_str(
            r#"
[local]
base_url = "http://127.0.0.1:11434/v1"
"#,
        )
        .expect("parse");
        let local = cfg_nokey.local.as_ref().expect("keyless local");
        assert_eq!(local.api_key, None);
        assert!(cfg_nokey.skipped.is_empty());

        // 3) 指定 api_key_env 但未设置 → 跳过 local 并记录原因。
        let toml_missing = format!(
            r#"
[local]
base_url = "http://192.168.31.212:47832/v1"
api_key_env = "{UNSET_ENV}"
"#
        );
        let cfg_missing = ModelConfig::from_toml_str(&toml_missing).expect("parse");
        assert!(cfg_missing.local.is_none(), "缺 key 时 local 应被跳过");
        assert_eq!(cfg_missing.skipped.len(), 1);
        assert!(
            cfg_missing.skipped[0]
                .reason
                .contains(&format!("'{UNSET_ENV}'"))
        );

        // 4) Debug 掩码：不出现 key 明文。
        set_env(ENV_LOCAL, "sk-strata-leak-check");
        let cfg_mask = ModelConfig::from_toml_str(&toml_env).expect("parse");
        let rendered = format!("{cfg_mask:?}");
        assert!(!rendered.contains("sk-strata-leak-check"));
        assert!(!rendered.contains("sk-strata-local"));
        assert!(rendered.contains(MASK));
    }

    /// ⑱ Debug 掩码：任何 Debug/嵌套输出都不含 key 明文。
    ///
    /// 用独立 env 变量名 + 动态 toml，避免与并行测试竞争同一 env。
    #[test]
    fn test18_debug_masks_api_key() {
        set_env(ENV_KEY_MASK, "sk-super-secret-value");
        let toml = format!(
            r#"
[[byok]]
name = "masked"
protocol = "openai"
base_url = "https://api.example.com/v1"
api_key_env = "{ENV_KEY_MASK}"

[[byok]]
name = "plaintext"
protocol = "openai"
base_url = "https://api.example.com/v1"
api_key = "sk-ant-plain"
"#
        );
        let cfg = ModelConfig::from_toml_str(&toml).expect("parse");
        assert_eq!(cfg.byok.len(), 2);

        let rendered = format!("{cfg:?}");
        assert!(
            !rendered.contains("sk-super-secret-value"),
            "Debug 输出泄露 env 解析的 key 明文"
        );
        assert!(!rendered.contains("sk-ant-plain"), "Debug 输出泄露明文 key");
        assert!(rendered.contains(MASK), "掩码应出现在输出中");

        // 单独格式化 provider 结构体同样掩码。
        let one = format!("{:?}", cfg.byok[0]);
        assert!(!one.contains("sk-super-secret-value"));
        assert!(one.contains(MASK));
    }
}
