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
    let spec = header_val.trim().strip_prefix("bytes=")?;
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

/// Canonicalizes `raw_path` and guarantees it resides inside at least one canonicalized `allowed_roots`.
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

/// Builds a `200 OK` or `206 Partial Content` response for a `media://` / `http://media.localhost/` request.
pub fn serve_media_request(
    uri_path_and_query: &str,
    range_header: Option<&str>,
    allowed_roots: &[PathBuf],
) -> Response<Vec<u8>> {
    // Expected query format: /file?path=<percent-encoded-absolute-path>
    let query = uri_path_and_query
        .split_once('?')
        .map(|(_, q)| q)
        .unwrap_or("");
    let encoded_path = query
        .split('&')
        .find_map(|pair| pair.strip_prefix("path="))
        .unwrap_or("");

    let decoded = percent_decode_str(encoded_path).decode_utf8_lossy().to_string();
    if decoded.is_empty() {
        return error_response(StatusCode::BAD_REQUEST, "missing path query param");
    }

    let path = match validate_media_path(Path::new(&decoded), allowed_roots) {
        Ok(p) => p,
        Err(ProtocolError::AccessDenied) => {
            return error_response(StatusCode::FORBIDDEN, "access denied");
        }
        Err(_) => {
            return error_response(StatusCode::NOT_FOUND, "file not found");
        }
    };

    let Ok(mut file) = File::open(&path) else {
        return error_response(StatusCode::NOT_FOUND, "failed to open file");
    };
    let Ok(meta) = file.metadata() else {
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, "stat failed");
    };
    let file_size = meta.len();
    let content_type = mime_for_path(&path);

    if let Some(range_val) = range_header {
        let Some((start, end)) = parse_range_header(range_val, file_size, MAX_RANGE_CHUNK_BYTES)
        else {
            return Response::builder()
                .status(StatusCode::RANGE_NOT_SATISFIABLE)
                .header(header::CONTENT_RANGE, format!("bytes */{file_size}"))
                .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
                .body(Vec::new())
                .unwrap();
        };

        let len = (end - start + 1) as usize;
        let mut buf = vec![0u8; len];
        if file.seek(SeekFrom::Start(start)).is_err() || file.read_exact(&mut buf).is_err() {
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, "read failed");
        }

        return Response::builder()
            .status(StatusCode::PARTIAL_CONTENT)
            .header(header::CONTENT_TYPE, content_type)
            .header(header::ACCEPT_RANGES, "bytes")
            .header(header::CONTENT_LENGTH, len.to_string())
            .header(
                header::CONTENT_RANGE,
                format!("bytes {start}-{end}/{file_size}"),
            )
            .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
            .header(header::ACCESS_CONTROL_ALLOW_HEADERS, "Range, Content-Type")
            .header(
                header::ACCESS_CONTROL_EXPOSE_HEADERS,
                "Content-Range, Content-Length, Accept-Ranges",
            )
            .body(buf)
            .unwrap();
    }

    // Non-range request (e.g. JPEG thumbnails or small audio files)
    let read_len = file_size.min(MAX_RANGE_CHUNK_BYTES * 8) as usize;
    let mut buf = vec![0u8; read_len];
    if file.read_exact(&mut buf).is_err() {
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, "read failed");
    }

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CONTENT_LENGTH, buf.len().to_string())
        .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
        .header(header::ACCESS_CONTROL_ALLOW_HEADERS, "Range, Content-Type")
        .header(
            header::ACCESS_CONTROL_EXPOSE_HEADERS,
            "Content-Range, Content-Length, Accept-Ranges",
        )
        .body(buf)
        .unwrap()
}

fn error_response(status: StatusCode, msg: &str) -> Response<Vec<u8>> {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "text/plain")
        .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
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
    }
}
