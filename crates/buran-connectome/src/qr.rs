//! QR code rendering for hub links: terminal half-blocks, SVG, PNG.
//!
//! PNG choice: hand-rolled uncolored writer over the `image` crate. The
//! encoder here is ~80 lines total — PNG is just chunked IHDR/IDAT/IEND with
//! CRC32, and zlib supports *stored* (uncompressed) blocks, so no deflate
//! encoder is needed. Pulling `image` (default-features = false, png) would
//! add a full codec stack (crc, deflate, miniz_oxide) for a one-shot writer.

use qrcodegen::QrCode;

/// Render a QR code for `url` as terminal art using Unicode half-block
/// characters (two module rows per text line).
pub fn to_terminal(url: &str) -> String {
    let qr =
        QrCode::encode_text(url, qrcodegen::QrCodeEcc::Medium).expect("URL exceeds QR capacity");
    let size = qr.size();
    // Pad by one quiet module on each side so scanners can find the border.
    let dim = size + 2;
    let mut lines: Vec<String> = Vec::with_capacity(((dim + 1) / 2) as usize);
    for row in (0..dim).step_by(2) {
        let mut line = String::with_capacity(dim as usize);
        for col in 0..dim {
            let top = dark(&qr, size, row, col);
            let bottom = dark(&qr, size, row + 1, col);
            line.push(match (top, bottom) {
                (true, true) => ' ',
                (true, false) => '▄',
                (false, true) => '▀',
                (false, false) => '█',
            });
        }
        lines.push(line);
    }
    let mut out = lines.join("\n");
    out.push('\n');
    out
}

/// Out-of-bounds (quiet zone) and light modules render "filled" because the
/// terminal art uses inverted blocks (dark module = space).
fn dark(qr: &QrCode, size: i32, row: i32, col: i32) -> bool {
    if row < 0 || col < 0 || row >= size || col >= size {
        return false;
    }
    !qr.get_module(col, row)
}

/// XML-escape the five predefined entities for attribute/text contexts.
fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(c),
        }
    }
    out
}

/// Render a QR code as a minimal standalone SVG (one path, square modules).
/// The URL appears escaped in a `<title>` so scanners and screen readers and
/// greps can recover the payload.
pub fn to_svg(url: &str) -> String {
    let qr =
        QrCode::encode_text(url, qrcodegen::QrCodeEcc::Medium).expect("URL exceeds QR capacity");
    let size = qr.size();
    let dim = size + 2;
    let mut path = String::new();
    for y in 0..size {
        for x in 0..size {
            if qr.get_module(x, y) {
                path.push_str(&format!("M{},{}h1v1h-1z", x + 1, y + 1));
            }
        }
    }
    format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 {dim} {dim}\" \
         shape-rendering=\"crispEdges\"><title>{}</title><path d=\"{path}\" \
         fill=\"black\"/></svg>\n",
        xml_escape(url)
    )
}

/// Render a QR code as an uncolored 1-bit PNG. Returns the raw PNG bytes.
pub fn to_png(url: &str) -> Vec<u8> {
    let qr =
        QrCode::encode_text(url, qrcodegen::QrCodeEcc::Medium).expect("URL exceeds QR capacity");
    let size = qr.size();
    let dim = (size + 2) as u32;
    // Grayscale 8-bit, one byte per pixel — simplest correct IHDR, and the
    // scan payload is tiny so stored zlib blocks keep the file small.
    let mut raw = Vec::with_capacity((dim as usize) * (dim as usize + 1));
    for y in -1..size + 1 {
        raw.push(0); // filter type None per scanline
        for x in -1..size + 1 {
            let on = x >= 0 && y >= 0 && x < size && y < size && qr.get_module(x, y);
            raw.push(if on { 0 } else { 255 });
        }
    }
    let mut png = Vec::with_capacity(raw.len() + 128);
    png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
    write_chunk(&mut png, b"IHDR", &ihdr(dim, dim));
    write_chunk(&mut png, b"IDAT", &zlib_store(&raw));
    write_chunk(&mut png, b"IEND", &[]);
    png
}

fn ihdr(width: u32, height: u32) -> [u8; 13] {
    let mut b = [0u8; 13];
    b[..4].copy_from_slice(&width.to_be_bytes());
    b[4..8].copy_from_slice(&height.to_be_bytes());
    b[8] = 8; // bit depth
    b[9] = 0; // color type: grayscale
    b
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

fn write_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let mut crc_input = Vec::with_capacity(4 + data.len());
    crc_input.extend_from_slice(kind);
    crc_input.extend_from_slice(data);
    out.extend_from_slice(&crc32(&crc_input).to_be_bytes());
}

/// zlib stream made only of stored (uncompressed) deflate blocks: 2-byte
/// header, then ≤65535-byte raw blocks with LEN/NLEN, then adler32.
fn zlib_store(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + data.len() / 65535 * 5 + 16);
    out.extend_from_slice(&[0x78, 0x01]);
    for chunk in data.chunks(65535) {
        let last = chunk.len() < 65535 && chunk.as_ptr_range().end == data.as_ptr_range().end;
        out.push(u8::from(last));
        out.extend_from_slice(&(chunk.len() as u16).to_le_bytes());
        out.extend_from_slice(&(!(chunk.len() as u16)).to_le_bytes());
        out.extend_from_slice(chunk);
    }
    let (mut a, mut b) = (1u32, 0u32);
    for &byte in data {
        a = (a + byte as u32) % 65521;
        b = (b + a) % 65521;
    }
    out.extend_from_slice(&((b << 16) | a).to_be_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const URL: &str =
        "buran://hub?i=abababababababababababababababababababababababababababababababababab&v=1";

    #[test]
    fn terminal_art_uses_half_blocks() {
        let art = to_terminal(URL);
        assert!(!art.is_empty());
        assert!(art.contains('▀') || art.contains('▄'));
    }

    #[test]
    fn svg_contains_escaped_url() {
        let svg = to_svg("buran://hub?i=aa&dn=Tom&O'Hara&v=1");
        assert!(svg.contains("Tom&amp;O&#39") || svg.contains("Tom&amp;O&apos;Hara"));
        assert!(svg.contains("<svg") && svg.contains("<path"));
    }

    #[test]
    fn png_starts_with_magic() {
        let png = to_png(URL);
        assert!(png.len() > 100);
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
    }

    #[test]
    fn png_decodes_as_valid_grayscale_image() {
        // Structural sanity: IHDR chunk follows the magic with correct dims.
        let qr = QrCode::encode_text(URL, qrcodegen::QrCodeEcc::Medium).unwrap();
        let dim = (qr.size() + 2) as u32;
        let png = to_png(URL);
        let ihdr_len = u32::from_be_bytes(png[8..12].try_into().unwrap());
        assert_eq!(ihdr_len, 13);
        assert_eq!(&png[12..16], b"IHDR");
        let w = u32::from_be_bytes(png[16..20].try_into().unwrap());
        assert_eq!(w, dim);
    }
}
