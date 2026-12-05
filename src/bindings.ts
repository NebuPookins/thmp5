// Generated from the Rust types by src-tauri/src/ts_bindings.rs. Do not edit.
// Regenerate with `UPDATE_TS_BINDINGS=1 cargo test ts_bindings` (in src-tauri).

export type PlaybackStatus = "stopped" | "loading" | "playing" | "paused";

export type PlayerState = { status: PlaybackStatus, source_id: string | null, title: string | null, artist: string | null, duration_ms: number | null, position_ms: number, volume: number, normalization_enabled: boolean, normalization_gain: number, normalization_source: string, };

export type PlayRequest = { source_id: string, };

/**
 * Result of `play`: the source actually handed to the engine. It differs from
 * the requested one when the requested file was missing and another source of
 * the same recording was used instead. (The engine applies the request
 * asynchronously, so a player snapshot taken here would still describe the
 * previous track.)
 */
export type PlayStarted = { source_id: string, };

export type SeekRequest = { position_ms: number, };

export type VolumeRequest = { volume: number, };

/**
 * Why the decoder stopped producing samples for a track.
 */
export type TrackEndReason = "completed" | "failed";

export type TrackEndedEvent = { source_id: string, position_ms: number, 
/**
 * `failed`: the decoder errored (already reported as a `player-error`); not counted as a play.
 */
reason: TrackEndReason, };

export type PlayerErrorEvent = { message: string, };

export type ImportStats = { scanned: number, imported: number, skipped: number, errors: number, error_messages: Array<string>, };

export type FixMergedRecordingsStats = { recordings_checked: number, recordings_split: number, sources_reimported: number, errors: Array<string>, };

export type ImportProgress = { is_running: boolean, root_path: string | null, current_path: string | null, scanned: number, imported: number, skipped: number, errors: number, error_messages: Array<string>, started_at: string | null, finished_at: string | null, 
/**
 * Number of files currently being fingerprinted (CPU-bound).
 */
fingerprinting_count: number, };

export type ExternalCommand = { name: string, template: string, };

export type AppConfig = { music_root: string | null, queue_history_limit: number, external_commands: Array<ExternalCommand>, };

export type AppBootstrap = { needs_setup: boolean, config: AppConfig, import_progress: ImportProgress, library_summary: LibrarySummary, };

export type LibrarySummary = { recording_count: number, artist_count: number, release_group_count: number, source_count: number, };

export type InitialSetupRequest = { music_root: string, };

export type QueueSettingsUpdate = { queue_history_limit: number, };

export type JobUpdate = { remaining: number, job_type: string, };

/**
 * Payload of the `catalog-reloaded` Tauri event.
 */
export type CatalogReloaded = { generation: number, };

/**
 * Progress of a backfill run, reported before the first file and after each one.
 */
export type BackfillProgress = { done: number, total: number, 
/**
 * Damaged files found so far in this run.
 */
damaged: number, };

export type DbPoolLeaseInfo = { id: number, purpose: string, acquired_at_unix_ms: number, held_for_ms: number, };

export type DbPoolWaiterInfo = { id: number, purpose: string, requested_at_unix_ms: number, waiting_for_ms: number, };

export type DbPoolDebugSnapshot = { size: number, idle: number, active_connection_count: number, waiting_request_count: number, active_connections: Array<DbPoolLeaseInfo>, waiting_requests: Array<DbPoolWaiterInfo>, };

export type ReleaseInfo = { release_group_id: string, release_group_title: string, track_position: number | null, disc_position: number | null, disc_total: number | null, };

/**
 * One playable file/stream backing a recording. Ratings, play counts and
 * last-played are tracked here; a recording's values are derived from these.
 */
export type SourceRow = { id: string, file_path: string | null, duration_ms: number | null, format: string | null, rating: number | null, play_count: number, last_played: string | null, };

export type RecordingRow = { id: string, title: string, duration_ms: number | null, primary_artist_id: string | null, artist_credit_name: string | null, genre: string | null, rating: number | null, predicted_rating: number | null, play_count: number, last_played: string | null, primary_source_id: string | null, primary_source_path: string | null, tags: Array<string>, artist_ids: Array<string>, source_paths: Array<string>, sources: Array<SourceRow>, releases: Array<ReleaseInfo>, };

/**
 * One page of recordings, tagged with the generation of the catalog it was
 * read from so callers can detect a catalog swap between pages.
 */
export type RecordingPage = { generation: number, rows: Array<RecordingRow>, };

