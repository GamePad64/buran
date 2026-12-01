//! Web-token middleware: `--web-token` gates `/api/*` (including the WS
//! upgrade). The token may arrive as `Authorization: Bearer <t>` or the
//! `?token=` query parameter (query form covers browser WebSocket, which
//! cannot set custom headers). Without a configured token everything is
//! allowed — the default loopback bind needs no auth.

use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

/// Extract the presented token from the request (Bearer header first,
/// then `?token=`). `None` when the client presented nothing. The scheme
/// match is case-insensitive per RFC 9110 §11.2 (auth-scheme is
/// case-insensitive); the token itself stays case-sensitive.
fn presented_token(headers: &HeaderMap, uri: &Uri) -> Option<String> {
    if let Some(token) = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.split_once(' '))
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
        .map(|(_, token)| token)
    {
        return Some(token.trim().to_string());
    }
    uri.query().and_then(|q| {
        q.split('&').find_map(|pair| {
            let (k, v) = pair.split_once('=')?;
            (k == "token").then(|| percent_decode(v))
        })
    })
}

/// Minimal percent-decoding for query values (`%XX` and `+` as space, the
/// `application/x-www-form-urlencoded` convention browsers use for WS
/// query strings). Invalid escapes pass through literally.
fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' => {
                // Need two hex digits after `%`; otherwise pass through.
                if let Some(b) = bytes
                    .get(i + 1..i + 3)
                    .and_then(|h| std::str::from_utf8(h).ok())
                    .and_then(|h| u8::from_str_radix(h, 16).ok())
                {
                    out.push(b);
                    i += 3;
                    continue;
                }
                out.push(b'%');
                i += 1;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Constant-time-ish comparison (equal-length XOR); not cryptographic
/// hardening, just avoiding the timing oracle of `==` on strings.
fn token_matches(presented: &str, configured: &str) -> bool {
    if presented.len() != configured.len() {
        return false;
    }
    presented
        .bytes()
        .zip(configured.bytes())
        .fold(0u8, |acc, (a, b)| acc | (a ^ b))
        == 0
}

/// Axum middleware: when `Some(token)` is configured, reject any `/api`
/// request that does not present it. Returns 401 (browser prompts) with a
/// `WWW-Authenticate: Bearer` hint.
pub async fn require_token(
    token: Option<String>,
    headers: HeaderMap,
    uri: Uri,
    request: Request,
    next: Next,
) -> Response {
    if let Some(expected) = &token {
        let ok = presented_token(&headers, &uri)
            .is_some_and(|presented| token_matches(&presented, expected));
        if !ok {
            return (
                StatusCode::UNAUTHORIZED,
                [("WWW-Authenticate", "Bearer")],
                "missing or invalid web token",
            )
                .into_response();
        }
    }
    next.run(request).await
}

/// Router-facing variant pulling the configured token from
/// [`crate::http::AppState`].
pub async fn api_auth(
    State(st): State<crate::http::AppState>,
    headers: HeaderMap,
    uri: Uri,
    request: Request,
    next: Next,
) -> Response {
    require_token(st.web_token, headers, uri, request, next).await
}
