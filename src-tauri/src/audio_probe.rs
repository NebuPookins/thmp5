use anyhow::{Context, Result};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::num::NonZeroU32;
use std::path::Path;
use symphonia::core::codecs::audio::well_known::{CODEC_ID_AAC, CODEC_ID_OPUS};
use symphonia::core::codecs::audio::{AudioCodecParameters, AudioDecoder, AudioDecoderOptions};
use symphonia::core::codecs::CodecParameters;
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, FormatReader, Track, TrackType};
use symphonia::core::io::{MediaSource, MediaSourceStream};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::units::{Duration, TimeBase};

pub(crate) fn probe_media_source<M>(
    path: &Path,
    media_source: M,
    force_extension: Option<&str>,
) -> Result<Box<dyn FormatReader>>
where
    M: MediaSource + 'static,
{
    let media_source = MediaSourceStream::new(Box::new(media_source), Default::default());
    let mut hint = Hint::new();
    if let Some(extension) =
        force_extension.or_else(|| path.extension().and_then(|ext| ext.to_str()))
    {
        hint.with_extension(extension);
    }

    symphonia::default::get_probe()
        .probe(
            &hint,
            media_source,
            FormatOptions::default(),
            MetadataOptions::default(),
        )
        .context("Failed to probe audio format")
}

/// The default audio track of `format` together with its audio codec parameters.
///
/// `None` if the container has no audio track or the track's codec parameters are unknown.
pub(crate) fn default_audio_track(
    format: &dyn FormatReader,
) -> Option<(&Track, &AudioCodecParameters)> {
    let track = format.default_track(TrackType::Audio)?;
    match track.codec_params.as_ref()? {
        CodecParameters::Audio(params) => Some((track, params)),
        _ => None,
    }
}

/// Create a decoder for `params` that emits every frame the container holds (no gapless
/// trimming of encoder delay/padding).
///
/// Symphonia 0.6's AAC decoder rejects HE-AAC streams whose AudioSpecificConfig explicitly
/// signals SBR/PS, where 0.5 decoded just the AAC-LC core. For those streams, retry with the
/// signalling stripped so the core is decoded as before.
pub(crate) fn make_audio_decoder(
    params: &AudioCodecParameters,
) -> symphonia::core::errors::Result<Box<dyn AudioDecoder>> {
    let codecs = symphonia::default::get_codecs();
    let opts = AudioDecoderOptions::default().gapless(false);
    codecs
        .make_audio_decoder(params, &opts)
        .or_else(|err| match aac_core_params(params) {
            Some(core) => codecs.make_audio_decoder(&core, &opts),
            None => Err(err),
        })
}

/// `params` with an explicit SBR/PS AudioSpecificConfig (hierarchical signalling: object type 5
/// or 29 wrapping AAC-LC) rewritten to the plain AAC-LC configuration of the core stream.
fn aac_core_params(params: &AudioCodecParameters) -> Option<AudioCodecParameters> {
    if params.codec != CODEC_ID_AAC {
        return None;
    }
    let core = aac_core_config(params.extra_data.as_deref()?)?;
    let mut core_params = params.clone();
    core_params.with_extra_data(core.into());
    Some(core_params)
}

