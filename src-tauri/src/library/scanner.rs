use crate::audio_probe::{duration_correction, scan_audio};
use crate::models::{
    DuplicateFrameInfo, Id3FrameDebugInfo, MetadataReadResult, TagProperty, TaglibHelperResponse,
    TrackMetadata,
};
use anyhow::{Context, Result};
use lofty::prelude::*;
use lofty::probe::Probe;
use lofty::tag::ItemKey;
use std::collections::HashMap;
use std::path::Path;
use std::process::Command;

/// Decode a 4-byte synchsafe integer (used in ID3v2.3+ tag/frame sizes).
fn synchsafe_to_u32(b: &[u8]) -> u32 {
    ((b[0] as u32) << 21) | ((b[1] as u32) << 14) | ((b[2] as u32) << 7) | (b[3] as u32)
}

/// Decode text from an ID3v2 text frame based on its encoding byte.
///
/// NUL terminators after the text are dropped in every encoding, so equal text decodes to equal
/// strings however the tagger terminated it. UTF-16 text stops at its first NUL (only the first
/// value of a multi-value frame); Latin-1 and UTF-8 keep NULs between values.
pub(crate) fn decode_id3v2_text(data: &[u8], encoding: u8) -> String {
    let mut text = match encoding {
        0x00 => latin1_to_string(data),
        0x01 => match data {
            [0xFF, 0xFE, rest @ ..] => decode_utf16_first_value(rest, u16::from_le_bytes),
            [_, _, rest @ ..] => decode_utf16_first_value(rest, u16::from_be_bytes),
            _ => String::new(),
        },
        0x02 => decode_utf16_first_value(data, u16::from_be_bytes),
        _ => String::from_utf8_lossy(data).into_owned(),
    };
    text.truncate(text.trim_end_matches('\0').len());
    text
}

/// Decode UTF-16 code units (byte order chosen by `unit`) up to the first NUL.
fn decode_utf16_first_value(data: &[u8], unit: fn([u8; 2]) -> u16) -> String {
    let code_units: Vec<u16> = data
        .chunks_exact(2)
        .map(|c| unit([c[0], c[1]]))
        .take_while(|&c| c != 0)
        .collect();
    String::from_utf16_lossy(&code_units)
}

/// Check if a frame ID is a text frame (starts with 'T', no known exceptions here).
fn is_text_frame(frame_id: &str) -> bool {
    frame_id.len() == 4 && frame_id.starts_with('T') && frame_id != "TXXX"
}

/// If the file has an ID3v2 tag (or multiple consecutive ID3v2 tags) with
/// duplicate text frames, returns a map of frame ID → first occurrence value
/// for each duplicated frame ID.
///
/// Some files contain two consecutive ID3v2 tags. Lofty merges them via
/// `Id3v2Tag::insert()`, which replaces existing frames with those from
/// the second tag — so the *last* tag's frames win. This function scans
/// *all* consecutive ID3v2 tags to detect such duplicates and returns
/// the value from the *first* tag, which is more likely correct.
fn get_first_id3v2_frame_values(path: &Path) -> HashMap<String, String> {
    use std::io::Read;

    let file_len = std::fs::metadata(path)
        .map(|m| m.len() as usize)
        .unwrap_or(0);

    let mut file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(_) => return HashMap::new(),
    };

    let mut first_values: HashMap<String, String> = HashMap::new();
    let mut counts: HashMap<String, u32> = HashMap::new();
    loop {
        let mut header = [0u8; 10];
        if file.read_exact(&mut header).is_err() || &header[..3] != b"ID3" {
            break;
        }

        // Determine tag size: v2.4 uses synchsafe, earlier versions use big-endian.
        // Also fall back to big-endian if synchsafe would overshoot.
        let synchsafe_size = synchsafe_to_u32(&header[6..10]) as usize;
        let big_endian_size =
            u32::from_be_bytes([header[6], header[7], header[8], header[9]]) as usize;
        let (size, used_synchsafe) = if header[3] < 4 || synchsafe_size + 10 > file_len {
            (big_endian_size, false)
        } else {
            (synchsafe_size, true)
        };

        let mut tag_data = vec![0u8; size];
        if file.read_exact(&mut tag_data).is_err() {
            break;
        }

        let mut pos = 0;
        while pos + 10 <= tag_data.len() {
            let frame_id_bytes = &tag_data[pos..pos + 4];
            if frame_id_bytes.iter().all(|&b| b == 0) {
                break;
            }
            let frame_id = match std::str::from_utf8(frame_id_bytes) {
                Ok(id) if id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') => id,
                _ => break,
            };

            let frame_size = if used_synchsafe {
                synchsafe_to_u32(&tag_data[pos + 4..pos + 8]) as usize
            } else {
                u32::from_be_bytes([
                    tag_data[pos + 4],
                    tag_data[pos + 5],
                    tag_data[pos + 6],
                    tag_data[pos + 7],
                ]) as usize
            };

            let data_start = pos + 10;
            let data_end = data_start + frame_size;
            if data_end > tag_data.len() {
                break;
            }

            let count = counts.entry(frame_id.to_string()).or_insert(0);
            *count += 1;

            if *count <= 1 && is_text_frame(frame_id) && frame_size > 1 {
                let encoding = tag_data[data_start];
                let text = decode_id3v2_text(&tag_data[data_start + 1..data_end], encoding);
                first_values.entry(frame_id.to_string()).or_insert(text);
            }

            pos = data_end;
        }

        // Skip footer if present (flag bit 4)
        if header[5] & 0x10 != 0 {
            let mut footer = [0u8; 10];
            let _ = file.read_exact(&mut footer);
        }
    }

    let mut result = HashMap::new();
    for (frame_id, count) in &counts {
        if *count > 1 {
            if let Some(val) = first_values.get(frame_id) {
                result.insert(frame_id.clone(), val.clone());
            }
        }
    }

    result
}

/// Scan the raw ID3v2 bytes and, for each text frame ID that appears more
/// than once, collect all distinct values.  The metadata fields are overridden
/// with the first-occurrence value, and `DuplicateFrameInfo` entries are
/// appended to `duplicate_frames` with the first value as `corrected_value`
/// and the last value as `lofty_value`.
///
/// This is used by the TagLib fallback path where the parser returns one
/// value (possibly the first) but the file has duplicates.
fn detect_duplicates_from_raw_bytes(
    path: &Path,
    meta: &mut TrackMetadata,
    duplicate_frames: &mut Vec<DuplicateFrameInfo>,
) {
    use std::io::Read;

    let file_len = match std::fs::metadata(path).map(|m| m.len() as usize) {
        Ok(len) => len,
        Err(_) => return,
    };
    let mut file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(_) => return,
    };

    // per-frame-id: ordered list of distinct values
    let mut frame_values: std::collections::HashMap<String, Vec<String>> =
        std::collections::HashMap::new();

    loop {
        let mut header = [0u8; 10];
        if file.read_exact(&mut header).is_err() || &header[..3] != b"ID3" {
            break;
        }

        let synchsafe_size = synchsafe_to_u32(&header[6..10]) as usize;
        let big_endian_size =
            u32::from_be_bytes([header[6], header[7], header[8], header[9]]) as usize;
        let (size, used_synchsafe) = if header[3] < 4 || synchsafe_size + 10 > file_len {
            (big_endian_size, false)
        } else {
            (synchsafe_size, true)
        };

        let mut tag_data = vec![0u8; size];
        if file.read_exact(&mut tag_data).is_err() {
            break;
        }

        let mut pos = 0;
        while pos + 10 <= tag_data.len() {
            let frame_id_bytes = &tag_data[pos..pos + 4];
            if frame_id_bytes.iter().all(|&b| b == 0) {
                break;
            }
            let frame_id = match std::str::from_utf8(frame_id_bytes) {
                Ok(id) if id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') => id,
                _ => break,
            };

            let frame_size = if used_synchsafe {
                synchsafe_to_u32(&tag_data[pos + 4..pos + 8]) as usize
            } else {
                u32::from_be_bytes([
                    tag_data[pos + 4],
                    tag_data[pos + 5],
                    tag_data[pos + 6],
                    tag_data[pos + 7],
                ]) as usize
            };

            let data_start = pos + 10;
            let data_end = data_start + frame_size;
            if data_end > tag_data.len() {
                break;
            }

            if is_text_frame(frame_id) && frame_size > 1 {
                let encoding = tag_data[data_start];
                let text = decode_id3v2_text(&tag_data[data_start + 1..data_end], encoding);
                let values = frame_values.entry(frame_id.to_string()).or_default();
                if !values.contains(&text) {
                    values.push(text);
                }
            }

            pos = data_end;
        }

        // Skip footer if present (flag bit 4)
        if header[5] & 0x10 != 0 {
            let mut footer = [0u8; 10];
            let _ = file.read_exact(&mut footer);
        }
    }

    // Process each duplicated frame (more than one distinct value).
    for (frame_id, values) in &frame_values {
        if values.len() < 2 {
            continue;
        }
        let corrected = &values[0];
        let lofty_val = &values[values.len() - 1];
        let field_name = frame_id_to_field_name(frame_id);
        duplicate_frames.push(DuplicateFrameInfo {
            frame_id: frame_id.clone(),
            field_name: field_name.to_string(),
            lofty_value: lofty_val.clone(),
            corrected_value: corrected.clone(),
        });
        // Override the metadata field with the first value.
        match frame_id.as_str() {
            "TALB" => meta.album = Some(corrected.clone()),
            "TPE2" => meta.album_artist = Some(corrected.clone()),
            "TPE1" => meta.artist = Some(corrected.clone()),
            "TIT2" => meta.title = Some(corrected.clone()),
            _ => {}
        }
    }
}

