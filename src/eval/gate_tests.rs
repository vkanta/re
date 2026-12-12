use super::*;

fn ev() -> Evidence {
    Evidence {
        log: "Compiling re v0.8.0\nerror[E0308]: mismatched types\n  --> src/a.rs:3:9\nerror: could not compile `re`\n".into(),
        failing_steps: vec!["cargo build".into()],
        expect_any: vec![],
    }
}

const GOOD: &str = "The `cargo build` step fails on a type error:\n\n```\nerror[E0308]: mismatched types\n  --> src/a.rs:3:9\n```\n";

fn failed(r: &GateReport) -> Vec<&str> {
    r.checks
        .iter()
        .filter(|c| !c.passed)
        .map(|c| c.name.as_str())
        .collect()
}

#[test]
fn a_grounded_answer_passes() {
    let r = check_diagnosis(GOOD, &ev(), 2000);
    assert!(r.passed, "{r:?}");
    assert!(r.signatures().is_empty());
}

#[test]
fn a_made_up_quote_fails() {
    let a = GOOD.replace("mismatched types", "borrow of moved value");
    let r = check_diagnosis(&a, &ev(), 2000);
    assert_eq!(failed(&r), vec!["quotes_exist"]);
    let a = "The `cargo build` step fails:\n> error: linker `cc` not found\n";
    assert_eq!(
        failed(&check_diagnosis(a, &ev(), 2000)),
        vec!["quotes_exist"]
    );
}

#[test]
fn empty_long_or_stepless_answers_fail() {
    assert_eq!(
        failed(&check_diagnosis("  ", &ev(), 2000)),
        vec!["answered", "names_step"]
    );
    assert_eq!(failed(&check_diagnosis(GOOD, &ev(), 10)), vec!["length"]);
    let a = GOOD.replace("`cargo build` step", "build");
    assert_eq!(
        failed(&check_diagnosis(&a, &ev(), 2000)),
        vec!["names_step"]
    );
}

#[test]
fn a_known_cause_is_checked_only_when_given() {
    let mut e = ev();
    e.expect_any = vec!["E0308".into(), "type mismatch".into()];
    assert!(check_diagnosis(GOOD, &e, 2000).passed);
    e.expect_any = vec!["linker".into()];
    let r = check_diagnosis(GOOD, &e, 2000);
    assert_eq!(failed(&r), vec!["expected"]);
    assert_eq!(
        r.signatures(),
        vec![Signature::of("expected", &r.checks[4].detail)]
    );
}

#[test]
fn quoted_lines_come_from_fences_and_quote_marks() {
    let a = "x\n> one\n```text\ntwo\n\n```\n>not a quote\n";
    assert_eq!(quoted_lines(a), vec!["one", "two"]);
}

#[test]
fn a_quote_must_be_a_whole_log_line() {
    let a = "The `cargo build` step fails:\n> error\n";
    assert_eq!(
        failed(&check_diagnosis(a, &ev(), 2000)),
        vec!["quotes_exist"]
    );
}
