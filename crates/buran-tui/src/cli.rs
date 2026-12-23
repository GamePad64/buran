//! Plain options for the multi-session loop. Deliberately NOT a clap
//! type: the CLI surface lives in the caller (the `buran` monolith's
//! `tui` subcommand, since the binary consolidation — ADR 0022), and a
//! dependency on `clap` here would couple the lib to a parser it does
//! not use. Field semantics are exactly the old `buran-tui` flags.

#[derive(Debug)]
pub struct TuiOptions {
    /// Hub socket path override. Given: attach to that hub instead of
    /// spawning one.
    ///
    /// Note: attach mode cannot open new/resumed sessions yet (external
    /// hubs speak the socket dialect, not HTTP).
    pub hub: Option<std::path::PathBuf>,
    /// Resume a stored session: an id, or "latest"; bare `--resume`
    /// means "latest". Opens as the focused tab.
    pub resume: Option<String>,
    /// Fork a stored session (copy-on-start) and resume the fork.
    /// Conflicts with `--resume`. Rides `session/load { fork: true }`:
    /// the hub spawns the child on a fresh transcript (the source stays
    /// untouched) and the tab's session id is the fork's own.
    pub fork: Option<String>,
    /// Agent command to spawn (multi mode spawns the hub with it).
    pub agent: String,
}