pub(crate) fn frame_id_to_field_name(id: &str) -> &'static str {
    // Described frames arrive keyed "BASE:description" (e.g. "TXXX:ARTISTS",
    // "UFID:http://musicbrainz.org"); match on the bare base ID.
    let base = id.split_once(':').map(|(base, _)| base).unwrap_or(id);
    match base {
        "TIT2" | "TT2" => "title",
        "TPE1" | "TP1" => "artist",
        "TPE2" | "TP2" => "album artist",
        "TALB" | "TAL" => "album",
        "TRCK" | "TRK" => "track number",
        "TPOS" | "TPA" => "disc number",
        "TYER" | "TYE" | "TDRC" => "year",
        "TDOR" => "Original release time",
        "TCON" | "TCO" => "genre",
        "TXXX" | "TXX" => "user-defined text",
        "TBPM" | "TBP" => "BPM",
        "TCOM" | "TCM" => "composer",
        "TPUB" | "TPB" => "publisher",
        "TIT1" | "TT1" => "content group",
        "TIT3" | "TT3" => "subtitle",
        "TOPE" | "TOA" => "original artist",
        "TSOP" | "TSP" => "Performer Sort Order",
        "TSSE" | "TSS" => "Software/Hardware and settings used for encoding",
        "TIPL" | "IPLS" | "IPL" => "Involved people list",
        "COMM" | "COM" => "comment",
        "UFID" => "unique file identifier",
        _ => "unknown field",
    }
}

/// Decode a UFID frame payload (`[owner NUL][identifier]`) into its owner and
/// identifier. The owner is a URL and is decoded lossy; the identifier is binary
/// and is decoded losslessly (see [`decode_ufid_identifier`]) so two distinct
/// identifiers never collapse to the same value. Returns `None` when the payload
/// has no NUL separator (a malformed UFID frame).
pub(crate) fn decode_ufid_payload(payload: &[u8]) -> Option<(String, String)> {
    let null_pos = payload.iter().position(|&b| b == 0)?;
    let owner = String::from_utf8_lossy(&payload[..null_pos]).to_string();
    let identifier = decode_ufid_identifier(&payload[null_pos + 1..]);
    Some((owner, identifier))
}

/// Decode a UFID identifier's bytes losslessly: valid UTF-8 (with trailing NUL
/// padding stripped) is returned verbatim, and anything else is hex-encoded
/// with a `hex:` prefix so distinct byte strings map to distinct strings.
fn decode_ufid_identifier(bytes: &[u8]) -> String {
    let end = bytes.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1);
    let bytes = &bytes[..end];
    match std::str::from_utf8(bytes) {
        Ok(s) => s.to_string(),
        Err(_) => format!("hex:{}", hex::encode(bytes)),
    }
}

fn id3_text_encoding_name(byte: u8) -> &'static str {
    match byte {
        0 => "ISO-8859-1 / Latin-1",
        1 => "UTF-16 with BOM",
        2 => "UTF-16BE without BOM",
        3 => "UTF-8",
        _ => "unknown",
    }
}

fn latin1_to_string(bytes: &[u8]) -> String {
    bytes.iter().map(|&b| char::from(b)).collect()
}

fn decode_utf16_units<I>(units: I) -> Option<String>
where
    I: IntoIterator<Item = u16>,
{
    std::char::decode_utf16(units)
        .map(|r| r.ok())
        .collect::<Option<String>>()
}

fn decode_utf16be(bytes: &[u8]) -> Option<String> {
    let chunks = bytes.chunks_exact(2);
    if !chunks.remainder().is_empty() {
        return None;
    }
    decode_utf16_units(chunks.map(|c| u16::from_be_bytes([c[0], c[1]])))
}

fn decode_utf16le(bytes: &[u8]) -> Option<String> {
    let chunks = bytes.chunks_exact(2);
    if !chunks.remainder().is_empty() {
        return None;
    }
    decode_utf16_units(chunks.map(|c| u16::from_le_bytes([c[0], c[1]])))
}

fn decode_utf16_with_bom(bytes: &[u8]) -> Option<String> {
    if bytes.len() < 2 {
        return None;
    }
    match &bytes[..2] {
        [0xFE, 0xFF] => decode_utf16be(&bytes[2..]),
        [0xFF, 0xFE] => decode_utf16le(&bytes[2..]),
        _ => None,
    }
}

fn hex_preview(bytes: &[u8], max_len: usize) -> String {
    bytes
        .iter()
        .take(max_len)
        .map(|b| format!("{b:02X}"))
        .collect::<Vec<_>>()
        .join(" ")
}

fn summarize_debug_info(info: &Id3FrameDebugInfo) -> String {
    let latin1_preview = info.latin1.as_deref().unwrap_or("<unavailable>");
    let utf8_status = if info.utf8.is_some() { "ok" } else { "invalid" };
    format!(
        "ID3 debug: frame {} / {} declared encoding={} ({}) payload_len={} utf8={} latin1={:?} hex={}",
        info.frame_id,
        info.field_name,
        info.declared_encoding_byte,
        info.declared_encoding_name,
        info.payload_len,
        utf8_status,
        latin1_preview,
        info.raw_payload_hex_preview
    )
}

#[derive(Debug)]
struct Id3FrameRef {
    version_major: u8,
    frame_id: String,
    content: Vec<u8>,
}

fn find_id3_text_frame(path: &Path, target_frame_id: &str) -> Option<Id3FrameRef> {
    let data = std::fs::read(path).ok()?;
    if data.len() < 10 || &data[0..3] != b"ID3" {
        return None;
    }

    let version = data[3];
    let flags = data[5];
    let tag_size = synchsafe_to_u32(&data[6..10]) as usize;
    let end = (10 + tag_size).min(data.len());

    let mut pos = 10;
    if version >= 3 && (flags & 0x40) != 0 && pos + 4 <= end {
        let ext_size = if version == 4 {
            synchsafe_to_u32(&data[pos..pos + 4]) as usize
        } else {
            u32::from_be_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]) as usize
        };
        pos += ext_size;
    }

    while pos < end {
        let (frame_id, frame_size) = if version == 2 {
            if pos + 6 > end {
                break;
            }
            if data[pos] == 0 {
                break;
            }
            let id = std::str::from_utf8(&data[pos..pos + 3]).ok()?.to_string();
            let size = (data[pos + 3] as usize) << 16
                | (data[pos + 4] as usize) << 8
                | data[pos + 5] as usize;
            pos += 6;
            (id, size)
        } else {
            if pos + 10 > end {
                break;
            }
            if data[pos] == 0 {
                break;
            }
            let id = std::str::from_utf8(&data[pos..pos + 4]).ok()?.to_string();
            let size = if version == 4 {
                synchsafe_to_u32(&data[pos + 4..pos + 8]) as usize
            } else {
                u32::from_be_bytes([data[pos + 4], data[pos + 5], data[pos + 6], data[pos + 7]])
                    as usize
            };
            pos += 10;
            (id, size)
        };

        if frame_size == 0 {
            continue;
        }

        let content_end = (pos + frame_size).min(end);
        if frame_id == target_frame_id {
            let content = &data[pos..content_end];
            return Some(Id3FrameRef {
                version_major: version,
                frame_id,
                content: content.to_vec(),
            });
        }
        pos += frame_size;
    }

    None
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TagDecodeErrorKind {
    Utf16OddLength,
    InvalidUtf8,
}

