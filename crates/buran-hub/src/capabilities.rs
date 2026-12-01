//! Client-capability advertisement for the hub's `initialize` of spawned
//! agents. Task 6 wires fs/terminal delegation (the hub fulfills the
//! agent's `fs/*` and `terminal/*` requests by forwarding them to the
//! attached editor client, or via the bundled fs fallback); until then
//! this module only *announces* the capabilities.

use agent_client_protocol::v1::schema::{ClientCapabilities, FileSystemCapabilities};

/// The capabilities the hub declares about itself when initializing a
/// spawned agent: fs read/write and terminal. The hub is the client on
/// this connection, so it can answer those requests — by delegation
/// (Task 6) or the bundled fallback.
pub fn advertise() -> ClientCapabilities {
    ClientCapabilities::new()
        .fs(FileSystemCapabilities::new()
            .read_text_file(true)
            .write_text_file(true))
        .terminal(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn advertised_capabilities_cover_fs_and_terminal() {
        let caps = advertise();
        assert!(caps.fs.read_text_file);
        assert!(caps.fs.write_text_file);
        assert!(caps.terminal);
    }
}
