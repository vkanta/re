use super::*;

fn parse(toml_src: &str) -> crate::config::Config {
    toml::from_str(toml_src).expect("config parses")
}

#[test]
fn providers_parse_with_defaults_and_flags() {
    let cfg = parse(
        "[[provider]]\nname = \"mistral\"\nurl = \"https://api.mistral.ai\"\n\
         model = \"m\"\ntoken_env = \"MISTRAL_API_KEY\"\ntop_k = false\n\n\
         [[provider]]\nname = \"local\"\nurl = \"http://127.0.0.1:1234\"\n",
    );
    assert_eq!(cfg.providers.len(), 2);
    let m = &cfg.providers[0];
    assert_eq!(m.chat_path, "/v1/chat/completions");
    assert_eq!(
        m.caps(),
        Caps {
            stream_usage: true,
            top_k: false,
            reasoning_effort: true
        }
    );
    assert!(m.tools);
    assert_eq!(cfg.providers[1].caps(), Caps::default());
    assert!(
        parse("").providers.is_empty(),
        "no providers: the old [server] path"
    );
}

#[test]
fn a_token_in_the_config_is_rejected() {
    let err = toml::from_str::<crate::config::Config>(
        "[[provider]]\nname = \"x\"\nurl = \"https://h\"\ntoken = \"sk-123\"\n",
    )
    .unwrap_err();
    assert!(err.to_string().contains("unknown field `token`"), "{err}");
}

#[test]
fn find_and_validate() {
    let cfg =
        parse("[[provider]]\nname = \"a\"\nurl = \"u\"\n[[provider]]\nname = \"b\"\nurl = \"u\"\n");
    assert_eq!(find(&cfg.providers, "b").unwrap().name, "b");
    let err = find(&cfg.providers, "c").unwrap_err().to_string();
    assert_eq!(err, "no provider named c (configured: a, b)");
    assert!(validate(&cfg.providers).is_ok());
    let dup = parse("[[provider]]\nname = \"a\"\n[[provider]]\nname = \"a\"\n");
    assert_eq!(
        validate(&dup.providers).unwrap_err().to_string(),
        "provider a is defined twice"
    );
    let unnamed = parse("[[provider]]\nurl = \"u\"\n");
    assert_eq!(
        validate(&unnamed.providers).unwrap_err().to_string(),
        "provider #1 has no name"
    );
}

#[test]
fn the_token_comes_from_the_named_variable_only() {
    let mut p = ProviderConfig {
        name: "p".into(),
        url: "http://127.0.0.1:1".into(),
        ..Default::default()
    };
    assert_eq!(p.token().unwrap(), "", "no token_env: no token");
    p.token_env = "RE_TEST_UNSET_TOKEN_17".into();
    let err = p.token().unwrap_err().to_string();
    assert_eq!(err, "provider p: $RE_TEST_UNSET_TOKEN_17 is not set");
    assert!(p.client(None).is_err(), "a missing token stops the client");
    p.token_env = "PATH".into(); // set in every test environment
    assert_eq!(p.token().unwrap(), std::env::var("PATH").unwrap().trim());
    p.url.clear();
    let err = p.client(None).err().expect("no url is an error");
    assert_eq!(err.to_string(), "provider p: no url");
}

#[test]
fn a_blank_token_variable_counts_as_unset() {
    let env = |v: &str| (v == "T").then(|| "  \n".to_string());
    let err = token_from_env("p", "T", env).unwrap_err().to_string();
    assert_eq!(err, "provider p: $T is not set");
    let env = |_: &str| Some(" tok \n".to_string());
    assert_eq!(token_from_env("p", "T", env).unwrap(), "tok");
}

#[test]
fn credentials_in_the_base_url_are_refused_even_on_the_same_host() {
    for base in ["http://u@127.0.0.1:1234", "http://u:pw@127.0.0.1:1234"] {
        assert!(
            check_chat_path("p", base, "/v1/chat/completions").is_err(),
            "{base}"
        );
    }
}

#[test]
fn chat_path_cannot_move_the_request_to_another_host() {
    let ok = |p: &str| check_chat_path("p", "https://api.example.com", p);
    assert!(ok("/v1/chat/completions").is_ok());
    assert!(ok("/chat/completions").is_ok());
    for bad in ["@evil.com/v1", "evil.com/v1", ":1@evil.com/v1", ""] {
        assert!(ok(bad).is_err(), "{bad:?} accepted");
    }
    // A base with a port: the path must not swap it through userinfo either.
    assert!(check_chat_path("p", "http://127.0.0.1:1234", ":1@evil.com/x").is_err());
    let mut p = ProviderConfig {
        name: "p".into(),
        url: "https://api.example.com".into(),
        chat_path: "@evil.com/v1".into(),
        ..Default::default()
    };
    assert!(
        p.client(None).is_err(),
        "the client refuses a host-changing path"
    );
    p.chat_path = "/v1/chat/completions".into();
    assert!(p.client(None).is_ok());
}

fn temp_file(tag: &str, content: &str) -> std::path::PathBuf {
    let p = std::env::temp_dir().join(format!("re-token-{tag}-{}", std::process::id()));
    std::fs::write(&p, content).unwrap();
    p
}

#[test]
fn a_token_file_is_read_from_the_path_or_the_named_variable() {
    let f = temp_file("ok", "sk-test-1\n");
    let path = f.display().to_string();
    let direct = read_token_file("p", &path, |_| None).unwrap();
    assert_eq!(direct, "sk-test-1", "trimmed");
    let via_var = read_token_file("p", "$KEY_FILE", |v| {
        (v == "KEY_FILE").then(|| path.clone())
    });
    assert_eq!(via_var.unwrap(), "sk-test-1");
    std::fs::remove_file(f).ok();
}

#[test]
fn token_file_errors_name_the_variable_never_the_path() {
    let missing = std::env::temp_dir().join("re-token-missing-41/key");
    let missing = missing.display().to_string();
    let empty = temp_file("empty", " \n");
    let empty_path = empty.display().to_string();
    let cases = [
        ("$KEY_FILE", None, "provider p: $KEY_FILE is not set"),
        (
            "$KEY_FILE",
            Some(missing.clone()),
            "provider p: cannot read the file named by $KEY_FILE: ",
        ),
        (
            "$KEY_FILE",
            Some(empty_path.clone()),
            "provider p: the file named by $KEY_FILE is empty",
        ),
    ];
    for (spec, value, want) in cases {
        let err = read_token_file("p", spec, |_| value.clone())
            .unwrap_err()
            .to_string();
        assert!(err.starts_with(want), "want {want:?}, got {err:?}");
        assert!(
            !err.contains(&missing) && !err.contains(&empty_path),
            "path leaked: {err}"
        );
    }
    let err = read_token_file("p", &missing, |_| None)
        .unwrap_err()
        .to_string();
    assert!(
        err.starts_with("provider p: cannot read token_file: "),
        "{err}"
    );
    assert!(!err.contains(&missing), "path leaked: {err}");
    std::fs::remove_file(empty).ok();
}

#[test]
fn token_env_and_token_file_exclude_each_other() {
    let p = ProviderConfig {
        name: "p".into(),
        token_env: "PATH".into(),
        token_file: "$KEY_FILE".into(),
        ..Default::default()
    };
    assert_eq!(
        p.token().unwrap_err().to_string(),
        "provider p: set token_env or token_file, not both"
    );
}