/// Rewrite `AOT(5|29) rate chan extRate AOT(2) GASpecificConfig` as `AOT(2) rate chan
/// GASpecificConfig` (ISO/IEC 14496-3 1.6.2.1). `None` for any other layout.
fn aac_core_config(asc: &[u8]) -> Option<Vec<u8>> {
    const AOT_LC: u32 = 2;
    const AOT_SBR: u32 = 5;
    const AOT_PS: u32 = 29;
    const RATE_ESCAPE: u32 = 15;

    // Reads `n` (<= 32) bits starting at bit `pos`.
    let bits = |pos: usize, n: usize| -> Option<u32> {
        (pos + n <= asc.len() * 8).then(|| {
            (pos..pos + n).fold(0u32, |acc, i| {
                (acc << 1) | u32::from(asc[i / 8] >> (7 - i % 8) & 1)
            })
        })
    };
    // Width of a sampling-frequency field: an index, or an index escape plus explicit rate.
    let rate_len =
        |pos: usize| -> Option<usize> { Some(if bits(pos, 4)? == RATE_ESCAPE { 28 } else { 4 }) };

    let aot = bits(0, 5)?;
    if aot != AOT_SBR && aot != AOT_PS {
        return None;
    }
    let rate_pos = 5;
    let rate_len_core = rate_len(rate_pos)?;
    let chan_pos = rate_pos + rate_len_core;
    let ext_rate_pos = chan_pos + 4;
    let aot2_pos = ext_rate_pos + rate_len(ext_rate_pos)?;
    if bits(aot2_pos, 5)? != AOT_LC {
        return None;
    }
    // GASpecificConfig: frameLengthFlag, dependsOnCoreCoder, extensionFlag. Only the plain
    // form (no core-coder delay, no extension) is rewritten.
    let ga_pos = aot2_pos + 5;
    let ga = bits(ga_pos, 3)?;
    if ga & 0b011 != 0 {
        return None;
    }

    let fields = [
        (AOT_LC, 5),
        (bits(rate_pos, rate_len_core)?, rate_len_core),
        (bits(chan_pos, 4)?, 4),
        (ga, 3),
    ];
    let bit_stream: Vec<bool> = fields
        .iter()
        .flat_map(|&(value, len)| (0..len).rev().map(move |i| value >> i & 1 == 1))
        .collect();
    Some(
        bit_stream
            .chunks(8)
            .map(|byte| {
                (0..8).fold(0u8, |acc, i| {
                    (acc << 1) | u8::from(byte.get(i).copied().unwrap_or(false))
                })
            })
            .collect(),
    )
}

pub(crate) fn open_wave_mp3_payload(path: &Path) -> Result<Option<FileSegment>> {
    let mut file = File::open(path).with_context(|| format!("Cannot open {}", path.display()))?;
    let Some((data_offset, data_len)) = wave_mp3_data_range(&mut file)? else {
        return Ok(None);
    };
    Ok(Some(FileSegment::new(file, data_offset, data_len)?))
}

pub(crate) struct FileSegment {
    file: File,
    start: u64,
    len: u64,
    pos: u64,
}

impl FileSegment {
    fn new(mut file: File, start: u64, len: u64) -> Result<Self> {
        file.seek(SeekFrom::Start(start))?;
        Ok(Self {
            file,
            start,
            len,
            pos: 0,
        })
    }
}

impl Read for FileSegment {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let remaining = self.len.saturating_sub(self.pos) as usize;
        if remaining == 0 {
            return Ok(0);
        }
        let to_read = remaining.min(buf.len());
        let read = self.file.read(&mut buf[..to_read])?;
        self.pos = self.pos.saturating_add(read as u64);
        Ok(read)
    }
}

impl Seek for FileSegment {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        let next = match pos {
            SeekFrom::Start(offset) => offset as i128,
            SeekFrom::End(offset) => i128::from(self.len) + i128::from(offset),
            SeekFrom::Current(offset) => i128::from(self.pos) + i128::from(offset),
        };
        if next < 0 || next > i128::from(self.len) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "seek out of bounds",
            ));
        }
        let next = next as u64;
        self.file.seek(SeekFrom::Start(self.start + next))?;
        self.pos = next;
        Ok(self.pos)
    }
}

impl MediaSource for FileSegment {
    fn is_seekable(&self) -> bool {
        true
    }

    fn byte_len(&self) -> Option<u64> {
        Some(self.len)
    }
}

pub(crate) fn id3v2_end_offset(file: &mut File) -> Option<u64> {
    let mut header = [0u8; 10];
    file.read_exact(&mut header).ok()?;
    if &header[0..3] != b"ID3" {
        return None;
    }
    let size = ((header[6] as u64) << 21)
        | ((header[7] as u64) << 14)
        | ((header[8] as u64) << 7)
        | (header[9] as u64);
    Some(10 + size)
}

