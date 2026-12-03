#![cfg(feature = "connectome")]

//! Transport bridge tests: the framing round-trip vectors from
//! buran-hub-client's framing suite (copied verbatim, see provenance note
//! below) must survive a trip over [`BridgeStream`] with byte-identical
//! payloads, and the `b'J'` dialect handshake must survive
//! `HubConnection::connect_over`.

use tokio::io::{AsyncReadExt, AsyncWriteExt};

use buran_connectome::transport::{BridgeStream, bridge_stream};
use buran_hub_client::framing::{self, encode_frame, read_frame, write_frame};
use buran_hub_client::protocol::HubRequest;
use buran_hub_client::transport::{HubConnection, RawSocket};

/// Framing round-trip vectors, copied verbatim from
/// `crates/buran-hub-client/src/framing.rs` (`read_frame_roundtrips` and
/// `encode_frame_prefixes_length` fixtures), plus a dialect-lookalike and
/// a padding vector that crosses the 64-byte duplex boundary, so this suite
/// pins byte-identity across the bridge exactly where the framing tests
/// pin it over a plain duplex.
fn framing_vectors() -> Vec<Vec<u8>> {
    vec![
        b"{}".to_vec(),
        br#"{"a":1}"#.to_vec(),
        b"J".to_vec(), // a payload that merely looks like the dialect byte
        vec![0u8; 64], // 4-byte length prefix + payload exceeds the duplex buffer
    ]
}

/// One in-process stand-in for `SessionHandle::open_stream()`: duplex halves
/// joined by [`bridge_stream`], with the peer's two directions exposed as
/// plain duplex streams (each duplex is used in one direction only).
///
/// The unused halves are stored, not dropped. Dropping either half of a
/// duplex tears that direction down (the peer sees EOF / broken pipe).
struct BridgeEnds {
    client: BridgeStream<
        tokio::io::WriteHalf<tokio::io::DuplexStream>,
        tokio::io::ReadHalf<tokio::io::DuplexStream>,
    >,
    hub_reader: tokio::io::DuplexStream,
    hub_writer: tokio::io::DuplexStream,
    _keep: (
        tokio::io::ReadHalf<tokio::io::DuplexStream>,
        tokio::io::WriteHalf<tokio::io::DuplexStream>,
    ),
}

fn bridge_pair() -> BridgeEnds {
    // client -> bridge -> hub (client's writes reach the hub's reader).
    let (client_out, hub_in) = tokio::io::duplex(64);
    // hub -> bridge -> client (hub's writes reach the bridge's reader).
    let (hub_out, client_in) = tokio::io::duplex(64);
    // `tokio::io::split` yields (reader, writer): keep the write half of
    // the client→hub direction and the read half of the hub→client direction.
    let (dead_client_reader, to_hub) = tokio::io::split(client_out);
    let (from_hub, dead_hub_writer) = tokio::io::split(client_in);
    BridgeEnds {
        client: bridge_stream(to_hub, from_hub),
        hub_reader: hub_in,
        hub_writer: hub_out,
        _keep: (dead_client_reader, dead_hub_writer),
    }
}

#[tokio::test]
async fn framing_vectors_pass_over_bridge() {
    let mut ends = bridge_pair();

    // Client end: `RawSocket::from_io` over the bridge, exactly the shape
    // a connectome-backed accept path would produce.
    let (bridge_reader, bridge_writer) = tokio::io::split(ends.client);
    let mut client = RawSocket::from_io(bridge_reader, bridge_writer);

    // Dialect handshake across the bridge (raw bytes, not framed). RawSocket
    // delegates AsyncRead/AsyncWrite to the halves, so the dialect byte does
    // not need a separate accessor.
    client.write_all(&[framing::DIALECT_BYTE]).await.unwrap();
    let mut answer = [0u8; 1];
    ends.hub_reader.read_exact(&mut answer).await.unwrap();
    assert_eq!(answer[0], framing::DIALECT_BYTE, "b'J' crosses the bridge");
    ends.hub_writer
        .write_all(&[framing::DIALECT_BYTE])
        .await
        .unwrap();
    let mut answer = [0u8; 1];
    client.read_exact(&mut answer).await.unwrap();
    assert_eq!(answer[0], framing::DIALECT_BYTE);

    // Each framing vector must arrive byte-identical and echo back
    // byte-identical. Read and write are joined: a frame larger than the
    // duplex buffer cannot finish `write_all` until the peer reads, so a
    // sequential write-then-read on one task would deadlock.
    for vector in framing_vectors() {
        let (wrote, seen) = tokio::join!(
            write_frame(&mut client, &vector),
            read_frame(&mut ends.hub_reader),
        );
        wrote.unwrap();
        let seen = seen.unwrap();
        assert_eq!(seen, vector, "hub must see the exact vector bytes");
        let echo = encode_frame(&seen);
        let (echoed_write, echoed) =
            tokio::join!(ends.hub_writer.write_all(&echo), read_frame(&mut client),);
        echoed_write.unwrap();
        assert_eq!(
            echoed.unwrap(),
            vector,
            "client must get the exact vector back"
        );
    }
}

