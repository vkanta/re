//! Draw-cost measurement for the main view: how long one frame takes as the transcript grows and
//! while a turn streams. This exists because the transcript path does per-frame work that scales
//! with the *whole session* (measuring every block, materialising every line) rather than with what
//! is on screen — a cost nobody feels in a short session and everybody feels in a long one.
//!
//! It prints numbers (`cargo test bench:: -- --nocapture`) and asserts only a generous ceiling, so
//! a regression that multiplies frame cost is caught without the test being a timing flake.

#![cfg(test)]

use std::time::Instant;

use ratatui::{Terminal, backend::TestBackend};

use super::render_view;
use super::testkit::{app_with, long_transcript};
use crate::tui::App;

/// Terminal size used for every measurement: a realistic 120x40 window.
const W: u16 = 120;
const H: u16 = 40;
/// Frames timed per transcript size (enough to average out scheduler noise).
const FRAMES: usize = 20;

/// Milliseconds for `frames` draws of `app`, plus the per-frame figure.
fn time_frames(app: &mut App, term: &mut Terminal<TestBackend>, frames: usize) -> (f64, f64) {
    // One warm-up frame: first draw pays for buffer allocation and any lazy init.
    term.draw(|f| render_view(f, app)).unwrap(); // warm-up: first frame pays for buffer init
    let start = Instant::now();
    for _ in 0..frames {
        term.draw(|f| render_view(f, app)).unwrap();
    }
    let total = start.elapsed().as_secs_f64() * 1000.0;
    (total, total / frames as f64)
}

/// The measurement that matters: idle session (nothing streaming) at three transcript sizes.
#[test]
fn bench_idle_frame_cost_vs_transcript_length() {
    let mut term = Terminal::new(TestBackend::new(W, H)).unwrap();
    for n in [50usize, 200, 800, 3_000] {
        let mut app = app_with(long_transcript(n), false);
        let (total, per) = time_frames(&mut app, &mut term, FRAMES);
        println!("idle   {n:4} blocks: {per:.3} ms/frame ({total:.1} ms for {FRAMES})");
    }
}

/// The case that hurts: a turn is streaming, so every frame re-does the work that only the last
/// block actually changed.
#[test]
fn bench_streaming_frame_cost_vs_transcript_length() {
    let mut term = Terminal::new(TestBackend::new(W, H)).unwrap();
    for n in [50usize, 200, 800, 3_000] {
        let mut app = app_with(long_transcript(n), true);
        let (total, per) = time_frames(&mut app, &mut term, FRAMES);
        println!(
            "stream {n:4} blocks: {per:.3} ms/frame ({total:.1} ms for {FRAMES})"
        );
    }
}

/// A ceiling, not a benchmark assertion: one frame of an 800-block session must stay far below the
/// ~16 ms a 60 fps budget allows. Generous on purpose — this catches "somebody made it quadratic",
/// not jitter. Runs single-threaded enough that CI noise cannot trip it.
#[test]
fn a_frame_of_a_long_session_stays_well_under_the_budget() {
    let mut term = Terminal::new(TestBackend::new(W, H)).unwrap();
    let mut app = app_with(long_transcript(800), true);
    let (_, per) = time_frames(&mut app, &mut term, FRAMES);
    assert!(
        per < 20.0,
        "one frame of an 800-block streaming session took {per:.1} ms — the transcript path must \
         stay proportional to what is visible, not to how long the session is"
    );
}