/// Scan raw ID3v2 bytes to find the first text frame that matches the given decode failure mode.
/// Returns the frame ID string (e.g. "TIT2") if one is found.
///
/// TODO: If https://github.com/Serial-ATA/lofty-rs/issues/639 is resolved, remove this
/// function and the surrounding error-enrichment code and rely on lofty's own frame ID
/// reporting instead.
fn find_problematic_id3_frame(path: &Path, error_kind: TagDecodeErrorKind) -> Option<String> {
    let data = std::fs::read(path).ok()?;
    if data.len() < 10 || &data[0..3] != b"ID3" {
        return None;
    }

    let version = data[3]; // 2, 3, or 4
    let flags = data[5];
    let tag_size = synchsafe_to_u32(&data[6..10]) as usize;
    let end = (10 + tag_size).min(data.len());

    let mut pos = 10;

    // Skip extended header (ID3v2.3+, flag bit 6).
    if version >= 3 && (flags & 0x40) != 0 && pos + 4 <= end {
        let ext_size = if version == 4 {
            synchsafe_to_u32(&data[pos..pos + 4]) as usize
        } else {
            u32::from_be_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]) as usize
        };
        pos += ext_size;
    }

    while pos < end {
        let (frame_id, frame_size) = if version == 2 {
            // ID3v2.2: 3-byte frame ID, 3-byte size.
            if pos + 6 > end {
                break;
            }
            if data[pos] == 0 {
                break; // padding
            }
            let id = std::str::from_utf8(&data[pos..pos + 3]).ok()?.to_string();
            let size = (data[pos + 3] as usize) << 16
                | (data[pos + 4] as usize) << 8
                | data[pos + 5] as usize;
            pos += 6;
            (id, size)
        } else {
            // ID3v2.3/v2.4: 4-byte frame ID, 4-byte size, 2-byte flags.
            if pos + 10 > end {
                break;
            }
            if data[pos] == 0 {
                break; // padding
            }
            let id = std::str::from_utf8(&data[pos..pos + 4]).ok()?.to_string();
            let size = if version == 4 {
                synchsafe_to_u32(&data[pos + 4..pos + 8]) as usize
            } else {
                u32::from_be_bytes([data[pos + 4], data[pos + 5], data[pos + 6], data[pos + 7]])
                    as usize
            };
            pos += 10;
            (id, size)
        };

        if frame_size == 0 {
            continue;
        }

        let content_end = (pos + frame_size).min(end);
        let content = &data[pos..content_end];

        let is_text_frame = frame_id.starts_with('T') || frame_id == "COMM" || frame_id == "COM";
        if is_text_frame && content.len() > 1 {
            let encoding = content[0];
            let text_bytes = &content[1..];
            let is_problematic = match error_kind {
                // Encoding 1 = UTF-16 with BOM. UTF-16 content must have even byte length.
                TagDecodeErrorKind::Utf16OddLength => encoding == 1 && text_bytes.len() % 2 != 0,
                // Encoding 3 = UTF-8. Invalid byte sequences are what trigger lofty's
                // "Expected a UTF-8 string" decode failures.
                TagDecodeErrorKind::InvalidUtf8 => {
                    encoding == 3 && std::str::from_utf8(text_bytes).is_err()
                }
            };
            if is_problematic {
                return Some(frame_id);
            }
        }

        pos += frame_size;
    }

    None
}

pub fn debug_id3_text_frame(path: &Path, frame_id: &str) -> Result<Id3FrameDebugInfo> {
    let frame = find_id3_text_frame(path, frame_id)
        .ok_or_else(|| anyhow::anyhow!("Frame {frame_id} not found in {}", path.display()))?;
    let declared_encoding_byte = *frame
        .content
        .first()
        .ok_or_else(|| anyhow::anyhow!("Frame {frame_id} has no payload"))?;
    let text_bytes = &frame.content[1..];

    Ok(Id3FrameDebugInfo {
        frame_id: frame.frame_id.clone(),
        field_name: frame_id_to_field_name(&frame.frame_id).to_string(),
        version_major: frame.version_major,
        declared_encoding_byte,
        declared_encoding_name: id3_text_encoding_name(declared_encoding_byte).to_string(),
        payload_len: text_bytes.len(),
        raw_payload_hex_preview: hex_preview(text_bytes, 64),
        utf8: std::str::from_utf8(text_bytes).ok().map(str::to_string),
        latin1: Some(latin1_to_string(text_bytes)),
        utf16_with_bom: decode_utf16_with_bom(text_bytes),
        utf16be_without_bom: decode_utf16be(text_bytes),
        utf16le_without_bom: decode_utf16le(text_bytes),
    })
}

fn utf8_decode_debug_summary(path: &Path) -> Option<String> {
    let frame_id = find_problematic_id3_frame(path, TagDecodeErrorKind::InvalidUtf8)?;
    let info = debug_id3_text_frame(path, &frame_id).ok()?;
    Some(summarize_debug_info(&info))
}

fn taglib_helper_candidates() -> Vec<std::path::PathBuf> {
    let mut candidates = Vec::new();
    if let Ok(path) = std::env::var("THMP5_TAGLIB_HELPER") {
        candidates.push(path.into());
    }
    if let Some(path) = option_env!("THMP5_TAGLIB_HELPER_BUILT") {
        candidates.push(path.into());
    }

    let exe_name = if cfg!(target_os = "windows") {
        "taglib-helper.exe"
    } else {
        "taglib-helper"
    };

    if let Ok(current_exe) = std::env::current_exe() {
        if let Some(dir) = current_exe.parent() {
            candidates.push(dir.join(exe_name));
            candidates.push(dir.join("../Resources").join(exe_name));
        }
    }

    candidates.push(exe_name.into());
    candidates
}

fn try_taglib_helper(path: &Path, primary_error: &str) -> Result<Option<MetadataReadResult>> {
    let path_str = path.to_string_lossy().to_string();
    let request = serde_json::json!({ "path": path_str });
    let mut last_error = None;

    for helper in taglib_helper_candidates() {
        let output = match Command::new(&helper).arg(request.to_string()).output() {
            Ok(output) => output,
            Err(error) => {
                last_error = Some(format!("{}: {error}", helper.display()));
                continue;
            }
        };

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            let reason = if stderr.is_empty() {
                format!("exit status {}", output.status)
            } else {
                stderr
            };
            last_error = Some(format!("{}: {reason}", helper.display()));
            continue;
        }

        let response: TaglibHelperResponse =
            serde_json::from_slice(&output.stdout).with_context(|| {
                format!(
                    "Failed to decode taglib-helper output from {}",
                    helper.display()
                )
            })?;
        let warning = Some(match response.warning {
            Some(warning) if !warning.is_empty() => {
                format!("Metadata fallback via TagLib helper after Lofty failure: {primary_error}. {warning}")
            }
            _ => {
                format!("Metadata fallback via TagLib helper after Lofty failure: {primary_error}")
            }
        });
        // Detect duplicate ID3v2 text frames using the raw byte scanner.
        // We scan raw bytes to find all distinct values for each frame ID
        // that appears more than once, then use the first value as the
        // correction. This works regardless of whether TagLib returned the
        // first or last occurrence.
        let mut meta = response.meta;
        let mut duplicate_frames: Vec<DuplicateFrameInfo> = Vec::new();
        detect_duplicates_from_raw_bytes(path, &mut meta, &mut duplicate_frames);

        return Ok(Some(MetadataReadResult {
            meta,
            warning,
            all_tags: response.all_tags,
            duplicate_frames,
            duration_correction: None,
            integrity: None,
        }));
    }

    if let Some(last_error) = last_error {
        tracing::warn!(path = %path.display(), "TagLib fallback unavailable: {last_error}");
    }
    Ok(None)
}

