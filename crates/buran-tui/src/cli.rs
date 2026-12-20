//! The TUI's clap surface. Lives in the lib so integration tests can
//! parse the real grammar headlessly.

use clap::Parser;

#[derive(Parser, Debug)]
#[command(
    name = "buran-tui",
    about = "TUI client for buran over the hub",
    version = env!("CARGO_PKG_VERSION")
)]
pub struct Cli {
    /// Hub socket path override. Given: attach to that hub instead of
    /// spawning one.
    ///
    /// Note: attach mode cannot open new/resumed sessions yet (external
    /// hubs speak the socket dialect, not HTTP).
    #[arg(long)]
    pub hub: Option<std::path::PathBuf>,
    /// Resume a stored session: an id, or "latest"; bare `--resume`
    /// means "latest". Opens as the focused tab.
    #[arg(
        long,
        default_missing_value = "latest",
        require_equals = false,
        num_args = 0..=1
    )]
    pub resume: Option<String>,
    /// Fork a stored session (copy-on-start) and resume the fork.
    /// Conflicts with `--resume`. NOT supported over the hub v1 dialect
    /// (documented loss: resumes the source, note in the transcript).
    #[arg(long, conflicts_with = "resume")]
    pub fork: Option<String>,
    /// Agent command to spawn (multi mode spawns the hub with it).
    #[arg(long, default_value = "buran serve")]
    pub agent: String,
}
