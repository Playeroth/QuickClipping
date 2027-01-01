use http::{header, Response, StatusCode};
use percent_encoding::percent_decode_str;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use thiserror::Error;

pub const MAX_RANGE_CHUNK_BYTES: u64 = 2 * 1024 * 1024; // 2 MB max per 206 response

#[derive(Debug, Error)]
pub enum ProtocolError {
    #[error("Access denied: path outside allowed media roots")]
    AccessDenied,
    #[error("File not found")]
    NotFound,
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

/// Parses an HTTP `Range: bytes=start-end` header and caps open-ended or huge ranges to `max_chunk`.
pub fn parse_range_header(header_val: &str, file_size: u64, max_chunk: u64) -> Option<(u64, u64)> {
    if file_size == 0 {
        return None;
    }
    let trimmed = header_val.trim();
    if trimmed.len() < 6 || !trimmed[..6].eq_ignore_ascii_case("bytes=") {
        return None;
    }
    let spec = &trimmed[6..];
    let first = spec.split(',').next()?.trim();
    let (start_str, end_str) = first.split_once('-')?;

    let (start, mut end) = if start_str.is_empty() {
        // Suffix range: bytes=-N
        let suffix: u64 = end_str.trim().parse().ok()?;
        if suffix == 0 {
            return None;
        }
        let s = file_size.saturating_sub(suffix);
        (s, file_size - 1)
    } else {
        let s: u64 = start_str.trim().parse().ok()?;
        if s >= file_size {
            return None;
        }
        let e = if end_str.trim().is_empty() {
            file_size - 1
        } else {
            end_str.trim().parse::<u64>().ok()?.min(file_size - 1)
        };
        if e < s {
            return None;
        }
        (s, e)
    };

    if max_chunk > 0 {
        end = end.min(start.saturating_add(max_chunk - 1)).min(file_size - 1);
    }
    Some((start, end))
}

fn is_allowed_media_ext(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase())
            .as_deref(),
        Some("mp4" | "mkv" | "m4a" | "ogg" | "jpg" | "jpeg" | "png" | "webp")
    )
}

/// Canonicalizes `raw_path` and guarantees it resides inside at least one canonicalized `allowed_roots`
/// and has an allowed media/image extension.
pub fn validate_media_path(
    raw_path: &Path,
    allowed_roots: &[PathBuf],
) -> Result<PathBuf, ProtocolError> {
    let canonical_target = std::fs::canonicalize(raw_path).map_err(|_| ProtocolError::NotFound)?;
    if !canonical_target.is_file() {
        return Err(ProtocolError::NotFound);
    }

    for root in allowed_roots {
        if let Ok(canonical_root) = std::fs::canonicalize(root) {
            if canonical_target.starts_with(&canonical_root) {
                if !is_allowed_media_ext(&canonical_target) {
                    return Err(ProtocolError::AccessDenied);
                }
                return Ok(canonical_target);
            }
        }
    }

    Err(ProtocolError::AccessDenied)
}

fn mime_for_path(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("mp4") => "video/mp4",
        Some("mkv") => "video/x-matroska",
        Some("m4a") => "audio/mp4",
        Some("ogg") => "audio/ogg",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("png") => "image/png",
        Some("webp") => "image/webp",
        _ => "application/octet-stream",
    }
}

/// Returns the allowlisted CORS origin for `http://media.localhost` requests.
/// Rejects arbitrary origins instead of replying with wildcard `*`.
pub fn allowed_cors_origin(origin_header: Option<&str>) -> Option<&'static str> {
    match origin_header.map(str::trim) {
        Some("http://tauri.localhost") => Some("http://tauri.localhost"),
        Some("https://tauri.localhost") => Some("https://tauri.localhost"),
        #[cfg(debug_assertions)]
        Some("http://localhost:1420") => Some("http://localhost:1420"),
        _ => None,
    }
}

fn apply_cors_headers(
    mut builder: http::response::Builder,
    allow_origin: Option<&'static str>,
    include_range_headers: bool,
) -> http::response::Builder {
    builder = builder.header(header::VARY, "Origin");
    if let Some(origin) = allow_origin {
        builder = builder.header(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin);
    }
    if include_range_headers {
        builder = builder
            .header(header::ACCESS_CONTROL_ALLOW_HEADERS, "Range, Content-Type")
            .header(
                header::ACCESS_CONTROL_EXPOSE_HEADERS,
                "Content-Range, Content-Length, Accept-Ranges",
            );
    }
    builder
}

/// Builds a `200 OK` or `206 Partial Content` response for a `media://` / `http://media.localhost/` request.
pub fn serve_media_request(
    uri_path_and_query: &str,
    range_header: Option<&str>,
    allowed_roots: &[PathBuf],
) -> Response<Vec<u8>> {
    serve_media_request_full(false, uri_path_and_query, range_header, None, allowed_roots)
}