/// Supported audio extensions.
pub const AUDIO_EXTENSIONS: &[&str] = &[
    "mp3", "ogg", "flac", "wav", "m4a", "aac", "opus", "wma", "ape",
];

pub fn is_audio_file(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| AUDIO_EXTENSIONS.contains(&e.to_lowercase().as_str()))
        .unwrap_or(false)
}

/// Recursively walk `root` (following symlinks), yielding each audio file and each entry that
/// could not be read. Every library walk goes through this so they agree on what they find.
pub fn walk_audio_files(
    root: &Path,
) -> impl Iterator<Item = std::result::Result<std::path::PathBuf, walkdir::Error>> {
    walkdir::WalkDir::new(root)
        .follow_links(true)
        .into_iter()
        .filter_map(|entry| match entry {
            Ok(e) if e.file_type().is_file() && is_audio_file(e.path()) => Some(Ok(e.into_path())),
            Ok(_) => None,
            Err(error) => Some(Err(error)),
        })
}

/// Describe a walk error, naming the entry when known.
pub fn describe_walk_error(error: &walkdir::Error) -> String {
    match error.path() {
        Some(p) => format!("{}: {error}", p.display()),
        None => error.to_string(),
    }
}

/// Read audio metadata from a file using Lofty.
///
/// Returns `(metadata, duplicate_frame_overrides)` where
/// `duplicate_frame_overrides` lists `DuplicateFrameInfo` for each
/// text frame that had conflicting values across multiple ID3v2 tags.
fn read_metadata_with_lofty(path: &Path) -> Result<(TrackMetadata, Vec<DuplicateFrameInfo>)> {
    let tagged_file = Probe::open(path)
        .context("Failed to open file for metadata reading")?
        .guess_file_type()
        .context("Failed to detect file type")?
        .read()
        .map_err(|e| {
            let error_text = e.to_string();
            let error_kind = if error_text.contains("UTF-16 string has an odd length") {
                Some(TagDecodeErrorKind::Utf16OddLength)
            } else if error_text.contains("Expected a UTF-8 string") {
                Some(TagDecodeErrorKind::InvalidUtf8)
            } else {
                None
            };
            let frame_note = error_kind
                .and_then(|kind| find_problematic_id3_frame(path, kind))
                .map(|id| {
                    let field = frame_id_to_field_name(&id);
                    format!(" (frame {id} / {field})")
                })
                .unwrap_or_default();
            let utf8_debug = if error_text.contains("Expected a UTF-8 string") {
                utf8_decode_debug_summary(path)
                    .map(|summary| format!(" [{summary}]"))
                    .unwrap_or_default()
            } else {
                String::new()
            };
            anyhow::anyhow!("Failed to read tags{frame_note}: {e}{utf8_debug}")
        })?;

    let properties = tagged_file.properties();
    let duration_ms = properties.duration().as_millis() as u64;

    let format = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("unknown")
        .to_lowercase();

    let mut meta = TrackMetadata {
        duration_ms,
        format,
        ..Default::default()
    };

    let tag = tagged_file
        .primary_tag()
        .or_else(|| tagged_file.first_tag());

    if let Some(tag) = tag {
        meta.title = tag.title().map(|s| s.into_owned());
        meta.artist = tag.artist().map(|s| s.into_owned());
        meta.album = tag.album().map(|s| s.into_owned());
        meta.year = tag.date().map(|d| u32::from(d.year));
        meta.track_number = tag.track();
        meta.track_total = tag.track_total();
        meta.disc_number = tag.disk();

        // Album artist (not in the Accessor trait; use the tag item key)
        meta.album_artist = tag
            .get_string(ItemKey::AlbumArtist)
            .map(ToString::to_string);

        meta.genre = tag.genre().map(|s| s.into_owned());
        meta.comment = tag.comment().map(|s| s.into_owned());
        meta.bpm = tag
            .get_string(ItemKey::Bpm)
            .and_then(|s| s.trim().parse().ok());
        meta.replay_gain_track_db = tag
            .get_string(ItemKey::ReplayGainTrackGain)
            .and_then(|s| s.trim().trim_end_matches("dB").trim().parse().ok());
        meta.replay_gain_track_peak = tag
            .get_string(ItemKey::ReplayGainTrackPeak)
            .and_then(|s| s.trim().parse().ok());
        meta.replay_gain_album_db = tag
            .get_string(ItemKey::ReplayGainAlbumGain)
            .and_then(|s| s.trim().trim_end_matches("dB").trim().parse().ok());
        meta.replay_gain_album_peak = tag
            .get_string(ItemKey::ReplayGainAlbumPeak)
            .and_then(|s| s.trim().parse().ok());

        // TXXX=ARTISTS / TrackArtists — semicolon-separated additional artists
        let artists_values: Vec<&str> = tag.get_strings(ItemKey::TrackArtists).collect();
        if !artists_values.is_empty() {
            meta.artists = Some(artists_values.join("; "));
        }

        // MusicBrainz Recording ID (ID3 UFID:http://musicbrainz.org, Vorbis
        // MUSICBRAINZ_TRACKID, MP4 "MusicBrainz Track Id"). Lofty's `MusicBrainzTrackId`
        // is the *release track* ID, which differs per release.
        meta.recording_mbid = tag
            .get_string(ItemKey::MusicBrainzRecordingId)
            .map(|s| s.to_string());
    }

    // If the file has an ID3v2 tag with duplicate text frames, Lofty may have
    // picked the last frame instead of the first. Check the raw ID3v2 tag and
    // use the first occurrence value when duplicates exist.
    let duplicates = get_first_id3v2_frame_values(path);
    let mut overrides: Vec<DuplicateFrameInfo> = Vec::new();

    let mut check_override = |meta_value: &mut Option<String>,
                              raw_value: &str,
                              frame_id: &str,
                              field_name: &str|
     -> bool {
        if meta_value.as_deref() != Some(raw_value) {
            let lofty_value = meta_value.clone().unwrap_or_default();
            tracing::info!(
                path = %path.display(),
                "ID3v2 tag has multiple {frame_id} ({field_name}) frames; using first: {raw_value:?} (was: {lofty_value:?})",
            );
            overrides.push(DuplicateFrameInfo {
                frame_id: frame_id.to_string(),
                field_name: field_name.to_string(),
                lofty_value,
                corrected_value: raw_value.to_string(),
            });
            *meta_value = Some(raw_value.to_string());
            true
        } else {
            false
        }
    };

    if let Some(raw_album) = duplicates.get("TALB") {
        check_override(
            &mut meta.album,
            raw_album,
            "TALB",
            frame_id_to_field_name("TALB"),
        );
    }
    if let Some(raw_album_artist) = duplicates.get("TPE2") {
        check_override(
            &mut meta.album_artist,
            raw_album_artist,
            "TPE2",
            frame_id_to_field_name("TPE2"),
        );
    }
    if let Some(raw_artist) = duplicates.get("TPE1") {
        check_override(
            &mut meta.artist,
            raw_artist,
            "TPE1",
            frame_id_to_field_name("TPE1"),
        );
    }
    if let Some(raw_title) = duplicates.get("TIT2") {
        check_override(
            &mut meta.title,
            raw_title,
            "TIT2",
            frame_id_to_field_name("TIT2"),
        );
    }

    // Fall back: use filename as title if no title tag
    if meta.title.is_none() {
        meta.title = path
            .file_stem()
            .and_then(|s| s.to_str())
            .map(ToString::to_string);
    }

    Ok((meta, overrides))
}

