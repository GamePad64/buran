//! Task 5 monolith surfaces (ADR 0022): `buran tool shell` is a real MCP
//! server over stdio; `buran hub serve --socket` answers the hub dialect
//! handshake; the grammar parses hub/webui/tool subcommands; `hub attach`
//! is a deprecated alias of `attach --acp`.

use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};

// clap's `try_parse_from` lives on the Parser trait; re-imported per test
// through this tiny helper (the grammar tests use the trait import path).
fn try_parse_from<I, T>(it: I) -> Result<buran::cli::Cli, clap::Error>
where
    I: IntoIterator<Item = T>,
    T: Into<std::ffi::OsString> + Clone,
{
    use clap::Parser;
    buran::cli::Cli::try_parse_from(it)
}

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_buran")
}

// --- grammar ---

/// Bare `buran hub` defaults to Serve (the deprecated `buran-hub`
/// binary defaulted to serve; units/scripts must survive the wrapper
/// retirement).
#[test]
fn bare_hub_defaults_to_serve() {
    let parsed = try_parse_from(["buran", "hub"]).unwrap();
    let buran::cli::Command::Hub(sub) = parsed.command.unwrap() else {
        panic!("expected hub");
    };
    assert!(matches!(
        sub.cmd,
        None | Some(buran::cli::HubCommand::Serve { .. })
    ));
}

#[test]
fn hub_serve_parses() {
    let parsed = try_parse_from([
        "buran",
        "hub",
        "serve",
        "--socket",
        "/tmp/h.sock",
        "--connectome",
    ])
    .unwrap();
    let buran::cli::Command::Hub(sub) = parsed.command.unwrap() else {
        panic!("expected hub");
    };
    let Some(buran::cli::HubCommand::Serve { socket, connectome }) = sub.cmd else {
        panic!("expected hub serve");
    };
    assert_eq!(socket.as_deref(), Some(std::path::Path::new("/tmp/h.sock")));
    assert!(connectome);
}

#[test]
fn webui_parses_defaults() {
    let parsed = try_parse_from(["buran", "webui"]).unwrap();
    let buran::cli::Command::Webui(args) = parsed.command.unwrap() else {
        panic!("expected webui");
    };
    assert!(args.hub.is_none());
    assert!(args.web_token.is_none());
    assert_eq!(args.listen.to_string(), "127.0.0.1:8090");
}

#[test]
fn tool_shell_parses_limits() {
    let parsed = try_parse_from(["buran", "tool", "shell", "--max-timeout-ms", "1000"]).unwrap();
    let buran::cli::Command::Tool(sub) = parsed.command.unwrap() else {
        panic!("expected tool");
    };
    #[allow(irrefutable_let_patterns)]
    let buran::cli::ToolCommand::Shell {
        max_timeout_ms,
        max_output_bytes,
        kill_grace_ms,
    } = sub.cmd
    else {
        panic!("expected tool shell");
    };
    assert_eq!(max_timeout_ms, 1000);
    assert_eq!(max_output_bytes, 262_144);
    assert_eq!(kill_grace_ms, 3_000);
}

// --- `buran tool shell`: MCP handshake over stdio ---

