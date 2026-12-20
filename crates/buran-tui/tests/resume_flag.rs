//! The selection-flag seam is CLI-level: the hub's `session/load` carries
//! only `{sessionId}` — no `--resume/--fork` agent flags exist on the
//! connector path — so what is testable without a hub process is the TUI's
//! own clap surface: bare `--resume` means "latest", and
//! `--resume`/`--fork` conflict (two spellings of "which conversation to
//! attach to"). This parses the real `buran_tui::cli::Cli`.

use buran_tui::cli::Cli;
use clap::Parser;

#[test]
fn cli_grammar_matches_legacy_flags() {
    // Review Focus 5: exactly the old grammar.
    assert!(Cli::try_parse_from(["tui", "--resume", "a", "--fork", "b"]).is_err());
    let parsed = Cli::try_parse_from(["tui", "--resume"]).unwrap();
    assert_eq!(parsed.resume.as_deref(), Some("latest"));
    let parsed = Cli::try_parse_from(["tui", "--hub", "/tmp/h.sock"]).unwrap();
    assert_eq!(
        parsed.hub.as_deref(),
        Some(std::path::Path::new("/tmp/h.sock"))
    );
    let parsed = Cli::try_parse_from(["tui"]).unwrap();
    assert_eq!(parsed.agent, "buran serve");
    assert!(parsed.hub.is_none() && parsed.resume.is_none() && parsed.fork.is_none());
}
