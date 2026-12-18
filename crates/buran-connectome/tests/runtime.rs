#![cfg(feature = "connectome")]

//! Hybrid discovery runtime: Auto falls back to embed when no daemon
//! answers, the first-run seed is 0600 and never reaches stderr, and two
//! in-process nodes exchange hub frames over loopback QUIC.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use buran_connectome::link::HubLink;
use buran_connectome::runtime::{ConnectomeRuntime, DialError, RuntimeConfig};
use buran_hub_client::framing::{read_frame, write_frame};
use std::os::unix::fs::PermissionsExt;
use tokio::io::AsyncWriteExt;

/// `Runtime::build` probes `CONNECTOME_DIR` (not an argument). Tests that
/// start a runtime must point it at an empty directory, or a daemon the
/// developer happens to be running would attach and the embed fallback
/// would not be what ran. Parallel tests share the process, so the var
/// is swapped under this lock.
static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct ConnectomeDirGuard {
    prev: Option<std::ffi::OsString>,
}

impl ConnectomeDirGuard {
    fn set(dir: &Path) -> Self {
        let prev = std::env::var_os("CONNECTOME_DIR");
        // SAFETY: process-global, and every reader in this test binary
        // takes `ENV_LOCK` first. Restored in Drop before the lock releases
        // (the guard is declared after the lock, so it drops first).
        unsafe { std::env::set_var("CONNECTOME_DIR", dir) };
        Self { prev }
    }
}

impl Drop for ConnectomeDirGuard {
    fn drop(&mut self) {
        // SAFETY: same lock as `set`.
        unsafe {
            match self.prev.take() {
                Some(v) => std::env::set_var("CONNECTOME_DIR", v),
                None => std::env::remove_var("CONNECTOME_DIR"),
            }
        }
    }
}

/// Discovery backends off: the pinned tests are about mode, the seed, and
/// a loopback dial, not mDNS/NAT/PX.
fn quiet(dir: impl Into<PathBuf>) -> RuntimeConfig {
    RuntimeConfig::new()
        .seed_dir(dir)
        .mdns(false)
        .px_secs(0)
        .nat(false)
}

fn quiet_default_dir() -> RuntimeConfig {
    RuntimeConfig::new().mdns(false).px_secs(0).nat(false)
}

#[tokio::test]
async fn auto_mode_falls_back_to_embed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let _lock = ENV_LOCK.lock().await;
    let _env = ConnectomeDirGuard::set(dir.path());

    let (_rt, handle) = ConnectomeRuntime::start(quiet(dir.path()))
        .await
        .expect("no daemon on the IPC path must embed, not refuse");
    let mode = handle.mode().await.expect("status");
    assert_eq!(
        mode, "embed",
        "Mode::Auto with an empty CONNECTOME_DIR must resolve to embed"
    );
}

#[tokio::test]
async fn seed_file_permissions_and_no_logging() {
    // Child of the spawn below. libtest captures `eprintln!` in-process, so
    // the parent re-execs this test with `--nocapture` and reads the pipe.
    // A second `start` must reload the same identity: `create_new` on an
    // existing seed would fail here, which is the load path.
    if std::env::var_os("BURAN_SEED_STDERR_PROBE").is_some() {
        let (rt, _) = match ConnectomeRuntime::start(quiet_default_dir()).await {
            Ok(v) => v,
            Err(e) => {
                eprintln!("probe start failed: {e}");
                std::process::exit(1);
            }
        };
        let id = rt.crypto_id();
        drop(rt);
        match ConnectomeRuntime::start(quiet_default_dir()).await {
            Ok((rt2, _)) if rt2.crypto_id() == id => {
                eprintln!("seed-probe-ready");
                std::process::exit(0);
            }
            Ok(_) => {
                eprintln!("seed reloaded a different identity");
                std::process::exit(1);
            }
            Err(e) => {
                eprintln!("probe reload failed: {e}");
                std::process::exit(1);
            }
        }
    }

    let dir = tempfile::tempdir().expect("tempdir");
    let output = Command::new(std::env::current_exe().expect("current_exe"))
        .args([
            "--exact",
            "seed_file_permissions_and_no_logging",
            "--nocapture",
        ])
        .env("BURAN_SEED_STDERR_PROBE", "1")
        .env("CONNECTOME_DIR", dir.path())
        .env("RUST_BACKTRACE", "0")
        .output()
        .expect("spawn probe");

    let stderr = output.stderr;
    assert!(
        output.status.success(),
        "probe failed: {}",
        String::from_utf8_lossy(&stderr)
    );
    // The marker proves stderr was actually captured. An empty pipe would
    // make "seed bytes are absent" pass even if capture was broken.
    assert!(
        stderr
            .windows(b"seed-probe-ready".len())
            .any(|w| w == b"seed-probe-ready"),
        "stderr capture missed the probe marker: {}",
        String::from_utf8_lossy(&stderr)
    );

    // Default profile name and connectome's own dir rule: the file lands
    // at `$CONNECTOME_DIR/buran.key` (connectome-node's Profile stores
    // `{dir}/{name}.key`), not under a buran-private path.
    let seed_path = dir.path().join("buran.key");
    let contents = std::fs::read(&seed_path).unwrap_or_else(|e| {
        panic!("expected seed at {}: {e}", seed_path.display());
    });
    let mode = std::fs::metadata(&seed_path)
        .expect("metadata")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600, "seed must be owner-read/write only");

    assert!(
        !contains_slice(&stderr, &contents),
        "raw seed file bytes appeared on stderr"
    );
    let secret = &contents[8..];
    assert!(
        !contains_slice(&stderr, secret),
        "seed key material appeared on stderr"
    );
    let hex = hex_encode(&contents);
    let stderr_lower = String::from_utf8_lossy(&stderr).to_ascii_lowercase();
    assert!(
        !stderr_lower.contains(&hex),
        "hex-encoded seed appeared on stderr"
    );
}

