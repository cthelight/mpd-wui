use std::collections::HashMap;

use axum::extract::{Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};

use axum::body::Bytes;

use crate::AppState;
use crate::error::ApiError;

use super::param;

const ART_CACHE_CONTROL: &str = "public, max-age=3600";

/// Upper bound on the art URI: the uri is interpolated into the cache key
/// and into the MPD protocol, so it must stay well under the protocol's
/// practical line cap.
const MAX_URI_LEN: usize = 4096;

pub async fn albumart(
    State(state): State<AppState>,
    Query(params): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let uri = param(&params, "uri").ok_or_else(|| ApiError::bad_request("missing ?uri="))?;
    // The uri is interpolated into protocol commands; a newline would inject
    // a second command (see `MpdClient`). Reject it as a client error before
    // any I/O happens.
    if uri.contains(['\n', '\r']) {
        return Err(ApiError::bad_request("uri contains a newline"));
    }
    if uri.len() > MAX_URI_LEN {
        return Err(ApiError::bad_request("uri too long"));
    }
    let key = format!("art:{uri}");
    let if_none_match = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok());

    if let Some(hit) = state.cache.get_art(&key) {
        if etag_matches(if_none_match, &hit.etag) {
            return Ok(not_modified(&hit.etag));
        }
        let mime = hit
            .mime
            .unwrap_or_else(|| "application/octet-stream".to_string());
        return Ok(art_response(hit.value, &hit.etag, &mime));
    }

    let (bytes, mime) = match state.client.read_picture(uri).await {
        Some(art) => art,
        None => return Err(ApiError::not_found("album art not found")),
    };
    let hit = state.cache.store_art(&key, Bytes::from(bytes), &mime);
    if etag_matches(if_none_match, &hit.etag) {
        return Ok(not_modified(&hit.etag));
    }
    Ok(art_response(hit.value, &hit.etag, &mime))
}

fn art_response(value: Bytes, etag: &str, mime: &str) -> Response {
    let mut headers = HeaderMap::new();
    // The mime may come from the server's `type:` line: treat an unparseable
    // value as opaque binary instead of panicking on external data.
    let content_type = mime
        .parse()
        .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream"));
    headers.insert(header::CONTENT_TYPE, content_type);
    headers.insert(
        header::CACHE_CONTROL,
        ART_CACHE_CONTROL
            .parse()
            .unwrap_or_else(|_| HeaderValue::from_static("no-cache")),
    );
    headers.insert(
        header::ETAG,
        etag.parse().unwrap_or_else(|_| HeaderValue::from_static("\"0\"")),
    );
    (headers, value).into_response()
}

fn not_modified(etag: &str) -> Response {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::ETAG,
        etag.parse().unwrap_or_else(|_| HeaderValue::from_static("\"0\"")),
    );
    (StatusCode::NOT_MODIFIED, headers).into_response()
}

fn etag_matches(if_none_match: Option<&str>, etag: &str) -> bool {
    let value = match if_none_match {
        Some(value) => value,
        None => return false,
    };
    let value = value.trim();
    if value == "*" {
        return true;
    }
    value.split(',').any(|candidate| candidate.trim() == etag)
}
