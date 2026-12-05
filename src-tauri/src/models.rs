use nonempty::NonEmpty;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

// ── IPC response types (serialized to frontend) ──────────────────────────────

#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq, TS)]
#[serde(rename_all = "snake_case")]
pub enum PlaybackStatus {
    #[default]
    Stopped,
    Loading,
    Playing,
    Paused,
}

#[derive(Debug, Clone, Serialize, TS)]
pub struct PlayerState {
    pub status: PlaybackStatus,
    pub source_id: Option<String>,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub duration_ms: Option<u64>,
    pub position_ms: u64,
    pub volume: f32,
    pub normalization_enabled: bool,
    pub normalization_gain: f32,
    pub normalization_source: String,
}

#[derive(Debug, Deserialize, TS)]
pub struct PlayRequest {
    pub source_id: String,
}

#[derive(Debug, Deserialize, TS)]
pub struct SeekRequest {
    pub position_ms: u64,
}

#[derive(Debug, Deserialize, TS)]
pub struct VolumeRequest {
    pub volume: f32,
}

#[derive(Debug, Serialize, TS)]
pub struct ImportStats {
    pub scanned: u32,
    pub imported: u32,
    pub skipped: u32,
    pub errors: u32,
    pub error_messages: Vec<String>,
}

#[derive(Debug, Serialize, TS)]
pub struct FixMergedRecordingsStats {
    pub recordings_checked: u32,
    pub recordings_split: u32,
    pub sources_reimported: u32,
    pub errors: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, TS)]
