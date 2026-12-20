//! Decode-throughput accounting: what a turn's tok/s figure is made of.
//!
//! One [`DecodeSample`] per model call, folded into a single number by [`turn_timing`]. The rules are
//! easy to get wrong in two directions at once: prefill and the trailing usage chunk are not generation,
//! calls that generated nothing contribute no time, and the token count stays in one unit for the turn.

use std::time::Instant;

use crate::openai::ChunkEvent;

/// True for events that carry model output: the answer, its thinking, and tool-call arguments.
/// Usage and finish-reason markers are protocol chatter around the generation — they neither count
/// as work nor move the decode clock (the usage chunk in particular arrives *after* the last token).
pub(super) fn is_generated(ev: &ChunkEvent) -> bool {
    matches!(
        ev,
        ChunkEvent::Token(_) | ChunkEvent::Reasoning(_) | ChunkEvent::ToolCallDelta { .. }
    )
}

/// One model call's contribution to a turn's throughput figure.
#[derive(Debug, Default)]
pub(super) struct DecodeSample {
    /// Deltas that carried model output — the fallback token count (see [`turn_timing`]).
    pub(super) deltas: u64,
    first: Option<Instant>,
    last: Option<Instant>,
    /// The server's exact completion-token count for this call, when it reported one.
    usage_tokens: Option<u64>,
}

impl DecodeSample {
    /// Record one generated delta at `now`: the window opens on the first and closes on the last,
    /// so prefill before the first token and everything after the stream ends stay out of it.
    pub(super) fn record(&mut self, now: Instant) {
        self.first.get_or_insert(now);
        self.last = Some(now);
        self.deltas += 1;
    }

    /// Attach the server's usage figure and note — in the log, not the UI — how far counted deltas
    /// are from it. One SSE delta is not always one token (servers batch them), so the fallback
    /// path's error is measured rather than assumed.
    pub(super) fn seal(&mut self, usage_tokens: Option<u64>) {
        self.usage_tokens = usage_tokens;
        if let Some(exact) = usage_tokens {
            log_delta_drift(self.deltas, exact);
        }
    }

    /// Seconds spent generating this call's output.
    pub(super) fn secs(&self) -> f64 {
        match (self.first, self.last) {
            (Some(t0), Some(t1)) => t1.saturating_duration_since(t0).as_secs_f64(),
            _ => 0.0,
        }
    }

    /// True when this call actually produced output: a stream that only reported a finish reason
    /// (or died right after connecting) cost no generation time and must not enter the figure.
    pub(super) fn generated(&self) -> bool {
        self.deltas > 0
    }
}

/// Log when counted deltas and the server's exact count disagree by more than ~15%: that is the
/// fallback path (no usage reported) being wrong by that factor, worth knowing per provider.
fn log_delta_drift(deltas: u64, exact: u64) {
    if deltas == 0 || exact == 0 {
        return;
    }
    let ratio = exact as f64 / deltas as f64;
    if (ratio - 1.0).abs() > 0.15 {
        tracing::info!(
            deltas,
            exact,
            ratio,
            "streamed deltas differ from server token count"
        );
    }
}

