use super::*;
use crate::provider::ProviderConfig;

fn dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("re-wcli-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

const TASK: &str = r#"
name: t1
repo: /w/repo
workers_dir: /w/workers
prompt_file: prompt.md
provider: mistral
zwinger: /usr/local/bin/zwinger
tools: [read, search]
"#;

fn config() -> crate::config::Config {
    crate::config::Config {
        providers: vec![ProviderConfig {
            name: "mistral".into(),
            url: "https://api.example.invalid/".into(),
            model: "small".into(),
            top_k: false,
            reasoning_effort: false,
            ..Default::default()
        }],
        ..Default::default()
    }
}

fn task_at(d: &Path, text: &str) -> Result<Task> {
    let p = d.join("task.yaml");
    std::fs::write(&p, text).unwrap();
    load(&p)
}

#[test]
fn a_task_becomes_a_spec_with_the_provider_its_caps_and_the_defaults() {
    let d = dir("spec");
    std::fs::write(d.join("prompt.md"), "why is CI red?\n").unwrap();
    let task = task_at(&d, TASK).unwrap();
    let s = spec(task, &d, &config(), PathBuf::from("/opt/re")).unwrap();
    assert_eq!(
        s.upstream.url,
        "https://api.example.invalid/v1/chat/completions"
    );
    assert_eq!(s.upstream.model, "small");
    assert_eq!(s.upstream.token, "", "no token_env or token_file: no token");
    assert!(!s.upstream.caps.top_k && !s.upstream.caps.reasoning_effort);
    assert_eq!(
        (s.base.as_str(), s.max_steps, s.upstream.max_requests),
        ("main", 20, 20)
    );
    assert_eq!(s.prompt, "why is CI red?\n");
    assert_eq!(s.no_progress, Duration::from_secs(120));
    assert_eq!(s.re_bin, PathBuf::from("/opt/re"));
}

#[test]
fn the_task_model_overrides_the_providers() {
    let d = dir("model");
    std::fs::write(d.join("prompt.md"), "x").unwrap();
    let task = task_at(&d, &format!("{TASK}model: large\n")).unwrap();
    let s = spec(task, &d, &config(), PathBuf::from("/opt/re")).unwrap();
    assert_eq!(s.upstream.model, "large");
}

#[test]
fn bad_task_files_are_refused() {
    let d = dir("bad");
    let e = task_at(&d, &format!("{TASK}url: http://x\n")).unwrap_err();
    assert!(format!("{e:#}").contains("unknown field"), "{e:#}");
    let e = task_at(&d, &TASK.replace("repo: /w/repo", "repo: repo")).unwrap_err();
    assert!(
        e.to_string().contains("repo must be an absolute path"),
        "{e}"
    );
    let e = task_at(&d, &format!("{TASK}max_requests: 0\n")).unwrap_err();
    assert!(e.to_string().contains("at least 1"), "{e}");
}

#[test]
fn a_missing_provider_or_an_empty_prompt_is_refused() {
    let d = dir("refs");
    std::fs::write(d.join("prompt.md"), " \n").unwrap();
    let task = task_at(&d, TASK).unwrap();
    let e = spec(task, &d, &config(), PathBuf::new()).err().unwrap();
    assert!(e.to_string().contains("is empty"), "{e}");
    let task = task_at(&d, &TASK.replace("provider: mistral", "provider: other")).unwrap();
    let e = spec(task, &d, &config(), PathBuf::new()).err().unwrap();
    assert!(e.to_string().contains("no provider named other"), "{e}");
}

#[test]
fn exit_codes_follow_the_status() {
    assert_eq!(exit_code(Status::Done), 0);
    assert_eq!(exit_code(Status::Incomplete), 3);
    assert_eq!(exit_code(Status::Failed), 1);
}

#[test]
fn the_task_file_is_yaml_1_2_with_no_duplicate_keys() {
    let d = dir("yaml12");
    // YAML 1.1 would read `no` as false; 1.2 keeps it a string, here the branch name.
    let task = task_at(&d, &TASK.replace("name: t1", "name: no")).unwrap();
    assert_eq!(task.name, "no");
    let e = task_at(&d, &format!("{TASK}name: again\n")).unwrap_err();
    assert!(
        format!("{e:#}").to_lowercase().contains("duplicate"),
        "{e:#}"
    );
}

#[test]
fn the_token_file_is_a_secret_the_worker_is_denied() {
    let d = dir("secret");
    std::fs::write(d.join("prompt.md"), "x").unwrap();
    std::fs::write(d.join("tok"), "t0k\n").unwrap();
    let mut cfg = config();
    cfg.providers[0].token_file = d.join("tok").display().to_string();
    let task = task_at(&d, TASK).unwrap();
    let s = spec(task, &d, &cfg, PathBuf::new()).unwrap();
    assert_eq!(s.upstream.token, "t0k");
    assert_eq!(s.secrets, vec![d.join("tok")]);
    let task = task_at(&d, TASK).unwrap();
    assert!(
        spec(task, &d, &config(), PathBuf::new())
            .unwrap()
            .secrets
            .is_empty()
    );
}

/// Every configured provider's token file is denied, not only the task's, and a linked token
/// file is denied under the path it points to as well.
#[cfg(unix)]
#[test]
fn every_providers_token_file_is_denied_also_behind_a_link() {
    let d = dir("secrets-all");
    std::fs::write(d.join("prompt.md"), "x").unwrap();
    std::fs::write(d.join("real-tok"), "other\n").unwrap();
    let link = d.join("link-tok");
    let _ = std::fs::remove_file(&link);
    std::os::unix::fs::symlink(d.join("real-tok"), &link).unwrap();
    let mut cfg = config();
    let mut other = cfg.providers[0].clone();
    other.name = "other".into();
    other.token_file = link.display().to_string();
    cfg.providers.push(other);
    let task = task_at(&d, TASK).unwrap();
    let s = spec(task, &d, &cfg, PathBuf::new()).unwrap();
    assert!(s.secrets.contains(&link), "{:?}", s.secrets);
    let real = d.join("real-tok").canonicalize().unwrap();
    assert!(s.secrets.contains(&real), "{:?}", s.secrets);
}

const PRICES: &str = "currency: EUR\nprices:\n  - provider: mistral\n    model: small\n    input_per_mtok: 0.1\n    output_per_mtok: 0.3\n";

fn metered_spec(tag: &str, extra: &str, cfg: crate::config::Config) -> Result<Spec> {
    let d = dir(tag);
    std::fs::write(d.join("prompt.md"), "x").unwrap();
    std::fs::write(d.join("prices.yaml"), PRICES).unwrap();
    let task = task_at(&d, &format!("{TASK}{extra}"))?;
    spec(task, &d, &cfg, PathBuf::new())
}

#[test]
fn a_cost_cap_takes_its_price_from_the_table() {
    let s = metered_spec(
        "cost",
        "prices_file: prices.yaml\nmax_cost: 0.5\n",
        config(),
    )
    .unwrap();
    let m = s.upstream.meter.expect("a meter");
    assert_eq!(m.cap_micro, 500_000);
    assert_eq!(m.price.output_per_mtok, 0.3);
    let s = metered_spec("nocost", "", config()).unwrap();
    assert!(s.upstream.meter.is_none());
}

#[test]
fn a_cost_cap_without_a_known_price_or_usage_is_refused() {
    let both = "prices_file: prices.yaml\nmax_cost: 0.5\n";
    let cases = [
        (
            "unpriced",
            format!("{both}model: large\n"),
            config(),
            "no price for mistral/large",
        ),
        (
            "noprices",
            "max_cost: 0.5\n".into(),
            config(),
            "needs prices_file",
        ),
        (
            "nocap",
            "prices_file: prices.yaml\n".into(),
            config(),
            "without max_cost",
        ),
        ("zero", both.replace("0.5", "0"), config(), "above zero"),
    ];
    for (tag, extra, cfg, want) in cases {
        let e = metered_spec(tag, &extra, cfg).err().expect(tag);
        assert!(format!("{e:#}").contains(want), "{tag}: {e:#}");
    }
    let mut cfg = config();
    cfg.providers[0].stream_usage = false;
    let e = metered_spec("nousage", both, cfg).err().unwrap();
    assert!(format!("{e:#}").contains("reports no usage"), "{e:#}");
}
