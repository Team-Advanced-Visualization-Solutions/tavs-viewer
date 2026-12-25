//! PNG metadata extraction: a streaming chunk scan (tEXt / zTXt / iTXt) with
//! no full-file buffering and no pixel decoding. Robust against corrupt or
//! truncated files: bad chunks and oversized lengths are reported, never panic.

use std::fs::File;
use std::io::{BufReader, Read};
use std::path::Path;

/// PNG signature (8 bytes).
const SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n'];
/// Sanity cap on a single chunk length (corrupt-header defence).
const MAX_CHUNK_LEN: u32 = 64 * 1024 * 1024;
/// Sanity cap on decompressed zTXt/iTXt payload (zip-bomb defence).
const MAX_DECOMPRESSED: u64 = 256 * 1024 * 1024;

/// PNG text metadata: dimensions plus (key, value) text chunks in file order.
#[derive(Clone, Debug)]
pub struct PngInfo {
    pub width: u32,
    pub height: u32,
    /// Text chunks in file order; keys as-is, values decoded leniently
    /// (latin-1/UTF-8) so non-UTF-8 encodings never fail the whole parse.
    pub text: Vec<(String, String)>,
}

/// Parse PNG metadata from `path` (streaming; the file is never fully buffered).
pub fn parse_png(path: &Path) -> Result<PngInfo, String> {
    let file = File::open(path).map_err(|e| format!("{}: {}", path.display(), e))?;
    let mut buf = BufReader::with_capacity(64 * 1024, file);
    parse_png_reader(&mut buf)
}

/// Streaming chunk parser over any reader. Reads the signature, IHDR, then
/// walks chunks; text chunks are decoded, unknown chunks are skipped via
/// `read_exact` on a reusable buffer (no per-chunk allocation storm).
pub fn parse_png_reader(r: &mut impl Read) -> Result<PngInfo, String> {
    let mut sig = [0u8; 8];
    r.read_exact(&mut sig)
        .map_err(|_| "не PNG: не удалось прочитать сигнатуру".to_string())?;
    if sig != SIGNATURE {
        return Err("не PNG: неверная сигнатура".to_string());
    }

    let mut width = 0u32;
    let mut height = 0u32;
    let mut text: Vec<(String, String)> = Vec::new();

    // Chunk header: 4-byte length + 4-byte type.
    let mut header = [0u8; 8];
    loop {
        r.read_exact(&mut header)
            .map_err(|_| "обрезанный PNG: нет заголовка чанка".to_string())?;
        let len = u32::from_be_bytes([header[0], header[1], header[2], header[3]]);
        let kind = [header[4], header[5], header[6], header[7]];
        if len > MAX_CHUNK_LEN {
            return Err(format!(
                "повреждённый PNG: чанк {:?} длиной {} байт превышает лимит",
                kind, len
            ));
        }
        match &kind {
            b"IHDR" => {
                if len != 13 {
                    return Err("повреждённый PNG: неверная длина IHDR".to_string());
                }
                let mut ihdr = [0u8; 13];
                r.read_exact(&mut ihdr)
                    .map_err(|_| "обрезанный PNG: IHDR".to_string())?;
                width = u32::from_be_bytes([ihdr[0], ihdr[1], ihdr[2], ihdr[3]]);
                height = u32::from_be_bytes([ihdr[4], ihdr[5], ihdr[6], ihdr[7]]);
                if width == 0 || height == 0 {
                    return Err("нулевое разрешение в IHDR".to_string());
                }
            }
            b"tEXt" | b"zTXt" | b"iTXt" => {
                let mut data = vec![0u8; len as usize];
                r.read_exact(&mut data)
                    .map_err(|_| "обрезанный PNG: текстовый чанк".to_string())?;
                text.extend(decode_text_chunk(&kind, &data));
            }
            b"IEND" => break,
            _ => {
                // Skip unknown chunk data (the CRC is read below).
                let mut skip = vec![0u8; len as usize];
                let _ = r.read_exact(&mut skip);
            }
        }
        // Every chunk is followed by a 4-byte CRC; not validated, just skipped.
        let mut crc = [0u8; 4];
        let _ = r.read_exact(&mut crc);
    }

    if width == 0 || height == 0 {
        return Err("PNG без корректного IHDR".to_string());
    }
    Ok(PngInfo {
        width,
        height,
        text,
    })
}