pub struct ImportProgress {
    pub is_running: bool,
    pub root_path: Option<String>,
    pub current_path: Option<String>,
    pub scanned: u32,
    pub imported: u32,
    pub skipped: u32,
    pub errors: u32,
    pub error_messages: Vec<String>,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    /// Number of files currently being fingerprinted (CPU-bound).
    pub fingerprinting_count: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
pub struct ExternalCommand {
    pub name: String,
    pub template: String,
}

#[derive(Debug, Clone, Serialize, TS)]
pub struct AppConfig {
    pub music_root: Option<String>,
    pub queue_history_limit: i64,
    pub external_commands: Vec<ExternalCommand>,
}

#[derive(Debug, Serialize, TS)]
pub struct AppBootstrap {
    pub needs_setup: bool,
    pub config: AppConfig,
    pub import_progress: ImportProgress,
    pub library_summary: LibrarySummary,
}

#[derive(Debug, Serialize, TS)]
pub struct LibrarySummary {
    pub recording_count: i64,
    pub artist_count: i64,
    pub release_group_count: i64,
    pub source_count: i64,
}

#[derive(Debug, Clone, Serialize, TS)]
pub struct DbPoolLeaseInfo {
    pub id: u64,
    pub purpose: String,
    pub acquired_at_unix_ms: i64,
    pub held_for_ms: u128,
}

#[derive(Debug, Clone, Serialize, TS)]
pub struct DbPoolWaiterInfo {
    pub id: u64,
    pub purpose: String,
    pub requested_at_unix_ms: i64,
    pub waiting_for_ms: u128,
}

#[derive(Debug, Clone, Serialize, TS)]
pub struct DbPoolDebugSnapshot {
    pub size: u32,
    pub idle: usize,
    pub active_connection_count: usize,
    pub waiting_request_count: usize,
    pub active_connections: Vec<DbPoolLeaseInfo>,
    pub waiting_requests: Vec<DbPoolWaiterInfo>,
}

#[derive(Debug, Clone, Serialize, TS)]
pub struct ReleaseInfo {
    pub release_group_id: String,
    pub release_group_title: String,
    pub track_position: Option<i64>,
    pub disc_position: Option<i64>,
    pub disc_total: Option<i64>,
}

/// One playable file/stream backing a recording. Ratings, play counts and
/// last-played are tracked here; a recording's values are derived from these.
#[derive(Debug, Clone, Serialize, TS)]
pub struct SourceRow {
    pub id: String,
    pub file_path: Option<String>,
    pub duration_ms: Option<i64>,
    pub format: Option<String>,
    pub rating: Option<f64>,
    pub play_count: i64,
    pub last_played: Option<String>,
}

/// A live library source that a missing source's user data could be relinked onto.
#[derive(Debug, Clone, PartialEq, Serialize, TS)]
pub struct RelinkCandidate {
    pub source_id: String,
    pub file_path: String,
    pub recording_id: String,
    pub title: String,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub duration_ms: Option<i64>,
    pub rating: Option<f64>,
    /// The candidate is in the same recording as the missing source (same hash, fingerprint or
    /// MBID), e.g. because the file was moved.
    pub same_recording: bool,
}

#[derive(Debug, Clone, Serialize, TS)]
pub struct RecordingRow {
    pub id: String,
    pub title: String,
    pub duration_ms: Option<i64>,
    pub primary_artist_id: Option<String>,
    pub artist_credit_name: Option<String>,
    pub genre: Option<String>,
    pub rating: Option<f64>,
    pub predicted_rating: Option<f64>,
    pub play_count: i64,
    pub last_played: Option<String>,
    pub primary_source_id: Option<String>,
    pub primary_source_path: Option<String>,
    pub tags: Vec<String>,
    pub artist_ids: Vec<String>,
    pub source_paths: Vec<String>,
    pub sources: Vec<SourceRow>,
    pub releases: Vec<ReleaseInfo>,
}

#[derive(Debug, Serialize, TS)]
pub struct ArtistRow {
    pub id: String,
    pub name: String,
    pub sort_name: String,
    pub release_group_count: i64,
    pub recording_count: i64,
    pub rating: Option<f64>,
    pub last_played: Option<String>,
}

#[derive(Debug, Serialize, TS)]
pub struct ReleaseGroupRow {
    pub id: String,
    pub title: String,
    pub artist_credit_name: Option<String>,
    pub primary_artist_id: Option<String>,
    pub release_count: i64,
    pub recording_count: i64,
    pub release_date: Option<String>,
    pub rating: Option<f64>,
    pub last_played: Option<String>,
}

#[derive(Debug, Deserialize, TS)]
pub struct InitialSetupRequest {
    pub music_root: String,
}

#[derive(Debug, Deserialize, TS)]
pub struct QueueSettingsUpdate {
    pub queue_history_limit: i64,
}

#[derive(Debug, Deserialize, TS)]
pub struct PlayHistoryInput {
    pub source_id: String,
    pub duration_played_ms: Option<i64>,
}

#[derive(Debug, Deserialize, TS)]
pub struct SourceRatingUpdateRequest {
    pub source_id: String,
    pub stars: Option<i64>,
}

#[derive(Debug, Clone, Serialize, TS)]
pub struct EntityRatingUpdate {
    pub id: String,
    pub rating: Option<f64>,
}

#[derive(Debug, Clone, Serialize, TS)]
pub struct RecordingRatingUpdateResult {
    pub recording: EntityRatingUpdate,
    pub release_groups: Vec<EntityRatingUpdate>,
    pub artists: Vec<EntityRatingUpdate>,
    /// Predicted ratings for recordings that share an artist or release group
    /// with the rated recording, so the frontend can refresh their displayed
    /// predicted-rating stars without a full re-fetch.
    pub affected_recordings: Vec<EntityRatingUpdate>,
}

#[derive(Debug, Deserialize, TS)]
pub struct Id3FrameDebugRequest {
    pub path: String,
    pub frame_id: String,
}

#[derive(Debug, Serialize, TS)]
pub struct Id3FrameDebugInfo {
    pub frame_id: String,
    pub field_name: String,
    pub version_major: u8,
    pub declared_encoding_byte: u8,
    pub declared_encoding_name: String,
    pub payload_len: usize,
    pub raw_payload_hex_preview: String,
    pub utf8: Option<String>,
    pub latin1: Option<String>,
    pub utf16_with_bom: Option<String>,
    pub utf16be_without_bom: Option<String>,
    pub utf16le_without_bom: Option<String>,
}

// ── Internal scanner metadata ─────────────────────────────────────────────────

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct TrackMetadata {
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album_artist: Option<String>,
    pub album: Option<String>,
    pub year: Option<u32>,
    pub track_number: Option<u32>,
    pub track_total: Option<u32>,
    pub disc_number: Option<u32>,
    pub duration_ms: u64,
    pub format: String,
    pub genre: Option<String>,
    pub bpm: Option<f64>,
    pub comment: Option<String>,
    pub replay_gain_track_db: Option<f64>,
    pub replay_gain_track_peak: Option<f64>,
    pub replay_gain_album_db: Option<f64>,
    pub replay_gain_album_peak: Option<f64>,
    /// TXXX=ARTISTS — semicolon-separated list of additional artists.
    pub artists: Option<String>,
    /// MusicBrainz Recording ID from UFID:http://musicbrainz.org tag.
    pub recording_mbid: Option<String>,
}

/// Describes a duplicate-frame override applied during metadata reading.
/// `lofty_value` is what Lofty returned (the last tag's value), and
/// `corrected_value` is what we use instead (the first tag's value).
#[derive(Debug)]
pub struct DuplicateFrameInfo {
    pub frame_id: String,
    pub field_name: String,
    pub lofty_value: String,
    pub corrected_value: String,
}

/// The header-derived duration disagreed with the duration measured from the file's packets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DurationCorrection {
    pub header_ms: u64,
    pub measured_ms: u64,
}