#[tokio::test]
async fn connect_over_handshakes_and_correlates_over_bridge() {
    let mut ends = bridge_pair();

    let (bridge_reader, bridge_writer) = tokio::io::split(ends.client);
    let client_task = tokio::spawn(async move {
        let mut conn = HubConnection::connect_over(bridge_reader, bridge_writer)
            .await
            .expect("handshake over bridge");
        conn.send(HubRequest::ListSessions).await.unwrap()
    });

    // Hub side: b'J' handshake (answer immediately — the client blocks on
    // it before sending any request), then one framed request echoed as a
    // JSON-RPC response with the matching id.
    let mut dialect = [0u8; 1];
    ends.hub_reader.read_exact(&mut dialect).await.unwrap();
    assert_eq!(dialect[0], framing::DIALECT_BYTE);
    ends.hub_writer
        .write_all(&[framing::DIALECT_BYTE])
        .await
        .unwrap();
    let req = read_frame(&mut ends.hub_reader).await.unwrap();
    let req: serde_json::Value = serde_json::from_slice(&req).unwrap();
    let resp = serde_json::json!({
        "jsonrpc": "2.0",
        "id": req["id"],
        "result": {"sessions": []}
    });
    let resp_frame = encode_frame(&serde_json::to_vec(&resp).unwrap());
    // Same buffer-vs-frame constraint as the vector test: the request frame
    // may exceed the duplex, and the response write must not race the
    // client's read on a single task. The client task is already reading
    // (it is blocked in `send`), so this write is concurrent with that read.
    ends.hub_writer.write_all(&resp_frame).await.unwrap();

    let result = client_task.await.unwrap();
    assert_eq!(result["sessions"], serde_json::json!([]));
}

#[tokio::test]
async fn raw_socket_connect_unix_roundtrips_over_real_socket() {
    // The unix path must remain behaviorally unchanged: handshake, framed
    // write/read through `RawSocket`, split and reassemble via
    // `into_parts`/`from_parts`.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hub.sock");
    let listener = tokio::net::UnixListener::bind(&path).unwrap();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut buf = [0u8; 1];
        stream.read_exact(&mut buf).await.unwrap();
        assert_eq!(buf[0], framing::DIALECT_BYTE);
        stream.write_all(&[framing::DIALECT_BYTE]).await.unwrap();
        // One echo before `into_parts`/`from_parts`, one after.
        for _ in 0..2 {
            let frame = framing::read_frame(&mut stream).await.unwrap();
            framing::write_frame(&mut stream, &frame).await.unwrap();
        }
    });
    let mut client = RawSocket::connect_unix(&path).await.unwrap();
    // The handshake already happened inside `connect_unix`; the server
    // now expects a framed request.
    client.write_frame(b"ping").await.unwrap();
    let frame = client.read_frame().await.unwrap();
    assert_eq!(frame, b"ping");
    let (reader, writer) = client.into_parts();
    let mut client = RawSocket::from_parts(reader, writer);
    client.write_frame(b"pong").await.unwrap();
    let frame = client.read_frame().await.unwrap();
    assert_eq!(frame, b"pong");
    server.await.unwrap();
}