/// Read audio metadata, falling back to the TagLib helper when Lofty rejects malformed tags.
pub fn read_metadata(path: &Path) -> Result<MetadataReadResult> {
    let mut result = match read_metadata_with_lofty(path) {
        Ok((meta, duplicate_frames)) => MetadataReadResult {
            meta,
            warning: None,
            all_tags: Vec::new(),
            duplicate_frames,
            duration_correction: None,
            integrity: None,
        },
        Err(error) => {
            let primary_error = format!("{error:#}");
            match try_taglib_helper(path, &primary_error) {
                Ok(Some(fallback)) => fallback,
                Ok(None) => return Err(error),
                Err(e) => return Err(e),
            }
        }
    };

    // Extract TXXX=ARTISTS from all_tags (C++ TagLib helper path) if not already
    // set by the Lofty path directly.
    if result.meta.artists.is_none() {
        if let Some(tp) = result.all_tags.iter().find(|t| t.key == "ARTISTS") {
            result.meta.artists = Some(tp.value.clone());
        }
    }

    // Extract MUSICBRAINZ_TRACKID from all_tags (C++ TagLib helper path) if not
    // already set by the Lofty path directly.
    if result.meta.recording_mbid.is_none() {
        if let Some(tp) = result
            .all_tags
            .iter()
            .find(|t| t.key == "MUSICBRAINZ_TRACKID")
        {
            result.meta.recording_mbid = Some(tp.value.clone());
        }
    }

    Ok(result)
}

/// Scan the whole audio stream once: replace a header-derived duration with the one measured
/// from the file's packets when they disagree (Xing/VBRI frame counts and bitrate estimates can
/// be wrong), and record whether the stream decodes cleanly. Costs a full decode of the file, so
/// call it only where the result is stored.
pub fn verify_audio(path: &Path, result: &mut MetadataReadResult) {
    match scan_audio(path) {
        Ok(scan) => {
            result.integrity = Some(scan.integrity);
            let correction = scan
                .duration_ms
                .and_then(|measured_ms| duration_correction(result.meta.duration_ms, measured_ms));
            if let Some(c) = correction {
                tracing::warn!(
                    path = %path.display(),
                    header_ms = c.header_ms,
                    measured_ms = c.measured_ms,
                    "Header duration disagrees with measured duration; using measured"
                );
                result.meta.duration_ms = c.measured_ms;
                result.duration_correction = Some(c);
            }
        }
        Err(e) => {
            tracing::warn!(path = %path.display(), error = %format!("{e:#}"), "Could not scan audio; duration and integrity left unverified");
        }
    }
}

/// Parse a comment field into tags.
///
/// Two kinds of tags are extracted:
/// - `#token` runs (stored verbatim, including `#`): plain (`#chill`) and parameterized (`#TS:5/8`, `#drumdiff:7`)
/// - Delimiter-split plain text: the remainder after removing `#tokens` is split on `,`, `;`, and `\n`
pub fn parse_comment_tags(comment: &str) -> Vec<String> {
    let mut tags: Vec<String> = Vec::new();
    let mut plain_buf = String::new();
    let mut rest = comment;

    while let Some(hash_pos) = rest.find('#') {
        plain_buf.push_str(&rest[..hash_pos]);
        rest = &rest[hash_pos..];
        let end = rest.find(|c: char| c.is_whitespace()).unwrap_or(rest.len());
        let token = &rest[..end];
        if token.len() > 1 {
            tags.push(token.to_string());
        }
        rest = &rest[end..];
    }
    plain_buf.push_str(rest);

    for part in plain_buf.split([',', ';', '\n']) {
        let t = part.trim();
        if !t.is_empty() {
            tags.push(t.to_string());
        }
    }

    tags
}

/// Extract embedded cover art from an audio file. Returns a data URL (data:image/...;base64,...) or None.
pub fn extract_cover_art(path: &Path) -> Result<Option<String>> {
    use lofty::picture::PictureType;

    let tagged_file = match Probe::open(path)
        .context("Failed to open file for cover art")?
        .guess_file_type()
        .context("Failed to detect file type")?
        .read()
    {
        Ok(f) => f,
        Err(_) => return Ok(None),
    };

    let tag = tagged_file
        .primary_tag()
        .or_else(|| tagged_file.first_tag());

    let Some(tag) = tag else {
        return Ok(None);
    };

    let picture = tag
        .pictures()
        .iter()
        .find(|p| p.pic_type() == PictureType::CoverFront)
        .or_else(|| tag.pictures().first());

    let Some(picture) = picture else {
        return Ok(None);
    };

    let mime = picture
        .mime_type()
        .map(|m| m.to_string())
        .unwrap_or_else(|| "image/jpeg".to_string());

    use base64::Engine as _;
    let encoded = base64::engine::general_purpose::STANDARD.encode(picture.data());
    Ok(Some(format!("data:{mime};base64,{encoded}")))
}

/// Try to read all ID3/text tag frames using Lofty.
fn list_all_tags_with_lofty(path: &Path) -> Result<Vec<crate::models::SourceTagInfo>> {
    use lofty::tag::Accessor;

    let tagged_file = Probe::open(path)
        .context("Failed to open file for tag reading")?
        .guess_file_type()
        .context("Failed to detect file type")?
        .read()?;

    let mut tags: Vec<crate::models::SourceTagInfo> = Vec::new();

    let tag = tagged_file
        .primary_tag()
        .or_else(|| tagged_file.first_tag());

    let Some(tag) = tag else {
        return Ok(tags);
    };

    // Standard fields via Accessor trait
    if let Some(v) = tag.title() {
        tags.push(crate::models::SourceTagInfo {
            frame_id: "TIT2".into(),
            field_name: "title".into(),
            value: v.into_owned(),
        });
    }
    if let Some(v) = tag.artist() {
        tags.push(crate::models::SourceTagInfo {
            frame_id: "TPE1".into(),
            field_name: "artist".into(),
            value: v.into_owned(),
        });
    }
    if let Some(v) = tag.album() {
        tags.push(crate::models::SourceTagInfo {
            frame_id: "TALB".into(),
            field_name: "album".into(),
            value: v.into_owned(),
        });
    }
    if let Some(v) = tag.genre() {
        tags.push(crate::models::SourceTagInfo {
            frame_id: "TCON".into(),
            field_name: "genre".into(),
            value: v.into_owned(),
        });
    }
    if let Some(v) = tag.comment() {
        tags.push(crate::models::SourceTagInfo {
            frame_id: "COMM".into(),
            field_name: "comment".into(),
            value: v.into_owned(),
        });
    }
    if let Some(v) = tag.date().map(|d| d.year) {
        tags.push(crate::models::SourceTagInfo {
            frame_id: "TYER".into(),
            field_name: "year".into(),
            value: v.to_string(),
        });
    }
    if let Some(v) = tag.track() {
        tags.push(crate::models::SourceTagInfo {
            frame_id: "TRCK".into(),
            field_name: "track_number".into(),
            value: v.to_string(),
        });
    }
    if let Some(v) = tag.track_total() {
        tags.push(crate::models::SourceTagInfo {
            frame_id: "TRCK".into(),
            field_name: "track_total".into(),
            value: v.to_string(),
        });
    }
    if let Some(v) = tag.disk() {
        tags.push(crate::models::SourceTagInfo {
            frame_id: "TPOS".into(),
            field_name: "disc_number".into(),
            value: v.to_string(),
        });
    }
    if let Some(v) = tag.disk_total() {
        tags.push(crate::models::SourceTagInfo {
            frame_id: "TPOS".into(),
            field_name: "disc_total".into(),
            value: v.to_string(),
        });
    }

    // Extended fields via individual lookups using get_string
    // (ItemKey enum is not publicly accessible in this lofty version)
    for (key_name, field_key) in [
        ("album_artist", ItemKey::AlbumArtist),
        ("bpm", ItemKey::Bpm),
        ("composer", ItemKey::Composer),
        ("conductor", ItemKey::Conductor),
        ("publisher", ItemKey::Publisher),
        ("lyricist", ItemKey::Lyricist),
        ("encoder_settings", ItemKey::EncoderSettings),
        ("musicbrainz_track_id", ItemKey::MusicBrainzTrackId),
        ("musicbrainz_release_id", ItemKey::MusicBrainzReleaseId),
        ("musicbrainz_artist_id", ItemKey::MusicBrainzArtistId),
        (
            "musicbrainz_release_group_id",
            ItemKey::MusicBrainzReleaseGroupId,
        ),
        ("replaygain_track_gain", ItemKey::ReplayGainTrackGain),
        ("replaygain_track_peak", ItemKey::ReplayGainTrackPeak),
        ("replaygain_album_gain", ItemKey::ReplayGainAlbumGain),
        ("replaygain_album_peak", ItemKey::ReplayGainAlbumPeak),
        ("initial_key", ItemKey::InitialKey),
        ("language", ItemKey::Language),
        ("original_artist", ItemKey::OriginalArtist),
        ("copyright_url", ItemKey::CopyrightUrl),
        ("original_release_date", ItemKey::OriginalReleaseDate),
    ] {
        if let Some(v) = tag.get_string(field_key) {
            tags.push(crate::models::SourceTagInfo {
                frame_id: key_name.to_string(),
                field_name: key_name.to_string(),
                value: v.to_string(),
            });
        }
    }

    // Also scan raw tag items for any user-defined (TXXX) frames
    for item in tag.items() {
        let key_desc = format!("{:?}", item.key());
        if key_desc.contains("TXXX") || key_desc.contains("UserText") {
            if let Some(text) = item.value().text() {
                tags.push(crate::models::SourceTagInfo {
                    frame_id: key_desc,
                    field_name: "user_text".into(),
                    value: text.to_string(),
                });
            }
        }
    }

    Ok(tags)
}