/// Like `serve_media_request`, but skips disk reads and returns an empty body for `HEAD` requests.
pub fn serve_media_request_with_method(
    is_head: bool,
    uri_path_and_query: &str,
    range_header: Option<&str>,
    allowed_roots: &[PathBuf],
) -> Response<Vec<u8>> {
    serve_media_request_full(is_head, uri_path_and_query, range_header, None, allowed_roots)
}

/// Full handler for `http://media.localhost/` requests with strict origin-based CORS headers.
pub fn serve_media_request_full(
    is_head: bool,
    uri_path_and_query: &str,
    range_header: Option<&str>,
    origin_header: Option<&str>,
    allowed_roots: &[PathBuf],
) -> Response<Vec<u8>> {
    let allow_origin = allowed_cors_origin(origin_header);
    // Expected query format: /file?path=<percent-encoded-absolute-path>
    let (route, query) = uri_path_and_query
        .split_once('?')
        .unwrap_or((uri_path_and_query, ""));
    if route != "/file" {
        return error_response(StatusCode::NOT_FOUND, "not found", allow_origin);
    }
    let encoded_path = query
        .split('&')
        .find_map(|pair| pair.strip_prefix("path="))
        .unwrap_or("");

    let decoded = percent_decode_str(encoded_path).decode_utf8_lossy().to_string();
    if decoded.is_empty() {
        return error_response(StatusCode::BAD_REQUEST, "missing path query param", allow_origin);
    }

    let path = match validate_media_path(Path::new(&decoded), allowed_roots) {
        Ok(p) => p,
        Err(ProtocolError::AccessDenied) => {
            return error_response(StatusCode::FORBIDDEN, "access denied", allow_origin);
        }
        Err(_) => {
            return error_response(StatusCode::NOT_FOUND, "file not found", allow_origin);
        }
    };

    let Ok(mut file) = File::open(&path) else {
        return error_response(StatusCode::NOT_FOUND, "failed to open file", allow_origin);
    };
    let Ok(meta) = file.metadata() else {
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, "stat failed", allow_origin);
    };
    let file_size = meta.len();
    let content_type = mime_for_path(&path);

    if is_head {
        return apply_cors_headers(
            Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, content_type)
                .header(header::ACCEPT_RANGES, "bytes")
                .header(header::CONTENT_LENGTH, file_size.to_string()),
            allow_origin,
            true,
        )
        .body(Vec::new())
        .unwrap();
    }

    if let Some(range_val) = range_header {
        let Some((start, end)) = parse_range_header(range_val, file_size, MAX_RANGE_CHUNK_BYTES)
        else {
            return apply_cors_headers(
                Response::builder()
                    .status(StatusCode::RANGE_NOT_SATISFIABLE)
                    .header(header::CONTENT_RANGE, format!("bytes */{file_size}")),
                allow_origin,
                false,
            )
            .body(Vec::new())
            .unwrap();
        };

        let len = (end - start + 1) as usize;
        let mut buf = vec![0u8; len];
        if file.seek(SeekFrom::Start(start)).is_err() || file.read_exact(&mut buf).is_err() {
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, "read failed", allow_origin);
        }

        return apply_cors_headers(
            Response::builder()
                .status(StatusCode::PARTIAL_CONTENT)
                .header(header::CONTENT_TYPE, content_type)
                .header(header::ACCEPT_RANGES, "bytes")
                .header(header::CONTENT_LENGTH, len.to_string())
                .header(
                    header::CONTENT_RANGE,
                    format!("bytes {start}-{end}/{file_size}"),
                ),
            allow_origin,
            true,
        )
        .body(buf)
        .unwrap();
    }

    // Non-range request: thumbnails and audio previews need the whole file. Players always request
    // video by range, so only video is capped.
    let read_len = if content_type.starts_with("video/") {
        file_size.min(MAX_RANGE_CHUNK_BYTES * 8)
    } else {
        file_size
    } as usize;
    let mut buf = vec![0u8; read_len];
    if file.read_exact(&mut buf).is_err() {
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, "read failed", allow_origin);
    }

    apply_cors_headers(
        Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, content_type)
            .header(header::ACCEPT_RANGES, "bytes")
            .header(header::CONTENT_LENGTH, buf.len().to_string()),
        allow_origin,
        true,
    )
    .body(buf)
    .unwrap()
}

