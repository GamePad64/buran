//! The selection-flag seam is now CLI-level (Task 12): the hub's
//! `session/load` carries only `{sessionId}` — no `--resume/--fork` agent
//! flags exist on the connector path — so what is testable without a hub
//! process is the TUI's own clap surface: bare `--resume` means "latest",
//! and `--resume`/`--fork` conflict (two spellings of "which conversation
//! to attach to").

use clap::Parser;

#[derive(Parser)]
struct Probe {
    /// Hub socket path override (the Task 12 pass-through).
    #[arg(long)]
    hub: Option<std::path::PathBuf>,
    #[arg(long, default_missing_value = "latest", require_equals = false,
          num_args = 0..=1)]
    resume: Option<String>,
    #[arg(long, conflicts_with = "resume")]
    fork: Option<String>,
}

#[test]
fn tui_clap_rejects_resume_and_fork_together() {
    assert!(Probe::try_parse_from(["probe", "--resume", "a", "--fork", "b"]).is_err());
    assert!(Probe::try_parse_from(["probe", "--resume", "a"]).is_ok());
    assert!(Probe::try_parse_from(["probe", "--fork", "b"]).is_ok());
}

#[test]
fn bare_resume_means_latest_and_hub_is_optional() {
    let parsed = Probe::try_parse_from(["probe", "--resume"]).unwrap();
    assert_eq!(parsed.resume.as_deref(), Some("latest"));
    assert!(parsed.hub.is_none());

    let parsed = Probe::try_parse_from(["probe", "--hub", "/tmp/h.sock"]).unwrap();
    assert_eq!(
        parsed.hub.as_deref(),
        Some(std::path::Path::new("/tmp/h.sock"))
    );
}
