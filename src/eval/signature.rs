//! Telling a repeated failure from a new one, and what to try next.
//!
//! A failure's signature is the check that failed and a hash of its detail with the noise taken
//! out: digit runs become `0`, whitespace runs one space, and only the first
//! [`SIGNATURE_CHARS`] characters count. Two attempts that fail the same check on the same
//! detail have the same signature, whatever line numbers, ids or timings differ.
//!
//! [`Ladder`] counts signatures over the attempts at one task and picks the next step: the same
//! failure a second time asks for more context, a third time for a different approach, and a
//! fourth time hands the task to a human. A new failure starts again at the bottom.

use std::collections::HashMap;

use serde::Serialize;

/// How much of a failure's detail its signature covers.
pub const SIGNATURE_CHARS: usize = 200;

/// The check that failed and a hash of what it said.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
pub struct Signature {
    pub check: String,
    /// FNV-1a 64 of the normalized detail, as 16 hex digits; stable across builds and hosts.
    pub digest: String,
}

impl Signature {
    pub fn of(check: &str, detail: &str) -> Self {
        Self {
            check: check.to_string(),
            digest: format!("{:016x}", fnv1a(normalize(detail).as_bytes())),
        }
    }
}

/// `detail` with digit runs as `0`, whitespace runs as one space, trimmed, cut to
/// [`SIGNATURE_CHARS`] characters.
pub fn normalize(detail: &str) -> String {
    let mut out = String::new();
    let mut last = None;
    for c in detail.trim().chars() {
        let c = match c {
            c if c.is_ascii_digit() => '0',
            c if c.is_whitespace() => ' ',
            c => c,
        };
        if (c == '0' || c == ' ') && last == Some(c) {
            continue;
        }
        out.push(c);
        last = Some(c);
        if out.chars().count() == SIGNATURE_CHARS {
            break;
        }
    }
    out
}

fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, b| {
        (h ^ u64::from(*b)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

/// What the next attempt should do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Step {
    /// A first failure: try again as before.
    Retry,
    /// The same failure twice: give the next attempt more of the evidence.
    MoreContext,
    /// Three times: tell the next attempt that its approach failed three times.
    DifferentApproach,
    /// Four times or more: stop and hand the task to a human.
    Human,
}

/// The failures seen so far at one task.
#[derive(Debug, Default)]
pub struct Ladder {
    seen: HashMap<Signature, u32>,
}

impl Ladder {
    /// Record a failure and return the step for the next attempt.
    pub fn record(&mut self, sig: Signature) -> Step {
        let n = self.seen.entry(sig).or_insert(0);
        *n += 1;
        match *n {
            1 => Step::Retry,
            2 => Step::MoreContext,
            3 => Step::DifferentApproach,
            _ => Step::Human,
        }
    }

    /// How often `sig` was recorded.
    pub fn count(&self, sig: &Signature) -> u32 {
        self.seen.get(sig).copied().unwrap_or(0)
    }
}

#[cfg(test)]
#[path = "signature_tests.rs"]
mod tests;
