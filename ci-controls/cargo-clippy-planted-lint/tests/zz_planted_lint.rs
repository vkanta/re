// Planted by ci-controls.toml (control cargo-clippy-red-on-warning).
#[test]
fn planted_lint() {
    let v = vec![1, 2, 3];
    assert!(v.iter().any(|x| *x == 2));
}
