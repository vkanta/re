use super::*;

fn table(text: &str) -> Result<PriceTable> {
    let t: PriceTable = rivet_yaml::from_str(text)?;
    t.check()?;
    Ok(t)
}

const TABLE: &str = "currency: EUR\nprices:\n  - provider: mistral\n    model: small\n    input_per_mtok: 0.1\n    output_per_mtok: 0.3\n";

#[test]
fn a_listed_model_has_its_price() {
    let t = table(TABLE).unwrap();
    let p = t.price("mistral", "small").unwrap();
    assert_eq!(p.input_per_mtok, 0.1);
    assert_eq!(p.output_per_mtok, 0.3);
}

#[test]
fn an_unlisted_model_or_provider_has_no_price() {
    let t = table(TABLE).unwrap();
    assert!(t.price("mistral", "large").is_err());
    assert!(t.price("other", "small").is_err());
}

#[test]
fn a_bad_table_is_refused() {
    let dup = format!(
        "{TABLE}  - provider: mistral\n    model: small\n    input_per_mtok: 0\n    output_per_mtok: 0\n"
    );
    for bad in [
        TABLE.replace("0.1", "-0.1"),
        TABLE.replace("0.3", ".nan"),
        TABLE.replace("currency: EUR", "currency: ''"),
        TABLE.replace("model: small", "model: small\n    discount: 1"),
        dup,
    ] {
        assert!(table(&bad).is_err(), "accepted: {bad}");
    }
}

#[test]
fn usage_is_read_from_json_and_from_the_last_stream_chunk() {
    let json = r#"{"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":4}}"#;
    assert_eq!(usage_of(json), Some((10, 4)));
    let sse = "data: {\"choices\":[{}],\"usage\":null}\n\n\
               data: {\"choices\":[],\"usage\":{\"prompt_tokens\":7,\"completion_tokens\":3}}\n\n\
               data: [DONE]\n";
    assert_eq!(usage_of(sse), Some((7, 3)));
    assert_eq!(usage_of("data: {\"choices\":[{}]}\n"), None);
    assert_eq!(usage_of(r#"{"usage":{"prompt_tokens":1}}"#), None);
}

fn meter(cap: f64) -> Meter {
    let price = Price {
        input_per_mtok: 1.0,
        output_per_mtok: 2.0,
    };
    Meter::new(price, cap).unwrap()
}

#[test]
fn the_meter_counts_until_the_cap() {
    // 1 per Mtok in, 2 per Mtok out: 1000 in + 500 out = 1000 + 1000 micro.
    let body = r#"{"usage":{"prompt_tokens":1000,"completion_tokens":500}}"#;
    let mut m = meter(0.003);
    assert_eq!(m.cap_micro, 3000);
    m.charge(body);
    assert_eq!(m.spent_micro, 2000);
    assert!(m.open());
    m.charge(body);
    assert_eq!(m.spent_micro, 4000);
    assert!(!m.open());
    assert_eq!(m.cost().spent.as_deref(), Some("the cost cap"));
    assert_eq!((m.input_tokens, m.output_tokens), (2000, 1000));
}

#[test]
fn an_answer_without_usage_spends_the_cap() {
    let mut m = meter(10.0);
    m.charge(r#"{"choices":[]}"#);
    assert!(!m.open());
    assert_eq!(m.spent_micro, m.cap_micro);
}

#[test]
fn a_cap_must_be_above_zero() {
    let price = Price {
        input_per_mtok: 0.0,
        output_per_mtok: 0.0,
    };
    for cap in [0.0, -1.0, f64::NAN, f64::INFINITY] {
        assert!(Meter::new(price, cap).is_err(), "cap {cap}");
    }
}

#[test]
fn accounting_fails_closed() {
    let usage = r#"{"usage":{"prompt_tokens":1000,"completion_tokens":0}}"#;
    let mut m = meter(1.0);
    m.account(500, "{\"error\":\"overloaded\"}", true);
    assert_eq!(
        (m.spent_micro, m.open()),
        (0, true),
        "a provider error without usage is free"
    );
    m.account(500, usage, true);
    assert_eq!(
        m.spent_micro, 1000,
        "a provider error with usage is charged"
    );
    m.account(200, usage, true);
    assert_eq!(m.spent_micro, 2000);
    m.account(504, "relay: upstream timed out", false);
    assert!(!m.open());
    assert_eq!(m.spent_micro, m.cap_micro);
}

#[test]
fn output_room_is_what_the_rest_of_the_cap_pays_for() {
    let mut m = meter(0.003);
    assert_eq!(m.output_room(), Some(1500));
    m.charge(r#"{"usage":{"prompt_tokens":1000,"completion_tokens":0}}"#);
    assert_eq!(m.output_room(), Some(1000));
    let free = Meter::new(
        Price {
            input_per_mtok: 1.0,
            output_per_mtok: 0.0,
        },
        1.0,
    )
    .unwrap();
    assert_eq!(free.output_room(), None);
}
