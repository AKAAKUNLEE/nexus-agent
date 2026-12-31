//! 成本计量：价目表与费用计算。
//!
//! T4 只计量入账（审计 `model_call.cost_micros` + `price_known` 标记），
//! 按预算选层/超额熔断属 T6 runtime 职责。
//! 价目未命中的模型：cost=0 且 `price_known=false`（不阻断调用）。

use std::collections::HashMap;

use crate::types::TokenUsage;

/// 每百万 token 价目（单位：微美肌 micro-USD，1e-6 USD；u64 整数避免浮点）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Price {
    pub per_1m_input: u64,
    pub per_1m_output: u64,
}

#[derive(Debug, Clone, Default)]
pub struct PriceTable {
    /// key 一律小写归一。
    prices: HashMap<String, Price>,
}

/// 每百万 token 的微美肌基数。
const MICRO_PER_UNIT: u64 = 1_000_000;

impl PriceTable {
    /// 内置常见模型参考价目（仅 USD 计价模型；人民币计价/未收录模型
    /// 走「未命中 → cost=0 + price_known=false」语义，可由配置覆盖）。
    pub fn with_defaults() -> Self {
        let mut t = Self::default();
        // OpenAI
        t.insert(
            "gpt-4o",
            Price {
                per_1m_input: 2_500_000,
                per_1m_output: 10_000_000,
            },
        );
        t.insert(
            "gpt-4o-mini",
            Price {
                per_1m_input: 150_000,
                per_1m_output: 600_000,
            },
        );
        // Anthropic
        t.insert(
            "claude-sonnet-4-5",
            Price {
                per_1m_input: 3_000_000,
                per_1m_output: 15_000_000,
            },
        );
        t.insert(
            "claude-3-5-haiku-20241022",
            Price {
                per_1m_input: 800_000,
                per_1m_output: 4_000_000,
            },
        );
        // DeepSeek
        t.insert(
            "deepseek-chat",
            Price {
                per_1m_input: 270_000,
                per_1m_output: 1_100_000,
            },
        );
        t
    }

    /// 设置/覆盖价目（模型名大小写归一）。
    pub fn insert(&mut self, model: impl Into<String>, price: Price) {
        self.prices.insert(model.into().to_ascii_lowercase(), price);
    }

    /// 查价（大小写不敏感精确匹配）。
    pub fn price_for(&self, model: &str) -> Option<Price> {
        self.prices.get(&model.to_ascii_lowercase()).copied()
    }

    /// 计算费用（微美肌）：逐输入/输出分别整数乘除后求和。
    /// 价目未命中返回 `None`（调用方记 cost=0 且 price_known=false）。
    pub fn cost_micros(&self, model: &str, usage: TokenUsage) -> Option<u64> {
        let price = self.price_for(model)?;
        Some(
            usage.input_tokens.saturating_mul(price.per_1m_input) / MICRO_PER_UNIT
                + usage.output_tokens.saturating_mul(price.per_1m_output) / MICRO_PER_UNIT,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn price_lookup_and_cost() {
        let t = PriceTable::with_defaults();

        // 内置命中 + 大小写不敏感
        assert!(t.price_for("gpt-4o").is_some());
        assert_eq!(t.price_for("GPT-4O"), t.price_for("gpt-4o"));

        // 未命中 → None（cost=0 + price_known=false 语义）
        assert!(t.price_for("qwen2.5:7b").is_none());
        assert_eq!(t.cost_micros("qwen2.5:7b", TokenUsage::default()), None);

        // 费用计算：1M in + 1M out = 单价之和；小数 token 向下取整
        let usage = TokenUsage {
            input_tokens: 1_000_000,
            output_tokens: 1_000_000,
        };
        assert_eq!(t.cost_micros("gpt-4o", usage), Some(2_500_000 + 10_000_000));
        let small = TokenUsage {
            input_tokens: 10,
            output_tokens: 5,
        };
        // 10 * 2.5 = 25 → 向下取整 25（2_500_000*10/1e6=25）; 5 * 10 = 50
        assert_eq!(t.cost_micros("gpt-4o", small), Some(25 + 50));

        // 配置覆盖优先
        let mut custom = PriceTable::with_defaults();
        custom.insert(
            "gpt-4o",
            Price {
                per_1m_input: 1,
                per_1m_output: 1,
            },
        );
        assert_eq!(custom.cost_micros("gpt-4o", small), Some(0));
    }
}
