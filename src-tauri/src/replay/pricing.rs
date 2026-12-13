//! Offline equivalent at standard public text rates, not a historical bill.
//! Sources: https://developers.openai.com/api/docs/models/{model}
//!          https://platform.claude.com/docs/en/about-claude/pricing
use crate::{claude_quota::CacheWrites, token_usage::TokenTotals};
use serde::Serialize;
use std::collections::BTreeMap;

pub const AS_OF: &str = "2026-12-12";

// Milli-USD per million tokens. One token times one rate unit is one nano-USD.
// input, cached read, output (incl. reasoning), short write, long write
type Rates = [u64; 5];

fn rates(provider: &str, model: &str, prompt: u64) -> Option<Rates> {
    // Exact IDs only. Do not guess a provider's model from a prefix, alias or a fallback.
    let rates = match (provider, model) {
        ("codex", id) => match id {
            "gpt-6.2-astra" => [8000, 400, 40000, 10000, 20000],
            "gpt-6.2-sol" => [2000, 100, 10000, 2500, 5000],
            "gpt-6.1-sol" => [2000, 100, 10000, 2500, 2500],
            "gpt-6-astra" => [10000, 1000, 50000, 12500, 12500],
            "gpt-6-sol" => [2000, 200, 10000, 2500, 2500],
            "gpt-5.6-sol" => [5000, 500, 30000, 6250, 6250],
            "gpt-5.5" => [5000, 500, 30000, 0, 0],
            "gpt-5.4" => [2500, 250, 15000, 0, 0],
            "gpt-5.4-mini" => [750, 75, 4500, 0, 0],
            "gpt-5.3-codex" | "gpt-5.2-codex" | "gpt-5.2" => [1750, 175, 14000, 0, 0],
            "gpt-5.1-codex-max" | "gpt-5-codex" => [1250, 125, 10000, 0, 0],
            _ => return None,
        },
        ("claude", id) => match id {
            "claude-opus-5-5" => [4000, 200, 20000, 5000, 8000],
            "claude-sonnet-5-5" => [2000, 100, 10000, 2500, 4000],
            "claude-opus-5"
            | "claude-opus-4-8"
            | "claude-opus-4-7"
            | "claude-opus-4-6"
            | "claude-opus-4-5"
            | "claude-opus-4-5-20251101" => [5000, 500, 25000, 6250, 10000],
            "claude-sonnet-5" => [2000, 200, 10000, 2500, 4000],
            "claude-sonnet-4-6"
            | "claude-sonnet-4-5"
            | "claude-sonnet-4-5-20250929"
            | "claude-sonnet-4-20250514" => [3000, 300, 15000, 3750, 6000],
            "claude-haiku-4-5" | "claude-haiku-4-5-20251001" => [1000, 100, 5000, 1250, 2000],
            "claude-opus-4-1-20250805" | "claude-opus-4-20250514" => {
                [15000, 1500, 75000, 18750, 30000]
            }
            _ => return None,
        },
        _ => return None,
    };
    if provider == "codex" && prompt > 272_000 {
        // Only apply a long-context multiplier when the model has a documented tier.
        if !model.starts_with("gpt-6") && !matches!(model, "gpt-5.4" | "gpt-5.5" | "gpt-5.6-sol") {
            return None;
        }
        let [input, read, output, short, long] = rates;
        return Some([input * 2, read * 2, output * 3 / 2, short * 2, long * 2]);
    }
    if provider == "claude"
        && prompt > 200_000
        && matches!(
            model,
            "claude-sonnet-4-5" | "claude-sonnet-4-5-20250929" | "claude-sonnet-4-20250514"
        )
    {
        return None;
    }
    Some(rates)
}

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Estimate {
    #[serde(serialize_with = "super::decimal")]
    pub priced_tokens: u64,
    #[serde(serialize_with = "super::decimal")]
    pub unmatched_tokens: u64,
    #[serde(serialize_with = "super::decimal")]
    pub low_nanos: u128,
    #[serde(serialize_with = "super::decimal")]
    pub high_nanos: u128,
    pub lines: BTreeMap<String, Line>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Line {
    rates: Rates,
    // base input, reads, output, short writes, long writes, writes of unknown TTL
    counts: [u64; 6],
    #[serde(serialize_with = "super::decimal")]
    low_nanos: u128,
    #[serde(serialize_with = "super::decimal")]
    high_nanos: u128,
}

impl Estimate {
    pub fn add(&mut self, provider: &str, model: &str, t: &TokenTotals, w: CacheWrites) {
        let prompt = t.input_tokens.saturating_add(t.cached_input_tokens);
        let output = t.output_tokens.saturating_add(t.reasoning_tokens);
        let Some(rates) = rates(provider, model, prompt) else {
            self.unmatched_tokens += t.total_tokens;
            return;
        };
        if t.turns != 1
            || prompt.checked_add(output) != Some(t.total_tokens)
            || w.total > t.input_tokens
            || w.short.saturating_add(w.long) > w.total
            || (w.total > 0 && rates[3] == 0)
        {
            return;
        }
        let counts = [
            t.input_tokens - w.total,
            t.cached_input_tokens,
            output,
            w.short,
            w.long,
            w.total - w.short - w.long,
        ];
        let known = rates
            .iter()
            .zip(counts)
            .map(|(&p, n)| u128::from(p) * u128::from(n))
            .sum::<u128>();
        let low = known + u128::from(counts[5]) * u128::from(rates[3]);
        let high = known + u128::from(counts[5]) * u128::from(rates[4]);
        // Long-context turns get a separate line so every subtotal can be reproduced.
        let key = if provider == "codex" && prompt > 272_000 {
            format!("{model} (>272k)")
        } else {
            model.to_owned()
        };
        let line = self.lines.entry(key).or_insert(Line {
            rates,
            counts: [0; 6],
            low_nanos: 0,
            high_nanos: 0,
        });
        for (dst, n) in line.counts.iter_mut().zip(counts) {
            *dst += n;
        }
        line.low_nanos += low;
        line.high_nanos += high;
        self.priced_tokens += t.total_tokens;
        self.low_nanos += low;
        self.high_nanos += high;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn standard_cost_separates_read_write_and_reasoning_once() {
        let mut e = Estimate::default();
        let t = TokenTotals {
            input_tokens: 1000,
            cached_input_tokens: 2000,
            output_tokens: 200,
            reasoning_tokens: 100,
            total_tokens: 3300,
            turns: 1,
        };
        e.add("codex", "gpt-5.4", &t, CacheWrites::default());
        assert_eq!(
            (e.priced_tokens, e.low_nanos, e.high_nanos),
            (3300, 7_500_000, 7_500_000)
        );
        e.add(
            "claude",
            "claude-sonnet-4-6",
            &t,
            CacheWrites {
                total: 800,
                short: 100,
                long: 200,
            },
        );
        assert_eq!(
            e.low_nanos,
            7_500_000 + 600_000 + 600_000 + 4_500_000 + 600 * 3750 + 200 * 6000
        );
        assert_eq!(e.high_nanos - e.low_nanos, 500 * (6000 - 3750));
        for m in ["gpt-5.4-custom", "codex", "claude-opus-4-6"] {
            e.add("codex", m, &t, CacheWrites::default());
        }
        e.add(
            "claude",
            "claude-sonnet-4-6",
            &t,
            CacheWrites {
                total: 1001,
                ..Default::default()
            },
        );
        assert_eq!(e.priced_tokens, 6600);
    }
    #[test]
    fn sol_versions_have_distinct_read_write_and_long_context_rates() {
        let request = TokenTotals {
            input_tokens: 2000,
            cached_input_tokens: 8000,
            output_tokens: 500,
            reasoning_tokens: 500,
            total_tokens: 11000,
            turns: 1,
        };
        for (id, expected, long_rates) in [
            ("gpt-6.1-sol", 15_300_000, [4000, 200, 15000, 5000, 5000]),
            (
                "gpt-5.6-sol",
                45_250_000,
                [10000, 1000, 45000, 12500, 12500],
            ),
        ] {
            let mut estimate = Estimate::default();
            estimate.add(
                "codex",
                id,
                &request,
                CacheWrites {
                    total: 1000,
                    ..Default::default()
                },
            );
            assert_eq!(
                (estimate.low_nanos, estimate.high_nanos),
                (expected, expected)
            );
            assert_eq!(estimate.priced_tokens, 11000);
            assert_eq!(rates("codex", id, 272_001), Some(long_rates));
        }
    }

    #[test]
    fn long_context_depends_on_the_request_and_not_the_annual_sum() {
        assert_eq!(
            rates("codex", "gpt-6.2-sol", 272000).unwrap(),
            [2000, 100, 10000, 2500, 5000]
        );
        assert_eq!(
            rates("codex", "gpt-6.2-sol", 272001).unwrap(),
            [4000, 200, 15000, 5000, 10000]
        );
    }
}