export type ArtistRow = { id: string, name: string, sort_name: string, release_group_count: number, recording_count: number, rating: number | null, last_played: string | null, };

export type ReleaseGroupRow = { id: string, title: string, artist_credit_name: string | null, primary_artist_id: string | null, release_count: number, recording_count: number, release_date: string | null, rating: number | null, last_played: string | null, };

export type PlayHistoryInput = { source_id: string, duration_played_ms: number | null, };

export type SourceRatingUpdateRequest = { source_id: string, stars: number | null, };

export type EntityRatingUpdate = { id: string, rating: number | null, };

export type RecordingRatingUpdateResult = { recording: EntityRatingUpdate, release_groups: Array<EntityRatingUpdate>, artists: Array<EntityRatingUpdate>, 
/**
 * Predicted ratings for recordings that share an artist or release group
 * with the rated recording, so the frontend can refresh their displayed
 * predicted-rating stars without a full re-fetch.
 */
affected_recordings: Array<EntityRatingUpdate>, };

export type SmartPlaylistResult = { recordings: Array<RecordingRow>, total_duration_ms: number, sql: string, };

export type PlaylistRow = { id: number, name: string, kind: string, query: string | null, };

export type SaveSmartPlaylistRequest = { name: string, query: string, };

export type ArtistDetail = { id: string, name: string, sort_name: string, mbid: string | null, rating: number | null, last_played: string | null, recording_count: number, release_group_count: number, release_groups: Array<ArtistReleaseGroup>, guest_appearances: Array<GuestAppearanceReleaseGroup>, };

export type ArtistReleaseGroup = { id: string, title: string, rg_type: string | null, release_date: string | null, recording_count: number, rating: number | null, primary_artist_id: string | null, artist_credit_name: string | null, };

export type GuestAppearanceTrack = { recording_id: string, recording_title: string, track_position: number | null, disc_position: number | null, };

export type GuestAppearanceReleaseGroup = { id: string, title: string, rg_type: string | null, release_date: string | null, primary_artist_id: string | null, artist_credit_name: string | null, tracks: Array<GuestAppearanceTrack>, };

export type ReleaseGroupDetail = { id: string, title: string, rg_type: string | null, artist_credit_name: string | null, primary_artist_id: string | null, rating: number | null, last_played: string | null, release_date: string | null, releases: Array<ReleaseDetail>, };

export type ReleaseCompleteness = { "type": "complete" } | { "type": "incomplete", missing_tracks: [MissingTrackDetail, ...Array<MissingTrackDetail>], } | { "type": "unknown", reason: string, disagreement_groups: Array<SourceDisagreementGroup>, };

export type SourceDisagreementGroup = { description: string, source_paths: Array<string>, };

export type ReleaseDetail = { id: string, title: string, release_date: string | null, country: string | null, label: string | null, catalog_number: string | null, mediums: Array<MediumDetail>, completeness: ReleaseCompleteness, };

export type MissingTrackDetail = { disc_position: number, track_position: number, title: string, recording_id: string | null, };

export type MediumDetail = { id: string, position: number, format: string | null, tracks: Array<TrackDetail>, };

export type TrackDetail = { id: string, position: number, title: string | null, duration_ms: number | null, recording_id: string, recording_title: string, artist_credit_name: string | null, primary_artist_id: string | null, has_source: boolean, primary_source_id: string | null, };

export type RecordingDetail = { id: string, title: string, duration_ms: number | null, genre: string | null, bpm: number | null, comment: string | null, artist_credit_name: string | null, primary_artist_id: string | null, artist_credit_text: string | null, mbid: string | null, acoustid: string | null, rating: number | null, play_count: number, last_played: string | null, artists: Array<RecordingArtistInfo>, releases: Array<ReleaseInfo>, sources: Array<SourceDetail>, };

export type RecordingArtistInfo = { artist_id: string, name: string, position: number, role: string, credited_as: string | null, };

export type SourceDetail = { id: string, source_type: string, file_path: string | null, format: string | null, duration_ms: number | null, replay_gain_track_db: number | null, replay_gain_track_peak: number | null, tags: Array<SourceTagInfo>, };

export type SourceTagInfo = { frame_id: string, field_name: string, value: string, };

export type CompoundArtistCheck = { is_compound: boolean, evidence_count: number, total_sources_checked: number, individual_artist_names: Array<string>, source_examples: Array<string>, };

export type Id3FrameDebugRequest = { path: string, frame_id: string, };