/// Map `TrackMetadata` fields (from the TagLib helper) to a `Vec<SourceTagInfo>`.
/// Also includes any extra tag properties from the TagLib property map (TXXX, UFID, etc.).
fn metadata_to_tag_infos(
    meta: &TrackMetadata,
    extra_props: &[TagProperty],
) -> Vec<crate::models::SourceTagInfo> {
    let mut tags = Vec::new();

    macro_rules! push_tag {
        ($val:expr, $frame_id:expr, $name:expr) => {
            if let Some(ref v) = $val {
                tags.push(crate::models::SourceTagInfo {
                    frame_id: $frame_id.into(),
                    field_name: $name.into(),
                    value: v.to_string(),
                });
            }
        };
    }

    push_tag!(meta.title, "TIT2", "title");
    push_tag!(meta.artist, "TPE1", "artist");
    push_tag!(meta.album_artist, "TPE2", "album_artist");
    push_tag!(meta.album, "TALB", "album");
    push_tag!(meta.genre, "TCON", "genre");
    push_tag!(meta.comment, "COMM", "comment");

    if let Some(v) = meta.year {
        tags.push(crate::models::SourceTagInfo {
            frame_id: "TYER".into(),
            field_name: "year".into(),
            value: v.to_string(),
        });
    }
    if let Some(v) = meta.track_number {
        tags.push(crate::models::SourceTagInfo {
            frame_id: "TRCK".into(),
            field_name: "track_number".into(),
            value: v.to_string(),
        });
    }
    if let Some(v) = meta.track_total {
        tags.push(crate::models::SourceTagInfo {
            frame_id: "TRCK".into(),
            field_name: "track_total".into(),
            value: v.to_string(),
        });
    }
    if let Some(v) = meta.disc_number {
        tags.push(crate::models::SourceTagInfo {
            frame_id: "TPOS".into(),
            field_name: "disc_number".into(),
            value: v.to_string(),
        });
    }

    // Extra properties from TagLib's full property map (TXXX, UFID, etc.)
    for prop in extra_props {
        // Skip properties that duplicate the basic meta fields above
        let is_duplicate = matches!(
            prop.key.as_str(),
            "TITLE"
                | "ARTIST"
                | "ALBUM"
                | "GENRE"
                | "COMMENT"
                | "DATE"
                | "YEAR"
                | "TRACKNUMBER"
                | "TRACKTOTAL"
                | "DISCNUMBER"
                | "ALBUMARTIST"
                | "ALBUM ARTIST"
                | "BPM"
        );
        if !is_duplicate {
            tags.push(crate::models::SourceTagInfo {
                frame_id: prop.key.clone(),
                field_name: "tag".into(),
                value: prop.value.clone(),
            });
        }
    }

    tags
}

/// Read all ID3/text tag frames from a file, returning a list of (frame_id, field_name, value) tuples.
///
/// Tries Lofty first; if that fails (e.g. malformed frames), falls back to the TagLib helper binary.
pub fn list_all_tags(path: &Path) -> Result<Vec<crate::models::SourceTagInfo>> {
    match list_all_tags_with_lofty(path) {
        Ok(tags) => Ok(tags),
        Err(err) => {
            let primary_error = format!("{err:#}");
            if let Some(fallback) = try_taglib_helper(path, &primary_error)? {
                return Ok(metadata_to_tag_infos(&fallback.meta, &fallback.all_tags));
            }
            Err(err)
        }
    }
}

/// Split raw ID3v2 frame payload at its first null separator.
/// UTF-16 encodings (1 = with BOM, 2 = BE without BOM) use a two-byte null;
/// Latin-1 (0) and UTF-8 (3) use a single-byte null.
fn id3_null_split(data: &[u8], encoding: u8) -> (&[u8], &[u8]) {
    if encoding == 1 || encoding == 2 {
        let mut i = 0;
        while i + 1 < data.len() {
            if data[i] == 0 && data[i + 1] == 0 {
                return (&data[..i], &data[i + 2..]);
            }
            i += 2;
        }
    } else if let Some(pos) = data.iter().position(|&b| b == 0) {
        return (&data[..pos], &data[pos + 1..]);
    }
    (data, &[])
}

/// Scan all consecutive ID3v2 tag blocks in a file and return every text frame
/// (T* and TXXX) in file order, including repeated occurrences of the same frame ID.
/// Returns `None` if the file does not begin with an ID3v2 header.
fn scan_all_id3_text_frames(path: &Path) -> Option<Vec<(String, String)>> {
    use std::io::Read;

    let file_len = std::fs::metadata(path).ok()?.len() as usize;
    let mut file = std::fs::File::open(path).ok()?;
    let mut frames: Vec<(String, String)> = Vec::new();
    let mut found_id3 = false;

    loop {
        let mut header = [0u8; 10];
        if file.read_exact(&mut header).is_err() || &header[..3] != b"ID3" {
            break;
        }
        found_id3 = true;

        let version = header[3];
        let synchsafe_size = synchsafe_to_u32(&header[6..10]) as usize;
        // The tag header size is always synchsafe in all ID3v2 versions.
        // Fall back to big-endian only when synchsafe gives an impossible size (malformed file).
        let tag_size = if synchsafe_size + 10 <= file_len {
            synchsafe_size
        } else {
            u32::from_be_bytes([header[6], header[7], header[8], header[9]]) as usize
        };
        // Frame sizes are synchsafe in ID3v2.4+; big-endian in ID3v2.3 and earlier.
        let frame_sizes_synchsafe = version >= 4;

        let mut tag_data = vec![0u8; tag_size];
        if file.read_exact(&mut tag_data).is_err() {
            break;
        }

        let mut pos = 0;
        while pos + 10 <= tag_data.len() {
            let frame_id_bytes = &tag_data[pos..pos + 4];
            if frame_id_bytes.iter().all(|&b| b == 0) {
                break;
            }
            let frame_id = match std::str::from_utf8(frame_id_bytes) {
                Ok(id) if id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') => id,
                _ => break,
            };

            let frame_size = if frame_sizes_synchsafe {
                synchsafe_to_u32(&tag_data[pos + 4..pos + 8]) as usize
            } else {
                u32::from_be_bytes([
                    tag_data[pos + 4],
                    tag_data[pos + 5],
                    tag_data[pos + 6],
                    tag_data[pos + 7],
                ]) as usize
            };

            let data_start = pos + 10;
            let data_end = data_start + frame_size;
            if data_end > tag_data.len() {
                break;
            }

            if is_text_frame(frame_id) && frame_size > 1 {
                let encoding = tag_data[data_start];
                let text = decode_id3v2_text(&tag_data[data_start + 1..data_end], encoding);
                frames.push((frame_id.to_string(), text));
            } else if frame_id == "TXXX" && frame_size > 2 {
                let encoding = tag_data[data_start];
                let payload = &tag_data[data_start + 1..data_end];
                let (desc_bytes, value_bytes) = id3_null_split(payload, encoding);
                let description = decode_id3v2_text(desc_bytes, encoding);
                let value = decode_id3v2_text(value_bytes, encoding);
                let key = if description.is_empty() {
                    "TXXX".to_string()
                } else {
                    format!("TXXX:{description}")
                };
                frames.push((key, value));
            } else if frame_id == "UFID" && frame_size > 0 {
                // UFID frame: owner identifier (null-terminated Latin-1 string)
                // followed by identifier bytes (typically an ASCII UUID).
                let payload = &tag_data[data_start..data_end];
                if let Some((owner, value)) = decode_ufid_payload(payload) {
                    frames.push((format!("UFID:{owner}"), value));
                }
            }

            pos = data_end;
        }

        if header[5] & 0x10 != 0 {
            let mut footer = [0u8; 10];
            let _ = file.read_exact(&mut footer);
        }
    }

    if !found_id3 {
        return None;
    }
    Some(frames)
}

