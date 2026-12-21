//! The monolith's `tui` subcommand must keep exactly the old `buran-tui`
//! grammar (Task 1): bare `--resume` means "latest", `--resume`/`--fork`
//! conflict (two spellings of "which conversation to attach to"), and the
//! agent command defaults to "buran serve". Parsed against the lib-level
//! CLI so the test runs headlessly.

use buran::cli::Cli;
use clap::Parser;

#[test]
fn tui_subcommand_matches_legacy_flags() {
    // Review Focus 5: exactly the old grammar.
    assert!(Cli::try_parse_from(["buran", "tui", "--resume", "a", "--fork", "b"]).is_err());
    let parsed = Cli::try_parse_from(["buran", "tui", "--resume"]).unwrap();
    let buran::cli::Command::Tui(tui) = parsed.command.unwrap() else {
        panic!("expected the tui subcommand");
    };
    assert_eq!(tui.resume.as_deref(), Some("latest"));
    // Task 3 review pin: `--fork b` alone parses (fork is standalone,
    // only the resume+fork pair conflicts).
    let parsed = Cli::try_parse_from(["buran", "tui", "--fork", "b"]).unwrap();
    let buran::cli::Command::Tui(tui) = parsed.command.unwrap() else {
        panic!("expected the tui subcommand");
    };
    assert_eq!(tui.fork.as_deref(), Some("b"));
    assert!(tui.resume.is_none());
    let parsed = Cli::try_parse_from(["buran", "tui", "--hub", "/tmp/h.sock"]).unwrap();
    let buran::cli::Command::Tui(tui) = parsed.command.unwrap() else {
        panic!("expected the tui subcommand");
    };
    assert_eq!(
        tui.hub.as_deref(),
        Some(std::path::Path::new("/tmp/h.sock"))
    );
    let parsed = Cli::try_parse_from(["buran", "tui"]).unwrap();
    let buran::cli::Command::Tui(tui) = parsed.command.unwrap() else {
        panic!("expected the tui subcommand");
    };
    assert_eq!(tui.agent, "buran-agent serve --acp");
    assert!(tui.hub.is_none() && tui.resume.is_none() && tui.fork.is_none());
}

/// Task 3: every flag from the pre-consolidation `Command::Serve`
/// (crates/buran/src/main.rs before ADR 0022) carries over verbatim:
/// `--resume [id]`, `--fork <id>`, `--listen <addr>`, `--subagent`,
/// `--subagent-of <id>`, `--subagent-provider <spec>` — plus the new
/// `--acp` dialect flag.
#[test]
fn serve_subcommand_keeps_every_legacy_flag() {
    let parsed = Cli::try_parse_from([
        "buran",
        "serve",
        "--acp",
        "--listen",
        "127.0.0.1:0",
        "--resume",
        "abc",
    ])
    .unwrap();
    let buran::cli::Command::Serve(args) = parsed.command.unwrap() else {
        panic!("expected the serve subcommand");
    };
    assert!(args.acp);
    assert_eq!(args.resume.as_deref(), Some("abc"));
    assert_eq!(args.listen.unwrap().to_string(), "127.0.0.1:0");

    // Bare `--resume` still means "latest"; `--fork` conflicts with it.
    let parsed = Cli::try_parse_from(["buran", "serve", "--acp", "--resume"]).unwrap();
    let buran::cli::Command::Serve(args) = parsed.command.unwrap() else {
        panic!("expected the serve subcommand");
    };
    assert_eq!(args.resume.as_deref(), Some("latest"));
    assert!(
        Cli::try_parse_from(["buran", "serve", "--acp", "--resume", "a", "--fork", "b"]).is_err()
    );

    // Subagent markers parse (ADR 0011).
    let parsed = Cli::try_parse_from([
        "buran",
        "serve",
        "--acp",
        "--subagent",
        "--subagent-of",
        "parent",
        "--subagent-provider",
        "http://x|m|KEY",
    ])
    .unwrap();
    let buran::cli::Command::Serve(args) = parsed.command.unwrap() else {
        panic!("expected the serve subcommand");
    };
    assert!(args.subagent);
    assert_eq!(args.subagent_of.as_deref(), Some("parent"));
    assert_eq!(args.subagent_provider.as_deref(), Some("http://x|m|KEY"));
}

/// Bare `serve` parses, with the deprecation recorded (`acp == false`):
/// behavior this cycle is identical to `--acp`, but the dispatch prints
/// a stderr hint.
#[test]
fn bare_serve_parses_with_deprecation_recorded() {
    let parsed = Cli::try_parse_from(["buran", "serve"]).unwrap();
    let buran::cli::Command::Serve(args) = parsed.command.unwrap() else {
        panic!("expected the serve subcommand");
    };
    assert!(
        !args.acp,
        "bare serve must record deprecation via acp=false"
    );
}

/// `agent` is an alias of `serve`: same handler selection, same flags.
#[test]
fn agent_alias_matches_serve() {
    for argv in [
        vec!["buran", "agent", "--acp"],
        vec!["buran", "agent", "--acp", "--listen", "127.0.0.1:0"],
        vec!["buran", "agent", "--acp", "--resume"],
    ] {
        let parsed = Cli::try_parse_from(argv.clone()).unwrap();
        let buran::cli::Command::Agent(args) = parsed.command.unwrap() else {
            panic!("expected the agent subcommand for {argv:?}");
        };
        assert!(args.acp);
    }
    // `agent` accepts the same legacy flag set.
    let parsed = Cli::try_parse_from([
        "buran",
        "agent",
        "--acp",
        "--subagent",
        "--subagent-of",
        "p",
    ])
    .unwrap();
    let buran::cli::Command::Agent(args) = parsed.command.unwrap() else {
        panic!("expected the agent subcommand");
    };
    assert!(args.subagent && args.subagent_of.as_deref() == Some("p"));
}

/// The default-dispatch decision is a pure function: both streams TTY →
/// TUI; anything piped → attach. Pinned exhaustively (CI cannot force a
/// real TTY).
#[test]
fn dispatch_default_is_pinned() {
    use buran::cli::{DefaultChoice, dispatch_default};
    assert_eq!(dispatch_default(true, true), DefaultChoice::Tui);
    assert_eq!(dispatch_default(false, true), DefaultChoice::Attach);
    assert_eq!(dispatch_default(true, false), DefaultChoice::Attach);
    assert_eq!(dispatch_default(false, false), DefaultChoice::Attach);
}

/// Step 3 (updated in Task 4): pipe both streams of a real child — the
/// attach path runs, never the TUI, and never the old stub marker.
/// The exit code is NOT pinned here: the locator may private-spawn a
/// hub (exit 0 after the immediate stdin EOF) or fail to find any hub
/// binary (non-zero) — both are legitimate attach-path outcomes, and
/// which one fires depends on the environment.
#[test]
fn piped_default_dispatch_goes_to_attach_not_tui() {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_buran"))
        .env_remove("BURAN_HUB_SOCKET")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .output()
        .expect("spawn the monolith");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("attach: wired in task 4"),
        "the attach stub marker must be gone, stderr was: {stderr}"
    );
    assert!(
        !stderr.contains("this `buran` binary was built without the client-full feature"),
        "piped dispatch must not hit the thin-build bail, stderr was: {stderr}"
    );
}