export type Id3FrameDebugInfo = { frame_id: string, field_name: string, version_major: number, declared_encoding_byte: number, declared_encoding_name: string, payload_len: number, raw_payload_hex_preview: string, utf8: string | null, latin1: string | null, utf16_with_bom: string | null, utf16be_without_bom: string | null, utf16le_without_bom: string | null, };

/**
 * Result of a tag write operation.
 */
export type TagWriteResult = { 
/**
 * Path to the backup file (never auto-deleted).
 */
backup_path: string, 
/**
 * SHA-256 of the audio content before the write.
 */
pre_audio_hash: Array<number>, 
/**
 * SHA-256 of the audio content after the write (should match pre).
 */
post_audio_hash: Array<number>, 
/**
 * SHA-256 of the entire file before the write.
 */
pre_full_hash: Array<number>, 
/**
 * Number of frames in the rewritten tag.
 */
frame_count: number, };

/**
 * A single conflicting frame discovered across consecutive ID3v2 tags.
 */
export type MergeConflict = { 
/**
 * Wire frame ID (e.g. "TIT2", or "TXXX:description").
 */
frame_id: string, 
/**
 * Human-readable field name for the frame.
 */
field_name: string, 
/**
 * Ordered distinct values found across the tags.
 */
values: Array<string>, };

/**
 * The user's chosen value for one conflicting frame during a merge.
 */
export type MergeDecision = { frame_id: string, value: string, };

export type FileIssueKind = "manual" | "import_error" | "playback_error" | "duplicate_frame" | "backup_file_exists" | "duration_mismatch" | "corrupt_audio" | "missing_file";

export type FileIssue = { file_path: string, kind: FileIssueKind, message: string, 
/**
 * The source row id, for issues attached to a stored source, so the
 * frontend can act on it without re-querying.
 */
source_id?: string, recording_id?: string, 
/**
 * For DuplicateFrame issues: which ID3v2 frame was duplicated.
 */
frame_id?: string, 
/**
 * For DuplicateFrame issues: human-readable field name for the frame.
 */
field_name?: string, 
/**
 * For DuplicateFrame issues: the value Lofty returned (last tag).
 */
lofty_value?: string, 
/**
 * For DuplicateFrame issues: the corrected value (first tag).
 */
corrected_value?: string, 
/**
 * For BackupFileExists issues: path to the `.thmp5bak` file.
 */
backup_path?: string, };

/**
 * A live library source that a missing source's user data could be relinked onto.
 */
export type RelinkCandidate = { source_id: string, file_path: string, recording_id: string, title: string, artist: string | null, album: string | null, duration_ms: number | null, rating: number | null, 
/**
 * The candidate is in the same recording as the missing source (same hash, fingerprint or
 * MBID), e.g. because the file was moved.
 */
same_recording: boolean, };

/**
 * How the corrupt file is disposed of when it is replaced.
 */
export type FileDisposal = "trash" | "delete";

/**
 * Outcome of `replace_corrupt_source`. Failing to trash is an expected, recoverable outcome (the
 * frontend offers a permanent delete), so it is not a `CommandError`.
 */
export type ReplaceCorruptOutcome = { "outcome": "replaced" } | { "outcome": "trash_failed", message: string, };

/**
 * Severity of a message forwarded from the frontend.
 */
export type FrontendLogLevel = "debug" | "info" | "warn" | "error";

export type LastFmStatus = { configured: boolean, logged_in: boolean, username: string | null, };

export type LastFmAuthUrl = { url: string, };

/**
 * One entry of the user's Last.fm loved-tracks list.
 */
export type LastFmLovedTrack = { artist: string, track: string, };

export type LastFmLoveTrackRequest = { artist: string, track: string, };

export type LastFmNowPlayingRequest = { artist: string, track: string, album: string | null, };

export type LastFmScrobbleRequest = { artist: string, track: string, album: string | null, timestamp: number, };

export type LastFmGetTrackLovedRequest = { artist: string, track: string, };

/**
 * Payload for the `lastfm-loved-status` event. Carries the source id the
 * loved-status lookup was for, so listeners can ignore stale results that
 * resolve after playback has already moved on to a different track. Uses
 * `source_id` rather than artist/track text: those strings come from the
 * playing file's raw ID3 tags, which can differ from the catalog's
 * MusicBrainz-derived `artist_credit_name`/`title` the frontend displays.
 */
export type LastFmLovedStatusEvent = { 
/**
 * `None` when the lookup failed: the status is unknown, not "not loved".
 */
loved: boolean | null, source_id: string, artist: string, track: string, };