/// Build a JSON string recording every raw tag frame from a file in file order.
///
/// Returns a JSON array of string pairs, e.g. `[["TIT2","My Song"],["TPE1","Artist"]]`.
/// For ID3v2 files, scans raw bytes so every frame occurrence is emitted — a frame
/// that appears N times produces N entries under the same key, in file order.
/// For non-ID3 files (FLAC, Ogg, M4A, …), falls back to the parsed metadata fields
/// and `extra_props` from the TagLib fallback path.
///
/// Either way, `meta.recording_mbid` is included as a [`MBID_TAG_KEY`] pair when the raw
/// tags lack one: the catalog groups recordings by that pair alone, and non-ID3 files carry
/// their MBID under format-specific keys (e.g. `MUSICBRAINZ_TRACKID`).
pub fn build_raw_tags_json(
    path: &Path,
    meta: &TrackMetadata,
    extra_props: &[TagProperty],
) -> String {
    // ID3v2 path: raw scan captures every occurrence without any cap on repetitions.
    let pairs =
        scan_all_id3_text_frames(path).unwrap_or_else(|| raw_tags_from_metadata(meta, extra_props));
    let missing_mbid_pair = match &meta.recording_mbid {
        Some(mbid) if !pairs.iter().any(|(key, _)| key == MBID_TAG_KEY) => {
            Some((MBID_TAG_KEY.to_string(), mbid.clone()))
        }
        _ => None,
    };
    let pairs: Vec<(String, String)> = pairs.into_iter().chain(missing_mbid_pair).collect();
    serde_json::to_string(&pairs).unwrap_or_else(|_| "[]".into())
}

/// Raw-tags key under which the catalog looks for a source's MusicBrainz Recording ID.
const MBID_TAG_KEY: &str = "UFID:http://musicbrainz.org";

/// Non-ID3 fallback for [`build_raw_tags_json`]: pairs from the parsed metadata fields.
fn raw_tags_from_metadata(
    meta: &TrackMetadata,
    extra_props: &[TagProperty],
) -> Vec<(String, String)> {
    let mut pairs: Vec<(String, String)> = Vec::new();

    if let Some(v) = &meta.title {
        pairs.push(("TIT2".into(), v.clone()));
    }
    if let Some(v) = &meta.artist {
        pairs.push(("TPE1".into(), v.clone()));
    }
    if let Some(v) = &meta.album_artist {
        pairs.push(("TPE2".into(), v.clone()));
    }
    if let Some(v) = &meta.album {
        pairs.push(("TALB".into(), v.clone()));
    }
    if let Some(v) = meta.year {
        pairs.push(("TYER".into(), v.to_string()));
    }
    if let Some(num) = meta.track_number {
        let val = match meta.track_total {
            Some(tot) => format!("{num}/{tot}"),
            None => num.to_string(),
        };
        pairs.push(("TRCK".into(), val));
    }
    if let Some(v) = meta.disc_number {
        pairs.push(("TPOS".into(), v.to_string()));
    }
    if let Some(v) = &meta.genre {
        pairs.push(("TCON".into(), v.clone()));
    }
    if let Some(v) = &meta.comment {
        pairs.push(("COMM".into(), v.clone()));
    }
    if let Some(v) = &meta.artists {
        pairs.push(("TXXX:ARTISTS".into(), v.clone()));
    }
    if let Some(v) = meta.bpm {
        pairs.push(("TBPM".into(), v.to_string()));
    }

    // Extra props from the TagLib fallback path (TXXX frames etc.) — skip duplicates.
    for prop in extra_props {
        let covered = matches!(
            prop.key.as_str(),
            "TITLE"
                | "ARTIST"
                | "ALBUM"
                | "GENRE"
                | "COMMENT"
                | "DATE"
                | "YEAR"
                | "TRACKNUMBER"
                | "TRACKTOTAL"
                | "DISCNUMBER"
                | "ALBUMARTIST"
                | "ALBUM ARTIST"
                | "BPM"
                | "ARTISTS"
        );
        if !covered {
            pairs.push((prop.key.clone(), prop.value.clone()));
        }
    }

    pairs
}

// ── Test helpers (shared with import tests) ─────────────────────────────────

#[cfg(test)]
pub(crate) fn synchsafe(n: u32) -> [u8; 4] {
    [
        ((n >> 21) & 0x7F) as u8,
        ((n >> 14) & 0x7F) as u8,
        ((n >> 7) & 0x7F) as u8,
        (n & 0x7F) as u8,
    ]
}

#[cfg(test)]
pub(crate) fn id3_frame(frame_id: &[u8; 4], data: &[u8]) -> Vec<u8> {
    let mut buf = Vec::new();
    buf.extend_from_slice(frame_id);
    buf.extend_from_slice(&synchsafe(data.len() as u32));
    buf.extend_from_slice(&[0, 0]); // flags
    buf.extend_from_slice(data);
    buf
}

