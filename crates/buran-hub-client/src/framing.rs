//! Length-delimited JSON framing over the hub unix socket.
//!
//! Wire format (v1, agreed dialect): first byte `b'J'` sent by the client,
//! answered by the hub, then frames of `u32` little-endian length prefix +
//! JSON payload. Kept pub so the hub server side reuses the same framing.

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Client dialect byte announcing the length-delimited JSON dialect.
pub const DIALECT_BYTE: u8 = b'J';

/// Hard ceiling on one frame. A corrupt length prefix must fail the
/// connection instead of attempting a multi-gigabyte allocation (fixed in
/// Task 4: the initial `read_frame` trusted the prefix).
pub const MAX_FRAME_SIZE: u32 = 16 * 1024 * 1024;

/// Encode one frame: 4-byte LE length prefix + payload.
pub fn encode_frame(payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + payload.len());
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(payload);
    out
}

/// Read one full frame payload from the reader. Errors when the declared
/// length exceeds [`MAX_FRAME_SIZE`].
pub async fn read_frame<R: AsyncRead + Unpin>(reader: &mut R) -> std::io::Result<Vec<u8>> {
    let mut len_buf = [0u8; 4];
    reader.read_exact(&mut len_buf).await?;
    let len = u32::from_le_bytes(len_buf);
    if len > MAX_FRAME_SIZE {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("frame of {len} bytes exceeds the {MAX_FRAME_SIZE}-byte limit"),
        ));
    }
    let mut payload = vec![0u8; len as usize];
    reader.read_exact(&mut payload).await?;
    Ok(payload)
}

/// Write one frame to the writer.
pub async fn write_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    payload: &[u8],
) -> std::io::Result<()> {
    writer.write_all(&encode_frame(payload)).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_frame_prefixes_length() {
        let payload = b"{}";
        let frame = encode_frame(payload);
        assert_eq!(&frame[..4], &2u32.to_le_bytes());
        assert_eq!(&frame[4..], b"{}");
    }

    #[tokio::test]
    async fn read_frame_roundtrips() {
        let (mut tx, mut rx) = tokio::io::duplex(64);
        tx.write_all(&encode_frame(b"{\"a\":1}")).await.unwrap();
        drop(tx);
        let frame = read_frame(&mut rx).await.unwrap();
        assert_eq!(frame, b"{\"a\":1}");
    }

    #[tokio::test]
    async fn read_frame_rejects_oversized_prefix() {
        let (mut tx, mut rx) = tokio::io::duplex(64);
        let huge = MAX_FRAME_SIZE + 1;
        tx.write_all(&huge.to_le_bytes()).await.unwrap();
        drop(tx);
        let err = read_frame(&mut rx).await.unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    }
}