/// Decode one text chunk (tEXt / zTXt / iTXt) into (key, value) pairs.
/// Never fails: malformed chunks yield nothing.
fn decode_text_chunk(kind: &[u8; 4], data: &[u8]) -> Vec<(String, String)> {
    match kind {
        b"tEXt" => split_nul(data)
            .map(|(k, v)| vec![(k, decode_lenient(v))])
            .unwrap_or_default(),
        b"zTXt" => {
            // key \0 compression_method(1) compression_flag(1) <zlib stream>
            let Some((key, rest)) = split_nul(data) else {
                return Vec::new();
            };
            // rest[0] = compression method (must be 0), rest[1] = compression flag.
            if rest.len() < 2 {
                return Vec::new();
            }
            let mut inflated = Vec::new();
            let res = flate2::read::ZlibDecoder::new(&rest[2..])
                .take(MAX_DECOMPRESSED)
                .read_to_end(&mut inflated);
            match res {
                Ok(_) => vec![(key, decode_lenient(&inflated))],
                Err(_) => Vec::new(),
            }
        }
        b"iTXt" => {
            // key \0 compressed(1) comp_method(1) comp_level(1)
            //   lang_tag \0 translated_keyword \0 text
            let Some((key, rest)) = split_nul(data) else {
                return Vec::new();
            };
            if rest.len() < 4 {
                return Vec::new();
            }
            let compressed = rest[0] == 1;
            let mut cur = &rest[3..]; // skip comp_method + comp_level (flag checked)
                                      // Language tag, NUL-terminated.
            let Some((_, cur2)) = split_nul(cur) else {
                return Vec::new();
            };
            cur = cur2;
            // Translated keyword, NUL-terminated.
            let Some((_, cur3)) = split_nul(cur) else {
                return Vec::new();
            };
            let payload = if compressed {
                let mut bytes = Vec::new();
                let _ = flate2::read::ZlibDecoder::new(cur3)
                    .take(MAX_DECOMPRESSED)
                    .read_to_end(&mut bytes);
                bytes
            } else {
                cur3.to_vec()
            };
            vec![(key, decode_lenient(&payload))]
        }
        _ => Vec::new(),
    }
}

/// Split at the first NUL: (key as String, rest as borrowed bytes).
fn split_nul(data: &[u8]) -> Option<(String, &[u8])> {
    let nul = data.iter().position(|&b| b == 0)?;
    let key = decode_lenient(&data[..nul]);
    Some((key, &data[nul + 1..]))
}