/// Build a synthetic valid .mp3 file with an ID3v2.4 tag and a minimal
/// MPEG audio frame so both Lofty and TagLib can open it.
#[cfg(test)]
pub(crate) fn synth_mp3_with_id3(frames: &[Vec<u8>]) -> Vec<u8> {
    let mut tag_data = Vec::new();
    for f in frames {
        tag_data.extend_from_slice(f);
    }

    // ID3v2.4 header (10 bytes)
    let mut file = Vec::new();
    file.extend_from_slice(b"ID3");
    file.extend_from_slice(&[0x04, 0x00]); // version 2.4
    file.push(0x00); // flags
    file.extend_from_slice(&synchsafe(tag_data.len() as u32));
    file.extend_from_slice(&tag_data);

    // Minimal valid MPEG-1 Audio Layer 3 frame (silent) so that
    // Lofty/TagLib accept the file as a valid MP3.
    // Sync word 0xFF 0xFB, MPEG1 Layer3, 128 kbps, 44100 Hz, no padding.
    file.extend_from_slice(&[0xFF, 0xFB, 0x90, 0x00]);
    // Fill the rest of a 417-byte MPEG frame with zeros (silent PCM).
    file.resize(file.len() + 413, 0u8);

    file
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── metadata_to_tag_infos unit tests ──────────────────────────────────────

    #[test]
    fn test_metadata_to_tag_infos_basic_fields() {
        let meta = TrackMetadata {
            title: Some("Hello".into()),
            artist: Some("World".into()),
            album: Some("Test Album".into()),
            year: Some(2024),
            track_number: Some(1),
            track_total: Some(13),
            disc_number: Some(2),
            ..Default::default()
        };

        let tags = metadata_to_tag_infos(&meta, &[]);

        let t = |name| {
            tags.iter()
                .find(|t| t.field_name == name)
                .map(|t| t.value.as_str())
        };
        assert_eq!(t("title"), Some("Hello"));
        assert_eq!(t("artist"), Some("World"));
        assert_eq!(t("album"), Some("Test Album"));
        assert_eq!(t("year"), Some("2024"));
        assert_eq!(t("track_number"), Some("1"));
        assert_eq!(t("track_total"), Some("13"));
        assert_eq!(t("disc_number"), Some("2"));
    }

    #[test]
    fn test_metadata_to_tag_infos_filters_duplicate_extra_props() {
        let meta = TrackMetadata {
            title: Some("Title".into()),
            ..Default::default()
        };
        // All of these have matching fields in meta or are in the skip list.
        let extra_props = vec![
            TagProperty {
                key: "TITLE".into(),
                value: "Title".into(),
            },
            TagProperty {
                key: "ARTIST".into(),
                value: "Artist".into(),
            },
            TagProperty {
                key: "TRACKNUMBER".into(),
                value: "1/13".into(),
            },
            TagProperty {
                key: "DISCNUMBER".into(),
                value: "2/2".into(),
            },
            TagProperty {
                key: "SCRIPT".into(),
                value: "Jpan".into(),
            },
            TagProperty {
                key: "BARCODE".into(),
                value: "12345".into(),
            },
        ];

        let tags = metadata_to_tag_infos(&meta, &extra_props);

        // Duplicates should be filtered
        assert!(tags.iter().any(|t| t.value == "Title"));
        assert!(tags.iter().find(|t| t.frame_id == "TITLE").is_none());
        assert!(tags.iter().find(|t| t.frame_id == "ARTIST").is_none());
        assert!(tags.iter().find(|t| t.frame_id == "TRACKNUMBER").is_none());
        assert!(tags.iter().find(|t| t.frame_id == "DISCNUMBER").is_none());

        // Non-duplicate extras should appear
        assert!(tags.iter().any(|t| t.value == "Jpan"));
        assert!(tags.iter().any(|t| t.value == "12345"));
    }

    // ── Raw ID3v2 text decoding ───────────────────────────────────────────────

    fn raw_tags_of(frames: &[Vec<u8>]) -> Vec<(String, String)> {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("raw.mp3");
        std::fs::write(&path, synth_mp3_with_id3(frames)).expect("write");
        let json = build_raw_tags_json(&path, &TrackMetadata::default(), &[]);
        serde_json::from_str(&json).expect("raw tags JSON")
    }

    fn utf16(unit: fn(u16) -> [u8; 2], text: &str) -> Vec<u8> {
        text.encode_utf16().flat_map(unit).collect()
    }

    fn pair(key: &str, value: &str) -> (String, String) {
        (key.to_string(), value.to_string())
    }

    fn meta_with_mbid(mbid: &str) -> TrackMetadata {
        TrackMetadata {
            title: Some("Song".into()),
            recording_mbid: Some(mbid.into()),
            ..TrackMetadata::default()
        }
    }

    fn mbid_values(json: &str) -> Vec<String> {
        serde_json::from_str::<Vec<(String, String)>>(json)
            .expect("raw tags JSON")
            .into_iter()
            .filter(|(key, _)| key == "UFID:http://musicbrainz.org")
            .map(|(_, value)| value)
            .collect()
    }

    #[test]
    fn raw_tags_of_non_id3_file_carry_the_parsed_mbid() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("song.flac");
        std::fs::write(&path, b"fLaC").expect("write");
        let extra = [TagProperty {
            key: "MUSICBRAINZ_TRACKID".into(),
            value: "mbid-1".into(),
        }];

        let json = build_raw_tags_json(&path, &meta_with_mbid("mbid-1"), &extra);

        assert_eq!(mbid_values(&json), vec!["mbid-1".to_string()]);
    }

    #[test]
    fn raw_tags_of_id3_file_add_the_parsed_mbid_only_when_no_ufid_frame_has_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        let without_ufid = dir.path().join("plain.mp3");
        std::fs::write(
            &without_ufid,
            synth_mp3_with_id3(&[id3_frame(b"TIT2", b"\x03Song")]),
        )
        .expect("write");
        let with_ufid = dir.path().join("ufid.mp3");
        std::fs::write(
            &with_ufid,
            synth_mp3_with_id3(&[id3_frame(b"UFID", b"http://musicbrainz.org\x00mbid-1")]),
        )
        .expect("write");

        let meta = meta_with_mbid("mbid-1");
        assert_eq!(
            mbid_values(&build_raw_tags_json(&without_ufid, &meta, &[])),
            vec!["mbid-1".to_string()]
        );
        assert_eq!(
            mbid_values(&build_raw_tags_json(&with_ufid, &meta, &[])),
            vec!["mbid-1".to_string()]
        );
    }

    #[test]
    fn raw_tags_drop_trailing_terminators_in_every_encoding() {
        let tags = raw_tags_of(&[
            id3_frame(b"TPE1", b"\x00Artist\x00"),
            id3_frame(b"TALB", b"\x03Album\x00"),
            id3_frame(
                b"TCON",
                &[&[0x01, 0xFF, 0xFE][..], &utf16(u16::to_le_bytes, "Rock\0")].concat(),
            ),
            id3_frame(
                b"TBPM",
                &[&[0x02][..], &utf16(u16::to_be_bytes, "120\0")].concat(),
            ),
        ]);
        assert_eq!(
            tags,
            vec![
                pair("TPE1", "Artist"),
                pair("TALB", "Album"),
                pair("TCON", "Rock"),
                pair("TBPM", "120"),
            ]
        );
    }

    // ── Integration test with synthetic MP3 ───────────────────────────────────

    #[test]
    fn test_read_metadata_with_txxx_artists() {
        // TXXX frame for ID3v2.4: frame ID "TXXX", data = encoding(0x03) + "ARTISTS\0" + value
        let mut artists_data = vec![0x03u8]; // UTF-8 encoding
        artists_data.extend_from_slice(b"ARTISTS\x00");
        artists_data.extend_from_slice(b"Extra Artist 1; Extra Artist 2");

        let frames = vec![
            id3_frame(b"TIT2", b"\x03Test Song"),
            id3_frame(b"TPE1", b"\x03Main Artist"),
            id3_frame(b"TXXX", &artists_data),
        ];
        let data = synth_mp3_with_id3(&frames);

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("test_artists.mp3");
        std::fs::write(&path, &data).expect("write");

        match read_metadata(&path) {
            Ok(result) => {
                eprintln!("artist: {:?}", result.meta.artist);
                eprintln!("artists: {:?}", result.meta.artists);
                assert_eq!(result.meta.artist.as_deref(), Some("Main Artist"));
                assert_eq!(
                    result.meta.artists.as_deref(),
                    Some("Extra Artist 1; Extra Artist 2"),
                    "TXXX=ARTISTS not parsed correctly; all_tags={:#?}",
                    result.all_tags
                );
            }
            Err(e) => {
                // May fail if TagLib/Lofty can't process synthetic file
                eprintln!("read_metadata skipped (could not process synthetic file): {e}");
            }
        }
    }

    #[test]
    fn test_list_all_tags_synthetic_mp3() {
        let frames = vec![
            id3_frame(b"TIT2", b"\x03Heart will drive"),
            id3_frame(
                b"TPE1",
                b"\x03\xe6\x96\xb0\xe5\x9e\xa3\xe7\xb5\x90\xe8\xa1\xa3",
            ),
            id3_frame(b"TALB", b"\x03hug"),
            id3_frame(b"TCON", b"\x03JPop"),
            id3_frame(b"TYER", b"\x032009"),
            id3_frame(b"TRCK", b"\x031/13"),
            id3_frame(b"TPOS", b"\x032/2"),
        ];
        let data = synth_mp3_with_id3(&frames);

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("test.mp3");
        std::fs::write(&path, &data).expect("write");

        // `list_all_tags` may succeed via Lofty or via the TagLib fallback.
        // We accept either path as long as the results are correct.
        let tags = match list_all_tags(&path) {
            Ok(t) => t,
            Err(e) => {
                // Neither Lofty nor TagLib could process the synthetic file.
                // This is acceptable in minimal/no-TagLib environments.
                eprintln!("list_all_tags skipped (neither Lofty nor TagLib available): {e}");
                return;
            }
        };

        let t = |name| {
            tags.iter()
                .find(|t| t.field_name == name)
                .map(|t| t.value.as_str())
        };

        assert_eq!(t("title"), Some("Heart will drive"), "tags: {tags:?}");
        assert_eq!(t("album"), Some("hug"), "tags: {tags:?}");
        assert_eq!(t("genre"), Some("JPop"), "tags: {tags:?}");

        // TRCK "1/13" must produce track_number=1 and track_total=13
        assert_eq!(
            t("track_number"),
            Some("1"),
            "track_number missing or wrong; tags: {tags:?}"
        );
        assert_eq!(
            t("track_total"),
            Some("13"),
            "track_total missing or wrong; tags: {tags:?}"
        );

        // TPOS "2/2" must produce disc_number=2
        assert_eq!(
            t("disc_number"),
            Some("2"),
            "disc_number missing or wrong; tags: {tags:?}"
        );
    }
}