#[derive(Debug)]
pub struct MetadataReadResult {
    pub meta: TrackMetadata,
    pub warning: Option<String>,
    pub all_tags: Vec<TagProperty>,
    /// Frame IDs that had conflicting values across multiple ID3v2 tags.
    pub duplicate_frames: Vec<DuplicateFrameInfo>,
    /// Set when `meta.duration_ms` was overwritten because the header value was wrong.
    pub duration_correction: Option<DurationCorrection>,
    /// Verdict of decoding the whole stream. `None` when the scan did not run to completion
    /// (not attempted, or it failed); `Some(NotChecked)` when it ran but the codec can't be
    /// decoded here.
    pub integrity: Option<crate::audio_probe::StreamIntegrity>,
}

#[derive(Debug, Deserialize)]
pub struct TaglibHelperResponse {
    pub meta: TrackMetadata,
    pub warning: Option<String>,
    #[serde(default)]
    pub all_tags: Vec<TagProperty>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TagProperty {
    pub key: String,
    pub value: String,
}

// ── Query engine ──────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
pub struct SmartPlaylistRequest {
    pub query: String,
}

#[derive(Debug, Serialize, TS)]
pub struct SmartPlaylistResult {
    pub recordings: Vec<RecordingRow>,
    pub total_duration_ms: i64,
    pub sql: String, // for debugging/display
}

#[derive(Debug, Serialize, TS)]
pub struct PlaylistRow {
    pub id: i64,
    pub name: String,
    pub kind: String,
    pub query: Option<String>,
}

#[derive(Debug, Deserialize, TS)]
pub struct SaveSmartPlaylistRequest {
    pub name: String,
    pub query: String,
}

// ── Entity detail view types ─────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, TS)]
pub struct ArtistDetail {
    pub id: String,
    pub name: String,
    pub sort_name: String,
    pub mbid: Option<String>,
    pub rating: Option<f64>,
    pub last_played: Option<String>,
    pub recording_count: i64,
    pub release_group_count: i64,
    pub release_groups: Vec<ArtistReleaseGroup>,
    pub guest_appearances: Vec<GuestAppearanceReleaseGroup>,
}

#[derive(Debug, Clone, Serialize, TS)]
pub struct ArtistReleaseGroup {
    pub id: String,
    pub title: String,
    pub rg_type: Option<String>,
    pub release_date: Option<String>,
    pub recording_count: i64,
    pub rating: Option<f64>,
    pub primary_artist_id: Option<String>,
    pub artist_credit_name: Option<String>,
}

#[derive(Debug, Clone, Serialize, TS)]
pub struct GuestAppearanceTrack {
    pub recording_id: String,
    pub recording_title: String,
    pub track_position: Option<i64>,
    pub disc_position: Option<i64>,
}

#[derive(Debug, Clone, Serialize, TS)]
pub struct GuestAppearanceReleaseGroup {
    pub id: String,
    pub title: String,
    pub rg_type: Option<String>,
    pub release_date: Option<String>,
    pub primary_artist_id: Option<String>,
    pub artist_credit_name: Option<String>,
    pub tracks: Vec<GuestAppearanceTrack>,
}

#[derive(Debug, Clone, Serialize, TS)]
pub struct ReleaseGroupDetail {
    pub id: String,
    pub title: String,
    pub rg_type: Option<String>,
    pub artist_credit_name: Option<String>,
    pub primary_artist_id: Option<String>,
    pub rating: Option<f64>,
    pub last_played: Option<String>,
    pub release_date: Option<String>,
    pub releases: Vec<ReleaseDetail>,
}

#[derive(Debug, Clone, Serialize, TS)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ReleaseCompleteness {
    Complete,
    Incomplete {
        #[ts(type = "[MissingTrackDetail, ...Array<MissingTrackDetail>]")]
        missing_tracks: NonEmpty<MissingTrackDetail>,
    },
    Unknown {
        reason: String,
        disagreement_groups: Vec<SourceDisagreementGroup>,
    },
}

#[derive(Debug, Clone, Serialize, TS)]
pub struct SourceDisagreementGroup {
    pub description: String,
    pub source_paths: Vec<String>,
}

#[derive(Debug, Clone, Serialize, TS)]
pub struct ReleaseDetail {
    pub id: String,
    pub title: String,
    pub release_date: Option<String>,
    pub country: Option<String>,
    pub label: Option<String>,
    pub catalog_number: Option<String>,
    pub mediums: Vec<MediumDetail>,
    pub completeness: ReleaseCompleteness,
}