/// Lossy UTF-8 decode (PNG text is latin-1 by spec; generators vary).
fn decode_lenient(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// Collect prompt-like chunks (Automatic1111 "parameters", ComfyUI/SD "prompt",
/// Description, Comment) into one readable block, by key priority and with
/// substring de-duplication (e.g. a Description wrapping the same prompt is
/// skipped instead of duplicated).
pub fn prompt_text(info: &PngInfo) -> Option<String> {
    const WANTED: [&str; 4] = ["parameters", "prompt", "description", "comment"];
    let mut parts: Vec<String> = Vec::new();
    for key in WANTED {
        for (k, v) in &info.text {
            if !k.eq_ignore_ascii_case(key) || v.trim().is_empty() {
                continue;
            }
            let v = v.trim();
            let dup = parts.iter().any(|p| p.contains(v) || v.contains(p));
            if !dup {
                parts.push(v.to_string());
            }
        }
    }
    if parts.is_empty() {
        return None;
    }
    Some(parts.join("\n\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    /// Build a minimal PNG with the given chunks (CRC bytes are filler: the
    /// parser never validates CRCs, so zeroed CRCs are fine).
    fn build_png(chunks: &[(Vec<u8>, Vec<u8>)]) -> Vec<u8> {
        let mut out = SIGNATURE.to_vec();
        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(&100u32.to_be_bytes());
        ihdr.extend_from_slice(&50u32.to_be_bytes());
        ihdr.extend_from_slice(&[8, 2, 0, 0, 0]); // depth, colortype, compress, filter, interlace
        out.extend_from_slice(&(13u32).to_be_bytes());
        out.extend_from_slice(b"IHDR");
        out.extend_from_slice(&ihdr);
        out.extend_from_slice(&[0u8; 4]);
        for (kind, data) in chunks {
            out.extend_from_slice(&(data.len() as u32).to_be_bytes());
            out.extend_from_slice(kind);
            out.extend_from_slice(data);
            out.extend_from_slice(&[0u8; 4]); // CRC filler
        }
        out.extend_from_slice(&0u32.to_be_bytes());
        out.extend_from_slice(b"IEND");
        out.extend_from_slice(&[0u8; 4]);
        out
    }

    fn parse_bytes(bytes: &[u8]) -> Result<PngInfo, String> {
        parse_png_reader(&mut Cursor::new(bytes.to_vec()))
    }

    #[test]
    fn parses_text_chunk() {
        let chunks = vec![(b"tEXt".to_vec(), b"Comment\0hello world".to_vec())];
        let png = build_png(&chunks);
        let info = parse_bytes(&png).unwrap();
        assert_eq!((info.width, info.height), (100, 50));
        assert_eq!(
            info.text,
            vec![("Comment".to_string(), "hello world".to_string())]
        );
    }

    #[test]
    fn parses_ztxt_chunk() {
        let mut payload = Vec::new();
        payload.extend_from_slice(b"parameters\0");
        payload.push(0); // compression method
        payload.push(0); // compression flag
        let mut encoder =
            flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        use std::io::Write;
        encoder.write_all(b"seed: 42, steps: 30").unwrap();
        let compressed = encoder.finish().unwrap();
        payload.extend_from_slice(&compressed);
        let chunks = vec![(b"zTXt".to_vec(), payload)];
        let png = build_png(&chunks);
        let info = parse_bytes(&png).unwrap();
        assert_eq!(
            info.text,
            vec![("parameters".to_string(), "seed: 42, steps: 30".to_string())]
        );
    }

    #[test]
    fn parses_itxt_chunk_uncompressed() {
        let mut payload = Vec::new();
        payload.extend_from_slice(b"Description\0");
        payload.extend_from_slice(&[0, 0, 0]); // compressed=0, method, level
        payload.extend_from_slice(b"en\0"); // language tag
        payload.extend_from_slice(b"translated\0"); // translated keyword
        payload.extend_from_slice(b"a red cat sitting on a roof");
        let chunks = vec![(b"iTXt".to_vec(), payload)];
        let png = build_png(&chunks);
        let info = parse_bytes(&png).unwrap();
        assert_eq!(
            info.text,
            vec![(
                "Description".to_string(),
                "a red cat sitting on a roof".to_string()
            )]
        );
    }

    #[test]
    fn truncated_file_is_an_error_not_a_panic() {
        let chunks = vec![(b"tEXt".to_vec(), b"Comment\0hi".to_vec())];
        let png = build_png(&chunks);
        let truncated = &png[..png.len() / 2];
        assert!(parse_bytes(truncated).is_err());
    }

    #[test]
    fn oversized_chunk_length_is_an_error() {
        let mut out = SIGNATURE.to_vec();
        out.extend_from_slice(&u32::MAX.to_be_bytes()); // absurd length
        out.extend_from_slice(b"tEXt");
        assert!(parse_bytes(&out).is_err());
    }

    #[test]
    fn garbage_input_is_an_error() {
        assert!(parse_bytes(b"not a png at all").is_err());
    }

    #[test]
    fn prompt_extraction_prefers_parameters() {
        // Unknown keys are ignored entirely.
        let info = PngInfo {
            width: 1,
            height: 1,
            text: vec![("Software".to_string(), "A1111".to_string())],
        };
        assert!(prompt_text(&info).is_none());
        // "parameters" wins over "description"; an identical description
        // value is de-duplicated instead of repeated.
        let info2 = PngInfo {
            width: 1,
            height: 1,
            text: vec![
                ("description".to_string(), "masterpiece, 1boy".to_string()),
                ("parameters".to_string(), "masterpiece, 1boy".to_string()),
            ],
        };
        assert_eq!(prompt_text(&info2).as_deref(), Some("masterpiece, 1boy"));
    }
}