fn wave_mp3_data_range(file: &mut File) -> Result<Option<(u64, u64)>> {
    // Some files have multiple consecutive ID3v2 tags before the RIFF/WAVE
    // header (e.g. ID3v2.3 followed by ID3v2.4).  Skip all of them.
    let mut riff_offset = id3v2_end_offset(file).unwrap_or_default();
    loop {
        file.seek(SeekFrom::Start(riff_offset))?;
        let mut tag_header = [0u8; 10];
        if file.read_exact(&mut tag_header).is_err() || &tag_header[0..3] != b"ID3" {
            break;
        }
        let size = ((tag_header[6] as u64) << 21)
            | ((tag_header[7] as u64) << 14)
            | ((tag_header[8] as u64) << 7)
            | (tag_header[9] as u64);
        riff_offset += 10 + size;
    }

    file.seek(SeekFrom::Start(riff_offset))?;

    let mut header = [0u8; 12];
    if file.read_exact(&mut header).is_err() {
        return Ok(None);
    }
    if &header[0..4] != b"RIFF" || &header[8..12] != b"WAVE" {
        return Ok(None);
    }

    let mut format_tag = None;
    let mut data_range = None;
    loop {
        let mut chunk_header = [0u8; 8];
        if file.read_exact(&mut chunk_header).is_err() {
            break;
        }

        let chunk_size =
            u32::from_le_bytes(chunk_header[4..8].try_into().expect("chunk size slice")) as u64;
        let chunk_data_offset = file.stream_position()?;

        match &chunk_header[0..4] {
            b"fmt " if chunk_size >= 2 => {
                let mut tag = [0u8; 2];
                file.read_exact(&mut tag)?;
                format_tag = Some(u16::from_le_bytes(tag));
            }
            b"data" => {
                data_range = Some((chunk_data_offset, chunk_size));
            }
            _ => {}
        }

        let padded_size = chunk_size + (chunk_size % 2);
        file.seek(SeekFrom::Start(chunk_data_offset + padded_size))?;

        if format_tag.is_some() && data_range.is_some() {
            break;
        }
    }

    let is_mp3_wave = matches!(format_tag, Some(0x0050 | 0x0055));
    Ok(if is_mp3_wave { data_range } else { None })
}

/// Probe `path`, retrying past a malformed ID3v2 header or inside a RIFF/WAVE wrapper when the
/// plain probe fails.
pub(crate) fn probe_with_fallbacks(path: &Path) -> Result<Box<dyn FormatReader>> {
    let file = File::open(path).with_context(|| format!("Cannot open {}", path.display()))?;
    let probed = match probe_media_source(path, file, None) {
        Ok(probed) => probed,
        Err(first_err) => {
            let msg = format!("{first_err:#}");
            let id3_issue = msg.contains("id3v2") || msg.contains("malformed");
            let retry = if id3_issue {
                File::open(path)
                    .ok()
                    .and_then(|mut f| {
                        let offset = id3v2_end_offset(&mut f)?;
                        use std::io::Seek;
                        f.seek(std::io::SeekFrom::Start(offset)).ok()?;
                        tracing::warn!(
                            path = %path.display(),
                            error = %first_err,
                            "Retrying probe after skipping malformed ID3v2 header"
                        );
                        Some(f)
                    })
                    .and_then(|f2| probe_media_source(path, f2, None).ok())
            } else {
                None
            };
            match retry {
                Some(result) => result,
                None => {
                    if let Some(segment) = open_wave_mp3_payload(path)? {
                        tracing::warn!(
                            path = %path.display(),
                            error = %first_err,
                            "Retrying probe by decoding MP3 payload from RIFF/WAVE wrapper"
                        );
                        probe_media_source(path, segment, Some("mp3"))?
                    } else {
                        return Err(first_err);
                    }
                }
            }
        }
    };
    Ok(probed)
}

