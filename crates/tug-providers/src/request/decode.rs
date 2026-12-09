//! Bounded decompression of compressed request bodies (`content-encoding:
//! zstd`, `gzip`, `x-gzip`, or `deflate`) so [`super::read_request`] and
//! [`super::read_codex_request`] can read `model`, `stream`, and reasoning
//! effort when a client (such as `codex-cli`) compresses JSON payloads.
//!
//! The proxy still relays the original compressed bytes upstream untouched.
//! Uncompressed requests return [`Cow::Borrowed`] with zero allocation.

use std::borrow::Cow;
use std::io::Read;

use flate2::read::{GzDecoder, ZlibDecoder};
use http::HeaderMap;
use http::header::CONTENT_ENCODING;
use ruzstd::decoding::StreamingDecoder;

/// Maximum decompressed bytes read while scanning a compressed request body.
/// Bounds memory against decompression bombs while covering real prompts.
const MAX_DECOMPRESSED_BYTES: usize = 16 * 1024 * 1024;

/// Decodes `body` according to `headers`'s `content-encoding`, returning a
/// borrowed slice when no decompression applies or when decoding fails or
/// exceeds [`MAX_DECOMPRESSED_BYTES`].
pub(super) fn body<'a>(headers: &HeaderMap, body: &'a [u8]) -> Cow<'a, [u8]> {
    if body.is_empty() {
        return Cow::Borrowed(body);
    }
    let Some(encoding) = single_encoding(headers) else {
        return Cow::Borrowed(body);
    };
    let decoded = match encoding {
        Encoding::Identity => return Cow::Borrowed(body),
        Encoding::Zstd => decode_zstd(body),
        Encoding::Gzip => decode_bounded(GzDecoder::new(body)),
        Encoding::Deflate => decode_bounded(ZlibDecoder::new(body)),
    };
    match decoded {
        Some(bytes) => Cow::Owned(bytes),
        None => Cow::Borrowed(body),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Encoding {
    Identity,
    Zstd,
    Gzip,
    Deflate,
}

fn single_encoding(headers: &HeaderMap) -> Option<Encoding> {
    let mut values = headers.get_all(CONTENT_ENCODING).iter();
    let first = values.next()?;
    if values.next().is_some() {
        return None;
    }
    let token = first.to_str().ok()?.trim();
    if token.eq_ignore_ascii_case("identity") || token.is_empty() {
        Some(Encoding::Identity)
    } else if token.eq_ignore_ascii_case("zstd") {
        Some(Encoding::Zstd)
    } else if token.eq_ignore_ascii_case("gzip") || token.eq_ignore_ascii_case("x-gzip") {
        Some(Encoding::Gzip)
    } else if token.eq_ignore_ascii_case("deflate") {
        Some(Encoding::Deflate)
    } else {
        None
    }
}

fn decode_zstd(body: &[u8]) -> Option<Vec<u8>> {
    let decoder = StreamingDecoder::new(body).ok()?;
    decode_bounded(decoder)
}

fn decode_bounded<R: Read>(reader: R) -> Option<Vec<u8>> {
    let limit = u64::try_from(MAX_DECOMPRESSED_BYTES).unwrap_or(u64::MAX);
    let mut out = Vec::new();
    let read = reader
        .take(limit.saturating_add(1))
        .read_to_end(&mut out)
        .ok()?;
    if read > MAX_DECOMPRESSED_BYTES {
        return None;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use flate2::Compression;
    use flate2::write::{GzEncoder, ZlibEncoder};
    use http::HeaderValue;

    use super::*;

    fn headers_with(encoding: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(CONTENT_ENCODING, HeaderValue::from_str(encoding).unwrap());
        h
    }

    #[test]
    fn uncompressed_and_identity_borrow_without_copying() {
        let raw = br#"{"model":"gpt-5.4","stream":true}"#;
        assert!(matches!(body(&HeaderMap::new(), raw), Cow::Borrowed(_)));
        assert!(matches!(
            body(&headers_with("identity"), raw),
            Cow::Borrowed(_)
        ));
    }

    #[test]
    fn decodes_gzip_and_deflate_request_bodies() {
        let raw = br#"{"model":"gpt-5.4","stream":true,"reasoning":{"effort":"high"}}"#;

        let mut gz = GzEncoder::new(Vec::new(), Compression::fast());
        gz.write_all(raw).unwrap();
        let gz_bytes = gz.finish().unwrap();
        assert_eq!(body(&headers_with("gzip"), &gz_bytes).as_ref(), raw);

        let mut zl = ZlibEncoder::new(Vec::new(), Compression::fast());
        zl.write_all(raw).unwrap();
        let zl_bytes = zl.finish().unwrap();
        assert_eq!(body(&headers_with("deflate"), &zl_bytes).as_ref(), raw);
    }

    #[test]
    fn decodes_zstd_request_body_and_falls_back_on_corrupt_bytes() {
        // Minimal valid single-frame zstd (raw uncompressed block, last=1) of
        // `{"model":"gpt-5.4","stream":true}` (33 bytes):
        // magic 28 b5 2f fd | FHD 20 (single-segment, 1-byte FCS) | FCS 0x21 (33)
        // block header (3 bytes LE): last=1 | type=0 (raw) | size=33 -> (33 << 3) | 1 = 265 = 0x000109
        let payload = br#"{"model":"gpt-5.4","stream":true}"#;
        let mut frame = vec![0x28, 0xb5, 0x2f, 0xfd, 0x20, 33, 0x09, 0x01, 0x00];
        frame.extend_from_slice(payload);
        assert_eq!(body(&headers_with("zstd"), &frame).as_ref(), payload);

        // Corrupt bytes degrade cleanly to the raw slice without erroring.
        let bad = b"not-a-zstd-frame";
        assert_eq!(body(&headers_with("zstd"), bad).as_ref(), bad);
    }
}
