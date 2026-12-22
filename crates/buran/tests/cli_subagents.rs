//! The thin `buran subagents` CLI (ADR 0019): status when the hub is not
//! running, and the `--serve` MCP facade mode.

use std::process::{Command, Stdio};

/// Minimal isolated HOME (no global config, no hub state record).
fn home() -> tempfile::TempDir {
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(home.path().join(".config/buran")).unwrap();
    home
}

fn run(
    home_dir: &std::path::Path,
    extra_env: &[(&str, &str)],
    args: &[&str],
) -> (String, String, Option<i32>) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_buran"));
    cmd.args(args)
        .env("HOME", home_dir)
        .env_remove("XDG_STATE_HOME")
        .env_remove("BURAN_HUB_SOCKET")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    let out = cmd.output().expect("run buran");
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
        out.status.code(),
    )
}

#[test]
fn status_reports_missing_hub_and_prints_registration_snippet() {
    // Run in a temp HOME with no hub state file and `[subagents]` at its
    // default (disabled).
    let home = home();
    let (out, _err, code) = run(home.path(), &[], &["subagents"]);
    assert_eq!(code, Some(0));
    assert!(
        out.contains("not running"),
        "status mentions the hub: {out}"
    );
    assert!(
        out.contains(".mcp.json"),
        "status prints the registration hint: {out}"
    );
    assert!(
        out.contains("\"tool\", \"subagents\", \"--serve\""),
        "the snippet names the facade command: {out}"
    );
}

#[test]
fn status_reports_enabled_and_snippet_when_disabled() {
    let home = home();
    std::fs::write(
        home.path().join(".config/buran/config.toml"),
        "[subagents]\nenabled = true\n",
    )
    .unwrap();
    let (out, _err, code) = run(home.path(), &[], &["subagents"]);
    assert_eq!(code, Some(0));
    assert!(out.contains("not running"));
    assert!(out.contains("enabled"));
}

/// The visible namespace: `buran tool subagents` dispatches identically
/// to the hidden `buran subagents` alias (bundled MCP servers live under
/// `buran tool <name>`).
#[test]
fn tool_subagents_dispatches_like_the_alias() {
    let home = home();
    let (out, _err, code) = run(home.path(), &[], &["tool", "subagents"]);
    assert_eq!(code, Some(0));
    assert!(out.contains("not running"));
    assert!(out.contains(".mcp.json"));
}

/// `--serve` without the env claim is an honest error on stderr and a
/// non-zero exit — never a facade that serves the wrong caller.
#[test]
fn serve_without_session_claim_fails_honestly() {
    let home = home();
    let (_out, err, code) = run(home.path(), &[], &["subagents", "--serve"]);
    assert_ne!(code, Some(0));
    assert!(
        err.contains("BURAN_SESSION_ID"),
        "the error names the missing claim: {err}"
    );
}

/// `--serve` with a bogus claim: the hub is not running here, so attach
/// fails honestly (stderr, non-zero) rather than serving tools.
#[test]
fn serve_with_unknown_claim_fails_honestly() {
    let home = home();
    let (_out, err, code) = run(
        home.path(),
        &[("BURAN_SESSION_ID", "hub-123-1")],
        &["subagents", "--serve"],
    );
    assert_ne!(code, Some(0));
    assert!(!err.is_empty(), "an error is reported: {err}");
}