fn error_response(
    status: StatusCode,
    msg: &str,
    allow_origin: Option<&'static str>,
) -> Response<Vec<u8>> {
    apply_cors_headers(
        Response::builder()
            .status(status)
            .header(header::CONTENT_TYPE, "text/plain"),
        allow_origin,
        false,
    )
    .body(msg.as_bytes().to_vec())
    .unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn test_parse_range_header_caps_open_ended_chunk_to_2mb() {
        let size = 100 * 1024 * 1024; // 100 MB
        let (s, e) = parse_range_header("bytes=0-", size, MAX_RANGE_CHUNK_BYTES).unwrap();
        assert_eq!(s, 0);
        assert_eq!(e, MAX_RANGE_CHUNK_BYTES - 1);

        let (s2, e2) = parse_range_header("bytes=1000-1999", size, MAX_RANGE_CHUNK_BYTES).unwrap();
        assert_eq!((s2, e2), (1000, 1999));

        assert!(parse_range_header("bytes=999999999-", size, MAX_RANGE_CHUNK_BYTES).is_none());
        assert!(parse_range_header("bytes=500-200", size, MAX_RANGE_CHUNK_BYTES).is_none());
    }

    #[test]
    fn test_media_path_validation_blocks_traversal() {
        let base = tempdir().unwrap();
        let clips = base.path().join("clips");
        let secret = base.path().join("secret");
        std::fs::create_dir_all(&clips).unwrap();
        std::fs::create_dir_all(&secret).unwrap();

        let good_file = clips.join("clip1.mp4");
        let bad_file = secret.join("passwords.txt");
        std::fs::write(&good_file, b"mp4").unwrap();
        std::fs::write(&bad_file, b"secret").unwrap();

        let roots = vec![clips.clone()];
        assert!(validate_media_path(&good_file, &roots).is_ok());

        let traversal = clips.join("..").join("secret").join("passwords.txt");
        assert!(matches!(
            validate_media_path(&traversal, &roots),
            Err(ProtocolError::AccessDenied)
        ));

        let probe_json = clips.join("abc.probe.json");
        std::fs::write(&probe_json, b"{}").unwrap();
        assert!(matches!(
            validate_media_path(&probe_json, &roots),
            Err(ProtocolError::AccessDenied)
        ));
    }

    #[test]
    fn test_parse_range_header_is_case_insensitive_and_head_returns_empty_body() {
        assert_eq!(parse_range_header("Bytes=0-9", 100, 1024), Some((0, 9)));
        let base = tempdir().unwrap();
        let clip = base.path().join("sample.mp4");
        std::fs::write(&clip, vec![7u8; 512]).unwrap();
        let enc = percent_encoding::utf8_percent_encode(
            &clip.to_string_lossy(),
            percent_encoding::NON_ALPHANUMERIC,
        )
        .to_string();
        let resp = serve_media_request_with_method(
            true,
            &format!("/file?path={enc}"),
            None,
            &[base.path().to_path_buf()],
        );
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers().get(header::CONTENT_LENGTH).unwrap(), "512");
        assert!(resp.body().is_empty());

        let bad_route = serve_media_request_with_method(
            false,
            &format!("/other?path={enc}"),
            None,
            &[base.path().to_path_buf()],
        );
        assert_eq!(bad_route.status(), StatusCode::NOT_FOUND);
    }

    #[test]
    fn test_large_preview_audio_is_served_whole_without_range() {
        let base = tempdir().unwrap();
        let track = base.path().join("track.m4a");
        let size = 16 * 1024 * 1024 + 1;
        std::fs::write(&track, vec![7u8; size]).unwrap();
        let enc = percent_encoding::utf8_percent_encode(
            &track.to_string_lossy(),
            percent_encoding::NON_ALPHANUMERIC,
        )
        .to_string();
        let resp = serve_media_request_with_method(
            false,
            &format!("/file?path={enc}"),
            None,
            &[base.path().to_path_buf()],
        );
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.body().len(), size);
    }

    #[test]
    fn test_cors_allows_only_app_origins() {
        assert_eq!(
            allowed_cors_origin(Some("http://tauri.localhost")),
            Some("http://tauri.localhost")
        );
        assert_eq!(
            allowed_cors_origin(Some("https://tauri.localhost")),
            Some("https://tauri.localhost")
        );
        assert_eq!(allowed_cors_origin(Some("https://evil.example")), None);
        assert_eq!(allowed_cors_origin(None), None);

        let base = tempdir().unwrap();
        let clip = base.path().join("sample.mp4");
        std::fs::write(&clip, vec![7u8; 64]).unwrap();
        let enc = percent_encoding::utf8_percent_encode(
            &clip.to_string_lossy(),
            percent_encoding::NON_ALPHANUMERIC,
        )
        .to_string();

        let allowed = serve_media_request_full(
            true,
            &format!("/file?path={enc}"),
            None,
            Some("http://tauri.localhost"),
            &[base.path().to_path_buf()],
        );
        assert_eq!(
            allowed
                .headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .and_then(|v| v.to_str().ok()),
            Some("http://tauri.localhost")
        );

        let evil = serve_media_request_full(
            true,
            &format!("/file?path={enc}"),
            None,
            Some("https://evil.example"),
            &[base.path().to_path_buf()],
        );
        assert!(evil
            .headers()
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .is_none());
        assert_eq!(
            evil.headers()
                .get(header::VARY)
                .and_then(|v| v.to_str().ok()),
            Some("Origin")
        );
    }
}
