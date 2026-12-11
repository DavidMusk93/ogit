//! Embedded single-page frontend (same pattern as ostore: one static HTML
//! document, ETag + 304, no build step).

use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};

const UI_HTML: &str = include_str!("ui.html");

pub async fn handler(headers: HeaderMap) -> Response {
    static ETAG: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
        use sha2::Digest;
        let mut hasher = sha2::Sha256::new();
        hasher.update(UI_HTML.as_bytes());
        format!("\"{:x}\"", hasher.finalize())
    });
    let etag = ETAG.as_str();
    if let Some(if_none_match) = headers.get(header::IF_NONE_MATCH) {
        if if_none_match
            .to_str()
            .map(|s| s.trim() == etag || s.trim() == "*")
            .unwrap_or(false)
        {
            return (
                StatusCode::NOT_MODIFIED,
                [
                    (header::ETAG, etag),
                    (header::CACHE_CONTROL, "public, max-age=0, must-revalidate"),
                ],
            )
                .into_response();
        }
    }
    (
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::ETAG, etag),
            (header::CACHE_CONTROL, "public, max-age=0, must-revalidate"),
        ],
        UI_HTML,
    )
        .into_response()
}
