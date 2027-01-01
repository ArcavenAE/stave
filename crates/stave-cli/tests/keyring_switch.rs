//! With the keyring switched off, say so where it changes what the user sees.

mod common;

#[test]
fn status_names_the_switch() {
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
    assert!(shown.contains("STAVE_KEYRING=off"), "{shown}");
}

#[test]
fn logout_with_the_switch_on_does_not_claim_there_was_no_entry() {
    let sandbox = common::Sandbox::new();
    for args in [["auth", "logout"], ["registry", "logout"]] {
        let out = sandbox.cmd().args(args).output().expect("run");
        let shown = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(!shown.contains("no keyring entry"), "{shown}");
        assert!(shown.contains("STAVE_KEYRING=off"), "{shown}");
    }
}