/// `(generated_tokens, decode_secs)` for a whole turn, or `None` when nothing was generated.
///
/// The figure stays in **one unit**: the server's exact token counts when every generating call
/// reported usage, counted deltas otherwise. Summing exact tokens and delta counts together would
/// give a number that is neither — and both count thinking as generated work, so a reasoning model
/// is not penalised for the time it spends thinking. Calls that generated nothing are left out of
/// both halves.
pub(super) fn turn_timing(samples: &[DecodeSample]) -> Option<(u64, f64)> {
    let generating: Vec<&DecodeSample> = samples.iter().filter(|s| s.generated()).collect();
    if generating.is_empty() {
        return None;
    }
    let secs: f64 = generating.iter().map(|s| s.secs()).sum();
    if secs <= 0.0 {
        return None;
    }
    let counted: u64 = generating.iter().map(|s| s.deltas).sum();
    let mut exact = 0u64;
    for s in &generating {
        match s.usage_tokens {
            Some(n) => exact += n,
            None => {
                exact = 0; // one call without usage drops the whole figure to counted deltas
                break;
            }
        }
    }
    // Exact when every call reported it and it is non-zero; deltas are the consistent fallback.
    let tokens = if exact > 0 { exact } else { counted };
    (tokens > 0).then_some((tokens, secs))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    /// One generated delta recorded `at` seconds after the test's zero instant.
    fn sample_at(zero: Instant, secs: f64) -> DecodeSample {
        let mut s = DecodeSample::default();
        s.record(zero + Duration::from_secs_f64(secs));
        s
    }

    #[test]
    fn only_generated_deltas_open_and_close_the_window() {
        // prefill before the first token and the usage chunk after the last one are not generation:
        // a sample that never saw a generated delta contributes no time at all
        let empty = DecodeSample::default();
        assert!(!empty.generated());
        assert_eq!(empty.secs(), 0.0);

        let zero = Instant::now();
        let mut s = sample_at(zero, 1.0);
        s.record(zero + Duration::from_secs_f64(3.0));
        assert!(s.generated());
        assert!((s.secs() - 2.0).abs() < 1e-6, "{}", s.secs());

        // protocol chatter is not model output
        assert!(!is_generated(&ChunkEvent::Done {
            finish_reason: Some("stop".into()),
            usage: None
        }));
        assert!(is_generated(&ChunkEvent::Token("hi".into())));
        assert!(is_generated(&ChunkEvent::Reasoning("hm".into())));
        assert!(is_generated(&ChunkEvent::ToolCallDelta {
            index: 0,
            id: None,
            name: None,
            arguments: "{}".into()
        }));
    }

    #[test]
    fn calls_that_generated_nothing_are_left_out_of_both_halves() {
        let zero = Instant::now();
        let mut quiet = DecodeSample::default();
        quiet.seal(Some(500)); // a call that only reported usage generated nothing measurable
        let mut loud = sample_at(zero, 0.0);
        loud.record(zero + Duration::from_secs_f64(2.0));
        let timing = turn_timing(&[quiet, loud]).expect("timing");
        assert_eq!(
            timing.0, 2,
            "the silent call's 500 tokens must not enter the count"
        );
        assert!((timing.1 - 2.0).abs() < 1e-6);
        // nothing generated at all → no figure rather than a divide-by-zero or a made-up rate
        assert_eq!(turn_timing(&[]), None);
        assert_eq!(turn_timing(&[DecodeSample::default()]), None);
    }

    #[test]
    fn exact_tokens_are_used_only_when_every_call_reports_them() {
        let zero = Instant::now();
        let mut a = sample_at(zero, 0.0);
        a.record(zero + Duration::from_secs_f64(2.0));
        a.seal(Some(100)); // exact count differs wildly from the delta count on purpose

        // both calls reported usage → exact tokens win over counted deltas
        let mut b = sample_at(zero, 2.0);
        b.record(zero + Duration::from_secs_f64(4.0));
        b.seal(Some(50));
        let (tokens, secs) = turn_timing(&[a, b]).expect("timing");
        assert_eq!(
            tokens, 150,
            "exact counts must not be mixed with delta counts"
        );
        assert!((secs - 4.0).abs() < 1e-6);

        // one call without usage → the whole figure falls back to counted deltas (one unit)
        let mut a2 = sample_at(zero, 0.0);
        a2.record(zero + Duration::from_secs_f64(2.0));
        a2.seal(Some(100));
        let c = sample_at(zero, 2.0);
        let (tokens2, _) = turn_timing(&[a2, c]).expect("timing");
        assert_eq!(
            tokens2, 3,
            "mixed units are worse than a consistent approximation"
        );
    }

    #[test]
    fn a_usage_report_of_zero_falls_back_to_counted_deltas() {
        let zero = Instant::now();
        let mut s = sample_at(zero, 0.0);
        s.record(zero + Duration::from_secs_f64(1.0));
        s.seal(Some(0)); // server reported nothing usable
        let (tokens, _) = turn_timing(&[s]).expect("timing");
        assert_eq!(tokens, 2, "two deltas were recorded");
    }
}
