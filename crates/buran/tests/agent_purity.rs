//! Thin-bin purity proof (ADR 0022, plan Step 1): `buran-agent` built
//! with `--no-default-features` must not carry any client-side code.
//!
//! The check is empirical, not declarative: build the thin bin, then
//! grep the artifact's strings for client-crate symbols (`ratatui`,
//! `shell_mcp`). Client deps leak into the binary only through code
//! paths the feature gate failed to close, so a symbol hit is a real
//! regression. The size ceiling (25 MB, ADR 0022) catches wholesale dep
//! accretion but only on a stripped release artifact, so it runs behind
//! `BURAN_PURITY_RELEASE=1` — too slow for the default gate.
//!
//! Env-gated: skipped when no cargo toolchain is available (sandboxes,
//! minimal CI images), following the `mcp_mock_server.rs` pattern of
//! probing for the external tool and printing a skip reason.

use std::path::PathBuf;
use std::process::Command;

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("workspace root")
        .to_path_buf()
}

fn which(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(name))
        .find(|candidate| candidate.is_file())
}

#[test]
fn thin_agent_bin_has_no_client_symbols() {
    // Gate: without a cargo toolchain there is nothing to build; skip
    // silently-but-visibly instead of failing (sandbox/minimal CI).
    if which("cargo").is_none() {
        eprintln!("skipping: cargo not on PATH");
        return;
    }

    let root = workspace_root();
    let status = Command::new("cargo")
        .current_dir(&root)
        // -p so a stray `--bin` ambiguity in other crates can't matter;
        // the workspace root is the cwd so the whole graph resolves.
        .args([
            "build",
            "-p",
            "buran",
            "--bin",
            "buran-agent",
            "--no-default-features",
        ])
        .status()
        .expect("spawn cargo build");
    assert!(status.success(), "thin agent build failed: {status}");

    // The leak detector: a dep that made it into the graph leaves its
    // crate-path strings in the binary even in debug builds.
    let bin = root.join("target/debug/buran-agent");
    let bytes = std::fs::read(&bin).expect("read buran-agent artifact");
    let haystack = String::from_utf8_lossy(&bytes);
    for needle in ["ratatui", "shell_mcp"] {
        assert!(
            !haystack.contains(needle),
            "thin agent binary contains `{needle}` symbols; the client-full gate leaked"
        );
    }

    // Task 4 additions: the attach bridge lives in buran-hub (a
    // client-full-only dep). The thin agent must not carry the hub's
    // server side or the bridge — only buran-hub-client's locator could
    // legitimately appear, and it does not (the thin graph links no hub
    // crates at all; pinned by these needles).
    // Task 5 additions: the web shell and the bundled shell MCP server
    // also join only through client-full — same needle discipline.
    for needle in [
        "buran-hub/src/",
        "buran-hub-client/src/",
        "buran_hub::attach",
        "buran-webui/src/",
        "shell-mcp/src/",
    ] {
        assert!(
            !haystack.contains(needle),
            "thin agent binary contains `{needle}` symbols; the client-full gate leaked"
        );
    }

    // The size ceiling only means something on a stripped release
    // artifact (the debug build is ~300 MB of debug info), and a release
    // build is too slow for the default gate. Opt in when touching the
    // dependency graph: BURAN_PURITY_RELEASE=1 builds release and
    // enforces the ≤ 25 MB budget from ADR 0022.
    if std::env::var("BURAN_PURITY_RELEASE").is_ok() {
        let status = Command::new("cargo")
            .current_dir(&root)
            .args([
                "build",
                "--release",
                "-p",
                "buran",
                "--bin",
                "buran-agent",
                "--no-default-features",
            ])
            .status()
            .expect("spawn cargo build --release");
        assert!(
            status.success(),
            "thin agent release build failed: {status}"
        );
        let bytes = std::fs::read(root.join("target/release/buran-agent"))
            .expect("read release buran-agent");
        assert!(
            bytes.len() < 25 * 1024 * 1024,
            "thin agent release binary is {} bytes; over the 25 MB budget",
            bytes.len()
        );
    }

    let haystack = String::from_utf8_lossy(&bytes);
    for needle in ["ratatui", "shell_mcp"] {
        assert!(
            !haystack.contains(needle),
            "thin agent binary contains `{needle}` symbols; the client-full gate leaked"
        );
    }
}
