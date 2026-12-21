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
    assert_eq!(tui.agent, "buran-agent serve");
    assert!(tui.hub.is_none() && tui.resume.is_none() && tui.fork.is_none());
}