#[derive(Debug, Clone, Serialize, TS)]
pub struct MissingTrackDetail {
    pub disc_position: i64,
    pub track_position: i64,
    pub title: String,
    pub recording_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, TS)]
pub struct MediumDetail {
    pub id: String,
    pub position: i64,
    pub format: Option<String>,
    pub tracks: Vec<TrackDetail>,
}

#[derive(Debug, Clone, Serialize, TS)]
pub struct TrackDetail {
    pub id: String,
    pub position: i64,
    pub title: Option<String>,
    pub duration_ms: Option<i64>,
    pub recording_id: String,
    pub recording_title: String,
    pub artist_credit_name: Option<String>,
    pub primary_artist_id: Option<String>,
    pub has_source: bool,
    pub primary_source_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, TS)]
pub struct RecordingDetail {
    pub id: String,
    pub title: String,
    pub duration_ms: Option<i64>,
    pub genre: Option<String>,
    pub bpm: Option<f64>,
    pub comment: Option<String>,
    pub artist_credit_name: Option<String>,
    pub primary_artist_id: Option<String>,
    pub artist_credit_text: Option<String>,
    pub mbid: Option<String>,
    pub acoustid: Option<String>,
    pub rating: Option<f64>,
    pub play_count: i64,
    pub last_played: Option<String>,
    pub artists: Vec<RecordingArtistInfo>,
    pub releases: Vec<ReleaseInfo>,
    pub sources: Vec<SourceDetail>,
}

#[derive(Debug, Clone, Serialize, TS)]
pub struct RecordingArtistInfo {
    pub artist_id: String,
    pub name: String,
    pub position: i64,
    pub role: String,
    pub credited_as: Option<String>,
}

#[derive(Debug, Clone, Serialize, TS)]
pub struct SourceDetail {
    pub id: String,
    pub source_type: String,
    pub file_path: Option<String>,
    pub format: Option<String>,
    pub duration_ms: Option<i64>,
    pub replay_gain_track_db: Option<f64>,
    pub replay_gain_track_peak: Option<f64>,
    pub tags: Vec<SourceTagInfo>,
}

#[derive(Debug, Clone, Serialize, TS)]
pub struct SourceTagInfo {
    pub frame_id: String,
    pub field_name: String,
    pub value: String,
}

#[derive(Debug, Clone, Serialize, TS)]
pub struct CompoundArtistCheck {
    pub is_compound: bool,
    pub evidence_count: usize,
    pub total_sources_checked: usize,
    pub individual_artist_names: Vec<String>,
    pub source_examples: Vec<String>,
}

// ── Last.fm scrobbling ─────────────────────────────────────────────────────────

#[derive(Debug, Serialize, TS)]
pub struct LastFmStatus {
    pub configured: bool,
    pub logged_in: bool,
    pub username: Option<String>,
}

#[derive(Debug, Serialize, TS)]
pub struct LastFmAuthUrl {
    pub url: String,
}

/// One entry of the user's Last.fm loved-tracks list.
#[derive(Debug, Clone, PartialEq, Serialize, TS)]
pub struct LastFmLovedTrack {
    pub artist: String,
    pub track: String,
}

#[derive(Debug, Deserialize, TS)]
pub struct LastFmLoveTrackRequest {
    pub artist: String,
    pub track: String,
}

#[derive(Debug, Deserialize, TS)]
pub struct LastFmNowPlayingRequest {
    pub artist: String,
    pub track: String,
    pub album: Option<String>,
}

#[derive(Debug, Deserialize, TS)]
pub struct LastFmScrobbleRequest {
    pub artist: String,
    pub track: String,
    pub album: Option<String>,
    pub timestamp: i64,
}

#[derive(Debug, Deserialize, TS)]
pub struct LastFmGetTrackLovedRequest {
    pub artist: String,
    pub track: String,
}

/// Payload for the `lastfm-loved-status` event. Carries the source id the
/// loved-status lookup was for, so listeners can ignore stale results that
/// resolve after playback has already moved on to a different track. Uses
/// `source_id` rather than artist/track text: those strings come from the
/// playing file's raw ID3 tags, which can differ from the catalog's
/// MusicBrainz-derived `artist_credit_name`/`title` the frontend displays.
#[derive(Debug, Clone, Serialize, TS)]
pub struct LastFmLovedStatusEvent {
    /// `None` when the lookup failed: the status is unknown, not "not loved".
    pub loved: Option<bool>,
    pub source_id: String,
    pub artist: String,
    pub track: String,
}
