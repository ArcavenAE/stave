//! A stored login that cannot be found has to read as "sign in again".

mod common;

#[test]
fn status_with_no_readable_secret_says_to_sign_in_again() {
    let sandbox = common::Sandbox::new();
    let out = sandbox
        .cmd()
        .args(["auth", "status"])
        .output()
        .expect("run");
    let shown = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(shown.contains("sign in again"), "{shown}");
}