#[tokio::test]
async fn dial_without_address_hints_reports_no_candidates() {
    let dir = tempfile::tempdir().expect("tempdir");
    let _lock = ENV_LOCK.lock().await;
    let _env = ConnectomeDirGuard::set(dir.path());
    // Separate directories: both default to the `buran` profile name, and
    // one directory would load one seed (one crypto-id).
    let (a, _) = ConnectomeRuntime::start(quiet(dir.path().join("a")))
        .await
        .expect("node A");
    let (b, _) = ConnectomeRuntime::start(quiet(dir.path().join("b")))
        .await
        .expect("node B");
    // B is live on loopback, but A has no hint and no cached announce.
    // mDNS/PX/DHT are off, so discovery cannot invent the address.
    let link = HubLink {
        crypto_id: b.crypto_id(),
        name: String::new(),
        v4: None,
        v6: None,
        protocol_version: 1,
        extra: Vec::new(),
    };
    match a.dial_hub(&link).await {
        Err(DialError::NoCandidates) => {}
        Err(other) => panic!("fallback dial must name an empty cache, got {other}"),
        Ok(_) => panic!("fallback dial must not yield a stream with an empty cache"),
    }
}

#[tokio::test]
async fn dial_hub_and_accept_session_exchange_frames_on_loopback() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (a, b) = {
        let _lock = ENV_LOCK.lock().await;
        let _env = ConnectomeDirGuard::set(dir.path());
        let (a, _) = ConnectomeRuntime::start(quiet(dir.path().join("a")))
            .await
            .expect("node A");
        let (b, _) = ConnectomeRuntime::start(quiet(dir.path().join("b")))
            .await
            .expect("node B");
        (a, b)
    };

    let bound = b.local_addr().expect("B listen address");
    // Bind is 0.0.0.0; a dial needs a concrete loopback address.
    let b_loopback = std::net::SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, bound.port()));
    let link = HubLink {
        crypto_id: b.crypto_id(),
        name: String::new(),
        v4: Some(b_loopback.to_string()),
        v6: None,
        protocol_version: 1,
        extra: Vec::new(),
    };

    // quinn does not deliver a bi-stream to accept_bi until the opener
    // writes. The first frame has to be in flight while B is accepting.
    let accept = b.accept_session();
    let dial = async {
        let (reader, mut writer) = a.dial_hub(&link).await.expect("A dials B by the link");
        write_frame(&mut writer, b"ping-from-a")
            .await
            .expect("write");
        writer.flush().await.expect("flush");
        (reader, writer)
    };
    let (dialed, accepted) = tokio::time::timeout(Duration::from_secs(20), async move {
        tokio::join!(dial, accept)
    })
    .await
    .expect("dial/accept timed out");

    // Keep the writer alive through the reverse frame. Dropping it sends
    // FIN; that is fine after the flush, but a reset would fail B's read.
    let (mut a_reader, _a_writer) = dialed;
    let (peer, (mut b_reader, mut b_writer)) = accepted.expect("B accepts A's session");
    assert_eq!(
        peer,
        a.crypto_id(),
        "accept side must yield the dialer's crypto-id"
    );

    let got = read_frame(&mut b_reader).await.expect("B reads A's frame");
    assert_eq!(got, b"ping-from-a");

    write_frame(&mut b_writer, b"pong-from-b")
        .await
        .expect("write");
    b_writer.flush().await.expect("flush");
    let got = read_frame(&mut a_reader).await.expect("A reads B's frame");
    assert_eq!(got, b"pong-from-b");
}

fn contains_slice(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0xf) as usize] as char);
    }
    out
}
