//! What a worker's model calls cost, counted by the parent from the provider's own usage.
//!
//! A price table names a price for each provider and model it knows:
//!
//! ```yaml
//! currency: EUR
//! prices:
//!   - provider: mistral
//!     model: mistral-small-latest
//!     input_per_mtok: 0.1     # per million prompt tokens
//!     output_per_mtok: 0.3    # per million completion tokens
//! ```
//!
//! Unknown means refused: a provider and model with no entry has no price, and a run with a
//! cost cap must not start without one. There is no fallback price.
//!
//! The parent meters each answer it forwards, from the `usage` the provider reports (the last
//! one in a streamed body). An answer without usage, or one the relay could not read whole,
//! spends the whole cap, so nothing more is forwarded. The check comes before each request,
//! and each request's `max_tokens` is cut to what the rest of the cap pays for, so a run can
//! pass its cap only by the prompt tokens of its last request.

use std::path::Path;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// One file of prices.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PriceTable {
    /// The currency every price and cap is in, e.g. `EUR`.
    pub currency: String,
    pub prices: Vec<Entry>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    pub provider: String,
    pub model: String,
    pub input_per_mtok: f64,
    pub output_per_mtok: f64,
}

/// A price per million tokens, in and out.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Price {
    pub input_per_mtok: f64,
    pub output_per_mtok: f64,
}

impl PriceTable {
    /// Read and check a table: YAML 1.2, no unknown fields, finite prices of zero or more,
    /// and one entry at most for each provider and model.
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("price table {}", path.display()))?;
        let table: Self = rivet_yaml::from_str(&text)
            .with_context(|| format!("price table {}", path.display()))?;
        table.check()?;
        Ok(table)
    }

    pub fn check(&self) -> Result<()> {
        if self.currency.trim().is_empty() {
            bail!("price table: currency is empty");
        }
        let mut seen = std::collections::HashSet::new();
        for e in &self.prices {
            for p in [e.input_per_mtok, e.output_per_mtok] {
                if !p.is_finite() || p < 0.0 {
                    bail!("price table: {}/{}: bad price {p}", e.provider, e.model);
                }
            }
            if !seen.insert((e.provider.as_str(), e.model.as_str())) {
                bail!("price table: {}/{} is listed twice", e.provider, e.model);
            }
        }
        Ok(())
    }

    /// The price of `model` at `provider`; an error when the table does not list it.
    pub fn price(&self, provider: &str, model: &str) -> Result<Price> {
        self.prices
            .iter()
            .find(|e| e.provider == provider && e.model == model)
            .map(|e| Price {
                input_per_mtok: e.input_per_mtok,
                output_per_mtok: e.output_per_mtok,
            })
            .with_context(|| format!("price table: no price for {provider}/{model}"))
    }
}

/// Cost so far against a cap, in millionths of the currency unit.
#[derive(Debug, Clone)]
pub struct Meter {
    pub price: Price,
    pub cap_micro: u64,
    pub spent_micro: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// Why the cap was reached, once it was.
    pub spent: Option<String>,
}

/// What the report shows of the meter.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Cost {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub spent_micro: u64,
    pub cap_micro: u64,
    /// Why the cap stopped the run, if it did.
    pub spent: Option<String>,
}

impl Meter {
    /// A meter for `price` with a cap of `cap` currency units.
    pub fn new(price: Price, cap: f64) -> Result<Self> {
        if !cap.is_finite() || cap <= 0.0 {
            bail!("cost cap must be above zero, not {cap}");
        }
        Ok(Self {
            price,
            cap_micro: (cap * 1e6).floor() as u64,
            spent_micro: 0,
            input_tokens: 0,
            output_tokens: 0,
            spent: None,
        })
    }

    /// Whether another request may go out.
    pub fn open(&self) -> bool {
        self.spent.is_none() && self.spent_micro < self.cap_micro
    }

    /// Count one forwarded request's answer, failing closed:
    /// - an answer the relay could not read whole (`whole` false: a timeout, a cut-off or
    ///   oversized body, a failed send) may still have been billed, so it spends the cap;
    /// - a success is charged by its usage, and without usage it spends the cap;
    /// - a provider error is charged by its usage if it reports one.
    pub fn account(&mut self, status: u16, body: &str, whole: bool) {
        if !whole {
            self.spend_all("an answer the relay could not read whole");
        } else if (200..300).contains(&status) || usage_of(body).is_some() {
            self.charge(body);
        }
    }

    fn spend_all(&mut self, why: &str) {
        self.spent_micro = self.spent_micro.max(self.cap_micro);
        self.spent = Some(why.into());
    }

    /// The most completion tokens the rest of the cap pays for, if output has a price.
    pub fn output_room(&self) -> Option<u64> {
        let left = self.cap_micro.saturating_sub(self.spent_micro) as f64;
        (self.price.output_per_mtok > 0.0)
            .then(|| (left / self.price.output_per_mtok).floor() as u64)
    }

    /// Count one answer's body. Without usage in it, the cap counts as spent.
    pub fn charge(&mut self, body: &str) {
        let Some((input, output)) = usage_of(body) else {
            self.spend_all("an answer without token usage");
            return;
        };
        self.input_tokens += input;
        self.output_tokens += output;
        let micro =
            input as f64 * self.price.input_per_mtok + output as f64 * self.price.output_per_mtok;
        self.spent_micro = self.spent_micro.saturating_add(micro.ceil() as u64);
        if self.spent_micro >= self.cap_micro {
            self.spent = Some("the cost cap".into());
        }
    }

    pub fn cost(&self) -> Cost {
        Cost {
            input_tokens: self.input_tokens,
            output_tokens: self.output_tokens,
            spent_micro: self.spent_micro,
            cap_micro: self.cap_micro,
            spent: self.spent.clone(),
        }
    }
}

/// The (prompt, completion) tokens a body reports: a JSON object's `usage`, or the last
/// `usage` in a stream of `data:` lines.
pub fn usage_of(body: &str) -> Option<(u64, u64)> {
    let pick = |v: &Value| {
        let u = v.get("usage")?;
        Some((
            u.get("prompt_tokens")?.as_u64()?,
            u.get("completion_tokens")?.as_u64()?,
        ))
    };
    if let Ok(v) = serde_json::from_str::<Value>(body) {
        return pick(&v);
    }
    body.lines()
        .rev()
        .filter_map(|l| l.strip_prefix("data:"))
        .filter_map(|d| serde_json::from_str::<Value>(d.trim()).ok())
        .find_map(|v| pick(&v))
}

#[cfg(test)]
#[path = "meter_tests.rs"]
mod tests;