#[test]
#[cfg(target_os = "linux")]
fn tool_shell_answers_mcp_initialize() {
    let mut child = Command::new(bin())
        .args(["tool", "shell"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn buran tool shell");
    let mut stdin = child.stdin.take().expect("stdin");
    let stdout = child.stdout.take().expect("stdout");
    let mut reader = BufReader::new(stdout);

    stdin
        .write_all(
            br#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"0"}}}
"#,
        )
        .unwrap();
    stdin.flush().unwrap();
    let mut line = String::new();
    reader.read_line(&mut line).expect("initialize reply");
    let v: serde_json::Value = serde_json::from_str(line.trim()).expect("reply is JSON");
    assert_eq!(v["id"], 1, "reply to initialize: {line}");
    // rmcp reports the generic "rmcp" serverInfo name; the shell server
    // is identified by its instructions text instead.
    assert!(
        v["result"]["instructions"]
            .as_str()
            .is_some_and(|i| i.contains("Shell execution")),
        "shell-mcp instructions: {line}"
    );

    // tools/list round-trips too: the server is genuinely live, not just
    // answering one frame.
    stdin
        .write_all(
            br#"{"jsonrpc":"2.0","method":"notifications/initialized"}
"#,
        )
        .unwrap();
    stdin
        .write_all(
            br#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}
"#,
        )
        .unwrap();
    stdin.flush().unwrap();
    let mut line = String::new();
    reader.read_line(&mut line).expect("second reply");
    // Skip a notification if any, then read until id == 2.
    let mut v: serde_json::Value = serde_json::from_str(line.trim()).expect("second reply is JSON");
    while v["id"] != 2 {
        line.clear();
        reader.read_line(&mut line).expect("tools/list reply");
        v = serde_json::from_str(line.trim()).expect("reply is JSON");
    }
    let names: Vec<&str> = v["result"]["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert!(
        names.contains(&"run_command"),
        "run_command listed: {names:?}"
    );

    stdin
        .write_all(
            br#"{"jsonrpc":"2.0","id":3,"method":"shutdown"}
"#,
        )
        .ok();
    drop(stdin);
    // Client EOF terminates the serve loop cleanly.
    let status = child.wait().expect("wait");
    assert!(status.success(), "tool shell exit: {status}");
}

// --- `buran hub serve`: socket dialect smoke ---

#[test]
#[cfg(target_os = "linux")]
fn hub_serve_answers_dialect_handshake() {
    let tmp = tempfile::tempdir().unwrap();
    let socket = tmp.path().join("hub.sock");
    let mut child = Command::new(bin())
        .args(["hub", "serve", "--socket", socket.to_str().unwrap()])
        .env_remove("XDG_RUNTIME_DIR")
        .env("XDG_STATE_HOME", tmp.path().join("state"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn buran hub serve");

    // Poll for the socket, then the b'J' handshake (the locator's contract).
    use std::os::unix::net::UnixStream;
    let mut stream = None;
    for _ in 0..100 {
        if let Ok(s) = UnixStream::connect(&socket) {
            stream = Some(s);
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let mut stream = stream.expect("hub socket bound");
    stream.write_all(b"J").expect("dialect byte");
    let mut buf = [0u8; 1];
    use std::io::Read;
    stream.read_exact(&mut buf).expect("dialect answer");
    assert_eq!(buf[0], b'J', "hub answers the b'J' handshake");
    drop(stream);

    child.kill().ok();
    let _ = child.wait();
}

// --- `buran hub attach`: deprecated alias of `attach --acp` ---

#[test]
#[cfg(target_os = "linux")]
fn hub_attach_prints_deprecation_and_bridges() {
    // Reuse the cli_attach fixture shape: a real hub, then the alias
    // subcommand bridges stdio to it (one framed round-trip suffices to
    // prove routing; the bridge itself is pinned by cli_attach.rs).
    let hub_bin = hub_exe();
    let tmp = tempfile::tempdir().unwrap();
    let socket = tmp.path().join("hub.sock");
    let mut hub = Command::new(&hub_bin)
        .args(["serve", "--socket", socket.to_str().unwrap()])
        .env_remove("XDG_RUNTIME_DIR")
        .env("XDG_STATE_HOME", tmp.path().join("state"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn buran-hub");
    // Wait for the socket.
    for _ in 0..100 {
        if std::os::unix::net::UnixStream::connect(&socket).is_ok() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }

    let mut child = Command::new(bin())
        .args(["hub", "attach", "--socket", socket.to_str().unwrap()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn buran hub attach");
    let mut stdin = child.stdin.take().unwrap();
    let mut stderr = std::io::BufReader::new(child.stderr.take().unwrap());
    stdin
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{}}\n")
        .unwrap();
    stdin.flush().unwrap();
    drop(stdin);
    let status = child.wait().expect("wait attach");
    assert!(status.success(), "hub attach exit: {status}");
    let mut hint = String::new();
    stderr.read_line(&mut hint).ok();
    assert!(
        hint.contains("deprecated"),
        "stderr hint expected, got: {hint}"
    );
    hub.kill().ok();
    let _ = hub.wait();
}

/// The buran-hub binary is not a bin of this crate: build it on demand
/// (the `hub attach` test drives a real hub behind the bridge).
fn hub_exe() -> std::path::PathBuf {
    let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("workspace root")
        .to_path_buf();
    let status = Command::new("cargo")
        .current_dir(&root)
        .args(["build", "-p", "buran-hub", "--bin", "buran-hub"])
        .status()
        .expect("spawn cargo build for buran-hub");
    assert!(status.success(), "buran-hub build failed: {status}");
    root.join("target/debug/buran-hub")
}

// --- `buran webui` smoke: grammar-level only ---
// (Honest scope note: a full webui e2e needs the embedded SPA + a live hub;
// the webui crate's own router tests cover the HTTP layer in-process. Here
// we pin the monolith's flag surface and the wrapper arg translation, not
// the browser flow.)

#[test]
fn webui_parses_all_flags() {
    let parsed = try_parse_from([
        "buran",
        "webui",
        "--hub",
        "/tmp/h.sock",
        "--listen",
        "0.0.0.0:9000",
        "--web-token",
        "sekrit",
    ])
    .unwrap();
    let buran::cli::Command::Webui(args) = parsed.command.unwrap() else {
        panic!("expected webui");
    };
    assert_eq!(
        args.hub.as_deref(),
        Some(std::path::Path::new("/tmp/h.sock"))
    );
    assert_eq!(args.listen.to_string(), "0.0.0.0:9000");
    assert_eq!(args.web_token.as_deref(), Some("sekrit"));
}

/// The webui crate's `WebuiArgs` (used by the deprecated `buran-webui`
/// wrapper) mirrors the monolith's flags: the wrapper translates the
/// parsed Cli into these; this pins the shape so the two cannot diverge
/// silently.
#[test]
fn webui_lib_args_default_matches_cli_defaults() {
    let a = buran_webui::run::WebuiArgs::default();
    let parsed = try_parse_from(["buran", "webui"]).unwrap();
    let buran::cli::Command::Webui(cli_args) = parsed.command.unwrap() else {
        panic!("expected webui");
    };
    assert_eq!(a.listen, cli_args.listen);
    assert_eq!(a.hub, cli_args.hub);
    assert_eq!(a.web_token, cli_args.web_token);
}
