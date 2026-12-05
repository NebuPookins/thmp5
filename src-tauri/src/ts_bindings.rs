//! Generates `src/bindings.ts`, the frontend's TypeScript types for Tauri command arguments,
//! results and event payloads, from the Rust types (which derive `ts_rs::TS`).
//!
//! The file is checked in. `bindings_ts_is_up_to_date` fails when it no longer matches the Rust
//! types; regenerate it with `UPDATE_TS_BINDINGS=1 cargo test ts_bindings`.

use std::collections::BTreeSet;
use std::path::PathBuf;
use ts_rs::{Config, TS};

/// One exported type: its TypeScript name, the names of the declared types it refers to, and
/// its `export type <Name> = ...;` text (with its doc comment).
struct Declaration {
    name: String,
    dependencies: Vec<String>,
    text: String,
}

/// Builds a [`Declaration`] for each listed type, in order.
macro_rules! declarations {
    ($cfg:expr; $($ty:ty),+ $(,)?) => {
        [$(declaration::<$ty>($cfg)),+]
    };
}

fn declaration<T: TS + 'static>(cfg: &Config) -> Declaration {
    Declaration {
        name: T::ident(cfg),
        dependencies: T::dependencies(cfg)
            .into_iter()
            .map(|d| d.ts_name)
            .collect(),
        text: format!("{}export {}\n", T::docs().unwrap_or_default(), T::decl(cfg)),
    }
}

/// Every type crossing the IPC boundary. A type that a listed type refers to must be listed
/// too (`every_referenced_type_is_declared` checks this).
fn declarations() -> Vec<Declaration> {
    use crate::audio::{PlayerErrorEvent, TrackEndReason, TrackEndedEvent};
    use crate::commands::{
        FileDisposal, FrontendLogLevel, JobUpdate, PlayStarted, RecordingPage,
        ReplaceCorruptOutcome,
    };
    use crate::file_issues::{FileIssue, FileIssueKind};
    use crate::library::integrity_backfill::BackfillProgress;
    use crate::library::tag_writer::{MergeConflict, MergeDecision, TagWriteResult};
    use crate::models::*;
    use crate::storage::CatalogReloaded;

    // Rust's i64/u64/usize values cross the IPC boundary as JSON numbers.
    let cfg = Config::new().with_large_int("number");
    declarations![&cfg;
        // Player
        PlaybackStatus, PlayerState, PlayRequest, PlayStarted, SeekRequest, VolumeRequest,
        TrackEndReason, TrackEndedEvent, PlayerErrorEvent,
        // Library, import and configuration
        ImportStats, FixMergedRecordingsStats, ImportProgress, ExternalCommand, AppConfig,
        AppBootstrap, LibrarySummary, InitialSetupRequest, QueueSettingsUpdate, JobUpdate,
        CatalogReloaded, BackfillProgress,
        DbPoolLeaseInfo, DbPoolWaiterInfo, DbPoolDebugSnapshot,
        // Catalog rows
        ReleaseInfo, SourceRow, RecordingRow, RecordingPage, ArtistRow, ReleaseGroupRow,
        PlayHistoryInput, SourceRatingUpdateRequest, EntityRatingUpdate,
        RecordingRatingUpdateResult,
        // Smart playlists
        SmartPlaylistResult, PlaylistRow, SaveSmartPlaylistRequest,
        // Entity detail views
        ArtistDetail, ArtistReleaseGroup, GuestAppearanceTrack, GuestAppearanceReleaseGroup,
        ReleaseGroupDetail, ReleaseCompleteness, SourceDisagreementGroup, ReleaseDetail,
        MissingTrackDetail, MediumDetail, TrackDetail, RecordingDetail, RecordingArtistInfo,
        SourceDetail, SourceTagInfo, CompoundArtistCheck,
        // Tags and file issues
        Id3FrameDebugRequest, Id3FrameDebugInfo, TagWriteResult, MergeConflict, MergeDecision,
        FileIssueKind, FileIssue, RelinkCandidate, FileDisposal, ReplaceCorruptOutcome,
        // Logging
        FrontendLogLevel,
        // Last.fm
        LastFmStatus, LastFmAuthUrl, LastFmLovedTrack, LastFmLoveTrackRequest,
        LastFmNowPlayingRequest, LastFmScrobbleRequest, LastFmGetTrackLovedRequest,
        LastFmLovedStatusEvent,
    ]
    .into()
}

fn render(decls: &[Declaration]) -> String {
    let body: Vec<&str> = decls.iter().map(|d| d.text.as_str()).collect();
    format!(
        "// Generated from the Rust types by src-tauri/src/ts_bindings.rs. Do not edit.\n\
         // Regenerate with `UPDATE_TS_BINDINGS=1 cargo test ts_bindings` (in src-tauri).\n\n{}",
        body.join("\n")
    )
}

fn bindings_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../src/bindings.ts")
}

#[test]
fn bindings_ts_is_up_to_date() {
    let expected = render(&declarations());
    let path = bindings_path();
    if std::env::var_os("UPDATE_TS_BINDINGS").is_some() {
        std::fs::write(&path, &expected).expect("write src/bindings.ts");
        return;
    }
    let actual = std::fs::read_to_string(&path).unwrap_or_default();
    assert!(
        actual == expected,
        "src/bindings.ts is out of date with the Rust types; regenerate it with \
         `UPDATE_TS_BINDINGS=1 cargo test ts_bindings` (in src-tauri)"
    );
}

#[test]
fn every_referenced_type_is_declared() {
    let decls = declarations();
    let declared: BTreeSet<&str> = decls.iter().map(|d| d.name.as_str()).collect();
    let missing: BTreeSet<&str> = decls
        .iter()
        .flat_map(|d| &d.dependencies)
        .map(String::as_str)
        .filter(|name| !declared.contains(name))
        .collect();
    assert!(
        missing.is_empty(),
        "types referenced from src/bindings.ts but not listed in ts_bindings.rs: {missing:?}"
    );
}
