use buran_connectome::link::{HubLink, LinkError};

fn sample_url() -> String {
    let mut id = String::new();
    for i in 0..34 {
        id.push_str(&format!("{i:02x}"));
    }
    format!("buran://hub?i={id}&dn=My%20%D0%A5%D1%83%D0%B1&v4=10.0.0.1:7777&v=1")
}

#[test]
fn round_trip_with_encoded_name() {
    let parsed = HubLink::parse(&sample_url()).expect("parse");
    assert_eq!(parsed.name, "My Хуб");
    assert_eq!(parsed.v4.as_deref(), Some("10.0.0.1:7777"));
    assert_eq!(parsed.protocol_version, 1);
    assert!(parsed.extra.is_empty());
    let re = parsed.encode();
    let reparsed = HubLink::parse(&re).expect("reparse");
    assert_eq!(parsed, reparsed);
}

#[test]
fn encode_includes_v6_and_extra_keys() {
    let link = HubLink {
        crypto_id: [0u8; 34],
        name: String::new(),
        v4: None,
        v6: Some("[::1]:7777".to_owned()),
        protocol_version: 1,
        extra: vec![("future".to_owned(), "x".to_owned())],
    };
    let url = link.encode();
    // `v6` carries the RFC 3986 bracketed form verbatim, per the link spec.
    assert!(url.contains("&v6=[::1]:7777"));
    assert!(url.contains("&future=x"));
    let parsed = HubLink::parse(&url).expect("parse");
    assert_eq!(parsed.extra, vec![("future".to_owned(), "x".to_owned())]);
}

#[test]
fn parse_rejects_bad_links() {
    let good_hex: String = "ab".repeat(34);
    let cases: Vec<(String, LinkError)> = vec![
        // bad hex char
        (
            format!("buran://hub?i={}g{}&v=1", &good_hex[..67], &good_hex[67..]),
            LinkError::InvalidCryptoId,
        ),
        // 33 bytes (66 hex chars)
        (
            format!("buran://hub?i={}&v=1", "ab".repeat(33)),
            LinkError::InvalidCryptoId,
        ),
        // 35 bytes (70 hex chars)
        (
            format!("buran://hub?i={}&v=1", "ab".repeat(35)),
            LinkError::InvalidCryptoId,
        ),
        // uppercase hex
        (
            format!("buran://hub?i={}&v=1", "AB".repeat(34)),
            LinkError::InvalidCryptoId,
        ),
        // v=2
        (
            format!("buran://hub?i={good_hex}&v=2"),
            LinkError::UnsupportedVersion,
        ),
        // missing v
        (
            format!("buran://hub?i={good_hex}"),
            LinkError::UnsupportedVersion,
        ),
        // wrong scheme
        (
            format!("magnet://hub?i={good_hex}&v=1"),
            LinkError::WrongScheme("magnet".to_owned()),
        ),
    ];
    for (url, expected) in cases {
        assert_eq!(HubLink::parse(&url), Err(expected), "case: {url}");
    }
    assert_eq!(HubLink::parse("buran://hub"), Err(LinkError::MissingQuery));
    assert_eq!(HubLink::parse("buran://hub?"), Err(LinkError::MissingQuery));
}

#[test]
fn unknown_key_tolerance() {
    let good_hex: String = "cd".repeat(34);
    let url = format!("buran://hub?i={good_hex}&v=1&future=x");
    let parsed = HubLink::parse(&url).expect("parse");
    assert_eq!(parsed.extra, vec![("future".to_owned(), "x".to_owned())]);
}

#[test]
fn missing_name_defaults_to_empty() {
    let good_hex: String = "ef".repeat(34);
    let parsed = HubLink::parse(&format!("buran://hub?i={good_hex}&v=1")).expect("parse");
    assert_eq!(parsed.name, "");
}
