// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Model prices in USD per million tokens (= micro-dollars per token), used to estimate
//! `cost_micros`. Anthropic and Google (Gemini API) first-party list prices; the Gemini rows
//! are rig-core 0.47.1's catalog (`catalog/models.json`, provider `gcp.gemini`). Update when
//! prices change.

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Price {
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_write: f64,
}

const fn price(input: f64, output: f64, cache_read: f64) -> Price {
    // 5-minute cache writes bill at 1.25x the input price.
    Price {
        input,
        output,
        cache_read,
        cache_write: input * 1.25,
    }
}

/// Gemini caches implicitly: there is no cache-write charge.
const fn gemini(input: f64, output: f64, cache_read: f64) -> Price {
    Price {
        input,
        output,
        cache_read,
        cache_write: input,
    }
}

/// Known first-party model ids and their list prices, newest first.
const PRICES: &[(&str, Price)] = &[
    ("claude-opus-5-5", price(4.0, 20.0, 0.20)),
    ("claude-sonnet-5-5", price(2.0, 10.0, 0.10)),
    ("claude-haiku-5-5", price(0.10, 0.50, 0.01)),
    ("claude-fable-5-2", price(8.0, 40.0, 0.20)),
    ("claude-opus-5", price(5.0, 25.0, 0.50)),
    ("claude-opus-4-8", price(5.0, 25.0, 0.50)),
    ("claude-opus-4-7", price(5.0, 25.0, 0.50)),
    ("claude-opus-4-6", price(5.0, 25.0, 0.50)),
    ("claude-sonnet-5", price(2.0, 10.0, 0.20)),
    ("claude-sonnet-4-6", price(3.0, 15.0, 0.30)),
    ("claude-haiku-4-5", price(1.0, 5.0, 0.10)),
    ("gemini-3.8-flash", gemini(0.75, 3.75, 0.075)),
    ("gemini-3.7-flash", gemini(0.75, 3.75, 0.075)),
    ("gemini-3.5-flash", gemini(1.5, 9.0, 0.15)),
    ("gemini-3.5-flash-lite", gemini(0.30, 2.50, 0.03)),
    // Prompts up to 200k tokens; longer ones bill higher and are underestimated here.
    ("gemini-3.1-pro-preview", gemini(2.0, 12.0, 0.20)),
    ("gemini-2.5-pro", gemini(1.25, 10.0, 0.125)),
    ("gemini-2.5-flash", gemini(0.30, 2.50, 0.03)),
    ("gemini-2.5-flash-lite", gemini(0.10, 0.40, 0.01)),
];

/// Known model ids supported by valerie's gateway.
pub fn known_models() -> impl Iterator<Item = &'static str> {
    PRICES.iter().map(|(id, _)| *id)
}

/// Exact model id → price. Unknown models cost 0 (and are logged by the caller).
pub fn price_for(model: &str) -> Option<Price> {
    PRICES.iter().find(|(id, _)| *id == model).map(|(_, p)| *p)
}

/// Token counts of one call, rig-style: `input` includes cache reads and writes.
#[derive(Debug, Clone, Copy, Default)]
pub struct Tokens {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
}

/// Estimated cost in micro-dollars.
pub fn cost_micros(price: Price, t: Tokens) -> i64 {
    let uncached = t.input.saturating_sub(t.cache_read + t.cache_write);
    let micros = uncached as f64 * price.input
        + t.cache_read as f64 * price.cache_read
        + t.cache_write as f64 * price.cache_write
        + t.output as f64 * price.output;
    micros.round() as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opus_cost() {
        let p = price_for("claude-opus-5-5").unwrap();
        // 1M uncached input + 100k output = $4 + $2
        let c = cost_micros(
            p,
            Tokens {
                input: 1_000_000,
                output: 100_000,
                ..Default::default()
            },
        );
        assert_eq!(c, 6_000_000);
    }

    #[test]
    fn cache_reads_are_cheaper() {
        let p = price_for("claude-opus-5-5").unwrap();
        let c = cost_micros(
            p,
            Tokens {
                input: 1_000_000,
                cache_read: 1_000_000,
                ..Default::default()
            },
        );
        assert_eq!(c, 200_000);
    }

    #[test]
    fn known_models_are_unique_and_priced() {
        let mut seen = std::collections::HashSet::new();
        for id in known_models() {
            assert!(seen.insert(id), "duplicate model id {id}");
            assert!(price_for(id).is_some(), "missing price for {id}");
            assert!(
                crate::Vendor::of(id).is_some(),
                "model {id} has no gateway vendor"
            );
        }
        assert!(seen.contains(crate::DEFAULT_MODEL));
    }
}