/// Maximum disagreement between the header-derived and the measured duration that is still
/// treated as agreement (encoder delay/padding and rounding account for tens of milliseconds).
const DURATION_TOLERANCE_MS: u64 = 1_000;

/// Frames the decoder rejected: how many, and where the first one sits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BadFrames {
    pub count: NonZeroU32,
    pub first_ms: u64,
}

/// What is wrong with a stream. There is no "nothing wrong" value: a `Damage` always
/// describes at least one problem.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Damage {
    /// The container delivered every packet but some failed to decode.
    Frames(BadFrames),
    /// Reading the container failed part-way, so the rest of the file is unreachable.
    /// `frames` holds any decode failures found before that point.
    StreamError {
        at_ms: u64,
        frames: Option<BadFrames>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StreamIntegrity {
    Clean,
    Damaged(Damage),
    /// The audio could not be decoded here (e.g. Opus, which symphonia lacks), so nothing
    /// can be said about its integrity.
    NotChecked,
}

impl StreamIntegrity {
    /// Human-readable description of the corruption, `None` when none is known.
    pub(crate) fn description(&self) -> Option<String> {
        match self {
            Self::Clean | Self::NotChecked => None,
            Self::Damaged(damage) => Some(damage.description()),
        }
    }
}

impl Damage {
    fn description(&self) -> String {
        let frames_text = |f: &BadFrames| {
            format!(
                "{} frame{} failed to decode; first at {}",
                f.count,
                if f.count.get() == 1 { "" } else { "s" },
                format_position(f.first_ms)
            )
        };
        match self {
            Self::Frames(f) => frames_text(f),
            Self::StreamError {
                at_ms,
                frames: None,
            } => format!("stream ends with an error at {}", format_position(*at_ms)),
            Self::StreamError {
                at_ms,
                frames: Some(f),
            } => format!(
                "{}; stream ends with an error at {}",
                frames_text(f),
                format_position(*at_ms)
            ),
        }
    }
}

/// `m:ss`, or `h:mm:ss` from one hour up.
fn format_position(ms: u64) -> String {
    let secs = ms / 1_000;
    let (h, m, s) = (secs / 3_600, secs / 60 % 60, secs % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

/// Result of one pass over every packet of a file's default audio track.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AudioScan {
    /// Sum of the frames decoded from each packet; `None` when demuxing failed part-way (the sum
    /// would be incomplete) or no packet decoded to any audio, so callers keep the header
    /// duration.
    pub duration_ms: Option<u64>,
    pub integrity: StreamIntegrity,
}

/// `dur` (in `time_base` units) in nanoseconds; `None` on overflow.
fn duration_ns(time_base: TimeBase, dur: Duration) -> Option<u128> {
    u128::try_from(time_base.calc_duration(dur)?.as_nanos()).ok()
}

fn ns_to_ms(ns: u128) -> u64 {
    u64::try_from(ns / 1_000_000).unwrap_or(u64::MAX)
}

/// Demux and decode every packet of the default audio track of `path`.
///
/// The duration is the sum of the duration of every packet actually present in the container,
/// rather than a header field (Xing/VBRI frame counts, bitrate estimates) that can be wrong or
/// missing. The integrity verdict counts packets the decoder rejects and notes when the
/// container stops yielding packets before the end of the file. A rejected final packet is not
/// counted: truncated last frames are common and harmless.
///
/// CPU-bound; call from `spawn_blocking`.
pub(crate) fn scan_audio(path: &Path) -> Result<AudioScan> {
    let mut format = probe_with_fallbacks(path)?;
    let (track, params) =
        default_audio_track(format.as_ref()).context("No default audio track found")?;
    let track_id = track.id;
    let time_base = track.time_base.context("Track has no time base")?;

    let mut decoder = if params.codec == CODEC_ID_OPUS {
        tracing::debug!(path = %path.display(), "Opus is not decodable by symphonia; skipping integrity check");
        None
    } else {
        make_audio_decoder(params)
            .inspect_err(|e| {
                tracing::warn!(path = %path.display(), error = %e, "No decoder available; skipping integrity check")
            })
            .ok()
    };

    // Nanoseconds rather than `time_base` units: decoded frames are counted at the decoder's
    // output rate, which can differ from the container's time base (e.g. HE-AAC core decoding).
    let mut total_ns: u128 = 0;
    // The longest any packet has decoded to; bounds packets whose length is taken on trust.
    let mut longest_decoded_ns: Option<u128> = None;
    let mut bad_at_ms: Vec<u64> = Vec::new();
    let mut last_packet_failed = false;

    // `Some(position)` when reading the container failed before the end of the file.
    // Readers return `ResetRequired` at a track-parameter boundary (e.g. chained Ogg); that is
    // not damage. Only a reader that keeps returning it without yielding a packet is stuck.
    const MAX_CONSECUTIVE_RESETS: u32 = 8;
    let mut consecutive_resets = 0u32;
    let stream_error_ms: Option<u64> = loop {
        let next = format.next_packet();
        if !matches!(next, Err(SymphoniaError::ResetRequired)) {
            consecutive_resets = 0;
        }
        match next {
            Err(SymphoniaError::ResetRequired) if consecutive_resets < MAX_CONSECUTIVE_RESETS => {
                consecutive_resets += 1;
                tracing::debug!(path = %path.display(), position_ms = ns_to_ms(total_ns), "Stream reset; resetting decoder");
                if let Some(d) = decoder.as_mut() {
                    d.reset();
                }
            }
            Ok(Some(packet)) if packet.track_id == track_id => {
                // Every frame the decoder emits for the packet (gapless is off, so including
                // delay/padding), at the rate it emits them, which can differ from the
                // container's time base (e.g. HE-AAC core decoding). `None` when not decoded.
                let (failed, decoded_ns) = match decoder.as_mut() {
                    None => (false, None),
                    Some(d) => match d.decode(&packet) {
                        Ok(buf) => {
                            let frames = u64::try_from(buf.frames()).unwrap_or(u64::MAX);
                            let ns = TimeBase::try_from_recip(buf.spec().rate())
                                .and_then(|tb| duration_ns(tb, Duration::from(frames)));
                            (false, ns)
                        }
                        Err(SymphoniaError::ResetRequired) => {
                            d.reset();
                            (false, None)
                        }
                        Err(e) => {
                            let at_ms = ns_to_ms(total_ns);
                            tracing::warn!(
                                path = %path.display(),
                                position_ms = at_ms,
                                error = %e,
                                "Audio frame failed to decode"
                            );
                            bad_at_ms.push(at_ms);
                            (true, None)
                        }
                    },
                };
                last_packet_failed = failed;
                // A zero-frame decode (e.g. Vorbis's first packet, all overlap) is no bound.
                longest_decoded_ns = longest_decoded_ns.max(decoded_ns.filter(|&ns| ns > 0));
                // An undecoded packet falls back to the container's `block_dur`, trusted no
                // further than the longest decoded packet: symphonia 0.6.1's MP3 reader gives
                // each frame past the Xing/Info frame count a `trim_end` equal to its distance
                // from that count, so `block_dur` grows without bound when the header
                // understates the stream.
                let packet_ns = decoded_ns
                    .or_else(|| {
                        let ns = duration_ns(time_base, packet.block_dur())?;
                        Some(longest_decoded_ns.map_or(ns, |longest| ns.min(longest)))
                    })
                    .and_then(|ns| total_ns.checked_add(ns));
                total_ns = packet_ns.with_context(|| {
                    format!(
                        "Measured duration overflows at {} (packet block_dur {}, time base {time_base})",
                        format_position(ns_to_ms(total_ns)),
                        packet.block_dur().get()
                    )
                })?;
            }
            Ok(Some(_)) => {}
            Ok(None) => break None,
            Err(SymphoniaError::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                break None
            }
            // Any other error means the rest of the file is unreachable and the sum incomplete.
            Err(e) => {
                let at_ms = ns_to_ms(total_ns);
                tracing::warn!(
                    path = %path.display(),
                    position_ms = at_ms,
                    error = %e,
                    "Audio stream ended with a read error"
                );
                break Some(at_ms);
            }
        }
    };
    // A truncated final frame is common and harmless; only forgive it when the stream really
    // ended there (after a read error, the "last" packet was not the end of the file).
    if last_packet_failed && stream_error_ms.is_none() {
        if let Some(ms) = bad_at_ms.pop() {
            tracing::debug!(path = %path.display(), position_ms = ms, "Ignoring decode failure on the final packet");
        }
    }
    let bad = NonZeroU32::new(u32::try_from(bad_at_ms.len()).unwrap_or(u32::MAX))
        .zip(bad_at_ms.first())
        .map(|(count, &first_ms)| BadFrames { count, first_ms });

    let integrity = match (decoder.is_some(), stream_error_ms, bad) {
        (_, Some(at_ms), frames) => StreamIntegrity::Damaged(Damage::StreamError { at_ms, frames }),
        (false, None, _) => StreamIntegrity::NotChecked,
        (true, None, Some(frames)) => StreamIntegrity::Damaged(Damage::Frames(frames)),
        (true, None, None) => StreamIntegrity::Clean,
    };
    // With a decoder that never produced audio, the sum rests entirely on the container's
    // packet lengths, which `block_dur` can inflate without bound (see above): don't report one.
    let nothing_decoded = decoder.is_some() && longest_decoded_ns.is_none();
    if nothing_decoded && stream_error_ms.is_none() {
        tracing::warn!(path = %path.display(), "No packet decoded to any audio; duration not measured");
    }
    let duration_ms = match (stream_error_ms, nothing_decoded) {
        (None, false) => Some(ns_to_ms(total_ns)),
        _ => None,
    };
    Ok(AudioScan {
        duration_ms,
        integrity,
    })
}

/// Decide which duration to trust. Returns the measured value when it disagrees with the
/// header-derived one by more than [`DURATION_TOLERANCE_MS`], otherwise `None`.
pub(crate) fn duration_correction(
    header_ms: u64,
    measured_ms: u64,
) -> Option<crate::models::DurationCorrection> {
    (measured_ms > 0 && header_ms.abs_diff(measured_ms) > DURATION_TOLERANCE_MS).then_some(
        crate::models::DurationCorrection {
            header_ms,
            measured_ms,
        },
    )
}

#[cfg(test)]
mod duration_tests {
    use super::*;

    #[test]
    fn agreeing_durations_need_no_correction() {
        assert_eq!(duration_correction(1_398_230, 1_398_300), None);
    }

    #[test]
    fn disagreeing_durations_report_the_measured_value() {
        let c = duration_correction(2_291_905, 1_398_230).unwrap();
        assert_eq!((c.header_ms, c.measured_ms), (2_291_905, 1_398_230));
    }

    #[test]
    fn failed_measurement_never_corrects() {
        assert_eq!(duration_correction(1_000_000, 0), None);
    }
}

#[cfg(test)]
mod aac_core_tests {
    use super::*;

    #[test]
    fn explicit_sbr_config_is_reduced_to_the_aac_lc_core() {
        // AOT 5 (SBR), 22050 Hz, mono, extension rate 44100 Hz, AOT 2 (LC), plain GASpecificConfig.
        assert_eq!(
            aac_core_config(&[0x2B, 0x8A, 0x08, 0x00]),
            Some(vec![0x13, 0x88])
        );
    }

    #[test]
    fn explicit_ps_config_is_reduced_to_the_aac_lc_core() {
        // AOT 29 (PS), 22050 Hz, mono, extension rate 44100 Hz, AOT 2 (LC), plain GASpecificConfig.
        assert_eq!(
            aac_core_config(&[0xEB, 0x8A, 0x08, 0x00]),
            Some(vec![0x13, 0x88])
        );
    }

    #[test]
    fn plain_aac_lc_config_is_left_alone() {
        assert_eq!(aac_core_config(&[0x13, 0x88]), None);
    }

    #[test]
    fn truncated_config_is_rejected() {
        assert_eq!(aac_core_config(&[0x2B, 0x8A]), None);
    }
}

#[cfg(test)]
mod scan_tests {
    use super::*;

    const FIXTURE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/tone-2s.mp3");

    fn damaged_by_overwriting_middle(dir: &Path) -> std::path::PathBuf {
        let mut bytes = std::fs::read(FIXTURE).unwrap();
        let mid = bytes.len() / 2;
        // Deterministic noise with no frame sync words.
        bytes[mid..mid + 1_500]
            .iter_mut()
            .enumerate()
            .for_each(|(i, b)| *b = (i as u8).wrapping_mul(37) & 0x7F);
        let path = dir.join("damaged.mp3");
        std::fs::write(&path, bytes).unwrap();
        path
    }

    #[test]
    fn clean_file_scans_clean_with_its_real_duration() {
        let scan = scan_audio(Path::new(FIXTURE)).unwrap();
        assert_eq!(scan.integrity, StreamIntegrity::Clean);
        let ms = scan.duration_ms.unwrap();
        assert!((1_900..=2_200).contains(&ms), "duration was {ms} ms");
    }

    /// An MP3 whose Xing/Info frame count covers only part of the stream (e.g. audio appended
    /// after encoding) still measures as the full stream: every frame is played.
    #[test]
    fn mp3_longer_than_its_info_frame_count_measures_the_whole_stream() {
        let dir = tempfile::tempdir().unwrap();
        let once = std::fs::read(FIXTURE).unwrap();
        let path = dir.path().join("appended.mp3");
        std::fs::write(&path, [once.as_slice(), once.as_slice()].concat()).unwrap();
        let scan = scan_audio(&path).unwrap();
        let ms = scan.duration_ms.unwrap();
        assert!((3_800..=4_400).contains(&ms), "duration was {ms} ms");
    }

    #[test]
    fn overwritten_middle_is_reported_damaged() {
        let dir = tempfile::tempdir().unwrap();
        let path = damaged_by_overwriting_middle(dir.path());
        let scan = scan_audio(&path).unwrap();
        assert!(
            matches!(scan.integrity, StreamIntegrity::Damaged(_)),
            "expected damage, got {:?}",
            scan.integrity
        );
        assert!(scan.integrity.description().is_some());
    }

    #[test]
    fn clean_and_unchecked_have_no_description() {
        assert_eq!(StreamIntegrity::Clean.description(), None);
        assert_eq!(StreamIntegrity::NotChecked.description(), None);
    }

    #[test]
    fn describes_bad_frames_with_count_and_position() {
        let frames = BadFrames {
            count: NonZeroU32::new(3).unwrap(),
            first_ms: 362_000,
        };
        assert_eq!(
            StreamIntegrity::Damaged(Damage::Frames(frames)).description(),
            Some("3 frames failed to decode; first at 6:02".into())
        );
        let one = BadFrames {
            count: NonZeroU32::MIN,
            first_ms: 5_000,
        };
        assert_eq!(
            Damage::Frames(one).description(),
            "1 frame failed to decode; first at 0:05"
        );
    }

    #[test]
    fn describes_stream_errors_with_and_without_bad_frames() {
        assert_eq!(
            Damage::StreamError {
                at_ms: 250_000,
                frames: None
            }
            .description(),
            "stream ends with an error at 4:10"
        );
        let frames = BadFrames {
            count: NonZeroU32::new(2).unwrap(),
            first_ms: 3_723_000,
        };
        assert_eq!(
            Damage::StreamError {
                at_ms: 3_800_000,
                frames: Some(frames)
            }
            .description(),
            "2 frames failed to decode; first at 1:02:03; stream ends with an error at 1:03:20"
        );
    }
}
