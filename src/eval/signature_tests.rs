use super::*;

#[test]
fn noise_does_not_change_a_signature() {
    let a = Signature::of("test", "thread 'x' panicked at src/a.rs:12:5\n  left: 3");
    let b = Signature::of(
        "test",
        "thread 'x' panicked at src/a.rs:907:15\n\tleft:   41",
    );
    assert_eq!(a, b);
}

#[test]
fn another_check_or_another_message_is_another_signature() {
    let a = Signature::of("test", "assertion failed: ready");
    assert_ne!(a, Signature::of("clippy", "assertion failed: ready"));
    assert_ne!(a, Signature::of("test", "assertion failed: done"));
}

#[test]
fn only_the_first_chars_count() {
    let head = "e".repeat(SIGNATURE_CHARS);
    assert_eq!(
        Signature::of("c", &format!("{head}tail one")),
        Signature::of("c", &format!("{head}tail two"))
    );
    assert_ne!(
        Signature::of("c", &format!("{}x", &head[1..])),
        Signature::of("c", &format!("{}y", &head[1..]))
    );
}

#[test]
fn normalize_folds_digits_and_whitespace() {
    assert_eq!(normalize("  at 12:345 \n\n next 0 "), "at 0:0 next 0");
}

#[test]
fn the_digest_is_stable() {
    // FNV-1a 64 of the empty string is its offset basis; of "a" a published value.
    assert_eq!(Signature::of("c", "").digest, "cbf29ce484222325");
    assert_eq!(Signature::of("c", "a").digest, "af63dc4c8601ec8c");
}

#[test]
fn the_ladder_climbs_on_the_same_failure_and_restarts_on_a_new_one() {
    let mut l = Ladder::default();
    let same = Signature::of("test", "boom");
    assert_eq!(l.record(same.clone()), Step::Retry);
    assert_eq!(l.record(same.clone()), Step::MoreContext);
    assert_eq!(l.record(Signature::of("test", "other")), Step::Retry);
    assert_eq!(l.record(same.clone()), Step::DifferentApproach);
    assert_eq!(l.record(same.clone()), Step::Human);
    assert_eq!(l.record(same.clone()), Step::Human);
    assert_eq!(l.count(&same), 5);
}
