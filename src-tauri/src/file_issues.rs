use crate::file_issue_events::FileIssuesChanged;
use serde::Serialize;
use std::collections::HashSet;
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, PartialEq, Serialize, ts_rs::TS)]
#[serde(rename_all = "snake_case")]
pub enum FileIssueKind {
    Manual,
    ImportError,
    PlaybackError,
    DuplicateFrame,
    BackupFileExists,
    DurationMismatch,
    /// The audio stream has frames the decoder rejects, or ends with an error.
    CorruptAudio,
    /// The source's audio file no longer exists on disk.
    MissingFile,
}

impl FileIssueKind {
    /// Whether an issue of this kind stays relevant once its file is known to be missing.
    /// Every kind must decide: user-authored notes and the missing-file issue itself stay, while
    /// problems detected in the file's contents or tags are noise.
    pub fn survives_missing_file(&self) -> bool {
        match self {
            FileIssueKind::Manual | FileIssueKind::MissingFile => true,
            FileIssueKind::ImportError
            | FileIssueKind::PlaybackError
            | FileIssueKind::DuplicateFrame
            | FileIssueKind::BackupFileExists
            | FileIssueKind::DurationMismatch
            | FileIssueKind::CorruptAudio => false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, ts_rs::TS)]
// Every `Option` field is `skip_serializing_if = "Option::is_none"`, i.e. absent rather than null.
#[ts(optional_fields)]
pub struct FileIssue {
    pub file_path: String,
    pub kind: FileIssueKind,
    pub message: String,
    /// The source row id, for issues attached to a stored source, so the
    /// frontend can act on it without re-querying.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recording_id: Option<String>,
    /// For DuplicateFrame issues: which ID3v2 frame was duplicated.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frame_id: Option<String>,
    /// For DuplicateFrame issues: human-readable field name for the frame.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub field_name: Option<String>,
    /// For DuplicateFrame issues: the value Lofty returned (last tag).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lofty_value: Option<String>,
    /// For DuplicateFrame issues: the corrected value (first tag).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub corrected_value: Option<String>,
    /// For BackupFileExists issues: path to the `.thmp5bak` file.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backup_path: Option<String>,
}

impl FileIssue {
    /// An issue attached to a stored source row (no frame/backup details).
    pub fn for_source(
        kind: FileIssueKind,
        file_path: String,
        source_id: String,
        recording_id: Option<String>,
        message: String,
    ) -> Self {
        Self {
            file_path,
            kind,
            message,
            source_id: Some(source_id),
            recording_id,
            frame_id: None,
            field_name: None,
            lofty_value: None,
            corrected_value: None,
            backup_path: None,
        }
    }
}

/// Rating assumed for a file with no actual or predicted rating.
const UNRATED_SORT_RATING: f64 = 3.0;

/// Orders issues so those on the best-rated files come first. `rating_of` gives
/// the actual or predicted rating of a file's recording; files without one count
/// as [`UNRATED_SORT_RATING`]. Issues with equal ratings keep their relative order.
pub fn sorted_by_rating_desc(
    issues: impl IntoIterator<Item = FileIssue>,
    rating_of: impl Fn(&str) -> Option<f64>,
) -> Vec<FileIssue> {
    let mut rated: Vec<(f64, FileIssue)> = issues
        .into_iter()
        .map(|issue| {
            let rating = rating_of(&issue.file_path).unwrap_or(UNRATED_SORT_RATING);
            (rating, issue)
        })
        .collect();
    rated.sort_by(|(a, _), (b, _)| b.total_cmp(a));
    rated.into_iter().map(|(_, issue)| issue).collect()
}

/// Drops every issue about a file in `missing_paths`, except user-authored `Manual` notes and
/// `MissingFile` issues themselves: problems detected in a file that no longer exists are
/// noise.
pub fn suppress_for_missing<'a>(
    issues: impl IntoIterator<Item = FileIssue> + 'a,
    missing_paths: &'a HashSet<&'a str>,
) -> impl Iterator<Item = FileIssue> + 'a {
    issues.into_iter().filter(|issue| {
        issue.kind.survives_missing_file() || !missing_paths.contains(issue.file_path.as_str())
    })
}

/// Shared, in-memory log of files that have encountered problems.
/// Cheap to clone — all clones share the same underlying list.
/// Every change to the list marks its [`FileIssuesChanged`] signal.
#[derive(Clone, Default)]
pub struct FileIssueLog {
    issues: Arc<Mutex<Vec<FileIssue>>>,
    changed: FileIssuesChanged,
}

impl FileIssueLog {
    pub fn new(changed: FileIssuesChanged) -> Self {
        Self {
            issues: Arc::default(),
            changed,
        }
    }

    /// The signal this log marks; also for callers that change other issue sources alongside it.
    pub fn changed(&self) -> &FileIssuesChanged {
        &self.changed
    }

    /// Run `f` on the list, marking the signal if it reports that it changed the list.
    fn update(&self, f: impl FnOnce(&mut Vec<FileIssue>) -> bool) {
        let changed = match self.issues.lock() {
            Ok(mut issues) => f(&mut issues),
            Err(_) => {
                tracing::error!("File issue log mutex poisoned; dropping an update");
                false
            }
        };
        if changed {
            self.changed.mark();
        }
    }

    pub fn push_import_error(&self, file_path: impl Into<String>, message: impl Into<String>) {
        self.push(FileIssue {
            file_path: file_path.into(),
            kind: FileIssueKind::ImportError,
            message: message.into(),
            source_id: None,
            recording_id: None,
            frame_id: None,
            field_name: None,
            lofty_value: None,
            corrected_value: None,
            backup_path: None,
        });
    }

    pub fn push_playback_error(&self, file_path: impl Into<String>, message: impl Into<String>) {
        self.push(FileIssue {
            file_path: file_path.into(),
            kind: FileIssueKind::PlaybackError,
            message: message.into(),
            source_id: None,
            recording_id: None,
            frame_id: None,
            field_name: None,
            lofty_value: None,
            corrected_value: None,
            backup_path: None,
        });
    }

    pub fn push_duplicate_frame(
        &self,
        file_path: impl Into<String>,
        frame_id: impl Into<String>,
        field_name: impl Into<String>,
        lofty_value: impl Into<String>,
        corrected_value: impl Into<String>,
    ) {
        let file_path = file_path.into();
        let frame_id = frame_id.into();
        let field_name = field_name.into();
        let lofty_value = lofty_value.into();
        let corrected_value = corrected_value.into();
        self.update(|issues| {
            // Dedup: don't add if we already have a DuplicateFrame issue for
            // the same file and frame ID.
            if has_duplicate_frame(issues, &file_path, &frame_id) {
                return false;
            }
            issues.push(FileIssue {
                file_path,
                kind: FileIssueKind::DuplicateFrame,
                message: format!(
                    "ID3v2 {field_name} (frame {frame_id}) has conflicting values: \
                     Lofty picked {lofty_value:?}, raw first-value is {corrected_value:?}"
                ),
                source_id: None,
                recording_id: None,
                frame_id: Some(frame_id),
                field_name: Some(field_name),
                lofty_value: Some(lofty_value),
                corrected_value: Some(corrected_value),
                backup_path: None,
            });
            true
        });
    }

    /// Report that the header-declared duration disagreed with the duration measured from the
    /// file's packets; the measured value has been stored.
    pub fn push_duration_mismatch(
        &self,
        file_path: impl Into<String>,
        header_ms: u64,
        measured_ms: u64,
    ) {
        self.push(FileIssue {
            file_path: file_path.into(),
            kind: FileIssueKind::DurationMismatch,
            message: format!(
                "File header claims a duration of {header_ms} ms, but the audio is \
                     {measured_ms} ms long; using {measured_ms} ms."
            ),
            source_id: None,
            recording_id: None,
            frame_id: None,
            field_name: None,
            lofty_value: None,
            corrected_value: None,
            backup_path: None,
        });
    }

    pub fn len(&self) -> usize {
        self.issues.lock().map(|issues| issues.len()).unwrap_or(0)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn all(&self) -> Vec<FileIssue> {
        self.issues
            .lock()
            .map(|issues| issues.clone())
            .unwrap_or_default()
    }

    /// Report that a source file has two or more raw tag entries with the same
    /// frame ID but different values (e.g., two consecutive ID3v2 tags that
    /// disagree).  Values should be the distinct raw values found, in file order.
    pub fn push_duplicate_raw_tag(
        &self,
        file_path: impl Into<String>,
        frame_id: impl Into<String>,
        field_name: impl Into<String>,
        values: Vec<String>,
    ) {
        let file_path = file_path.into();
        let frame_id = frame_id.into();
        let field_name = field_name.into();
        self.update(|issues| {
            // Dedup against existing DuplicateFrame issues for the same file+frame.
            if has_duplicate_frame(issues, &file_path, &frame_id) {
                return false;
            }
            let value_list = values
                .iter()
                .map(|v| format!("{v:?}"))
                .collect::<Vec<_>>()
                .join(", ");
            let (first, last) = (
                values.first().cloned().unwrap_or_default(),
                values.last().cloned().unwrap_or_default(),
            );
            issues.push(FileIssue {
                file_path,
                kind: FileIssueKind::DuplicateFrame,
                message: format!(
                    "ID3v2 {field_name} (frame {frame_id}) appears {n} times with different values: {value_list}",
                    n = values.len(),
                ),
                source_id: None,
                recording_id: None,
                frame_id: Some(frame_id),
                field_name: Some(field_name),
                lofty_value: Some(last),
                corrected_value: Some(first),
                backup_path: None,
            });
            true
        });
    }

    /// Remove issues that don't satisfy the predicate.
    pub fn retain<F>(&self, f: F)
    where
        F: FnMut(&FileIssue) -> bool,
    {
        self.update(|issues| {
            let before = issues.len();
            issues.retain(f);
            issues.len() != before
        });
    }

    /// Report that a `.thmp5bak` backup file exists from a previous tag edit.
    pub fn push_backup_exists(
        &self,
        file_path: impl Into<String>,
        backup_path: impl Into<String>,
        source_id: impl Into<String>,
    ) {
        self.push(FileIssue {
            file_path: file_path.into(),
            kind: FileIssueKind::BackupFileExists,
            message: "Backup file from tag edit exists — delete it to clean up.".into(),
            source_id: Some(source_id.into()),
            recording_id: None,
            frame_id: None,
            field_name: None,
            lofty_value: None,
            corrected_value: None,
            backup_path: Some(backup_path.into()),
        });
    }

    /// Remove all `DuplicateFrame` issues for `file_path`.
    ///
    /// Used after a successful tag merge: the file now carries a single tag,
    /// so any duplicate-frame conflicts it once had are gone regardless of
    /// whether a follow-up re-scan succeeds.
    pub fn clear_duplicate_frames(&self, file_path: &str) {
        self.retain(|issue| {
            !(issue.kind == FileIssueKind::DuplicateFrame && issue.file_path == file_path)
        });
    }

    fn push(&self, issue: FileIssue) {
        self.update(|issues| {
            issues.push(issue);
            true
        });
    }
}

fn has_duplicate_frame(issues: &[FileIssue], file_path: &str, frame_id: &str) -> bool {
    issues.iter().any(|i| {
        i.file_path == file_path
            && i.kind == FileIssueKind::DuplicateFrame
            && i.frame_id.as_deref() == Some(frame_id)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sorted_paths(files: &[(&str, Option<f64>)]) -> Vec<String> {
        let log = FileIssueLog::default();
        files
            .iter()
            .for_each(|(path, _)| log.push_import_error(*path, "bad"));
        let ratings: std::collections::HashMap<&str, Option<f64>> = files.iter().copied().collect();
        sorted_by_rating_desc(log.all(), |path| ratings[path])
            .into_iter()
            .map(|issue| issue.file_path)
            .collect()
    }

    fn issue(kind: FileIssueKind, path: &str) -> FileIssue {
        FileIssue::for_source(kind, path.into(), "id".into(), None, "msg".into())
    }

    /// Runs `f` on a fresh log seeded by `seed`, returning whether `f` marked the signal.
    fn marks(seed: impl FnOnce(&FileIssueLog), f: impl FnOnce(&FileIssueLog)) -> bool {
        let changed = FileIssuesChanged::default();
        let log = FileIssueLog::new(changed.clone());
        seed(&log);
        let marks = changed.subscribe();
        f(&log);
        marks.has_changed().unwrap()
    }

    #[test]
    fn every_change_to_the_log_marks_the_signal() {
        let none = |_: &FileIssueLog| {};
        assert!(marks(none, |log| log.push_import_error("/a", "bad")));
        assert!(marks(none, |log| log.push_playback_error("/a", "bad")));
        assert!(marks(none, |log| log.push_duration_mismatch("/a", 1, 2)));
        assert!(marks(none, |log| log.push_backup_exists("/a", "/a.bak", "s")));
        assert!(marks(none, |log| log
            .push_duplicate_frame("/a", "TIT2", "title", "x", "y")));
        assert!(marks(none, |log| log.push_duplicate_raw_tag(
            "/a",
            "TIT2",
            "title",
            vec!["x".into(), "y".into()]
        )));
        let seeded = |log: &FileIssueLog| log.push_duplicate_frame("/a", "TIT2", "title", "x", "y");
        assert!(marks(seeded, |log| log.retain(|_| false)));
        assert!(marks(seeded, |log| log.clear_duplicate_frames("/a")));
    }

    #[test]
    fn operations_that_change_nothing_do_not_mark_the_signal() {
        let seeded = |log: &FileIssueLog| log.push_duplicate_frame("/a", "TIT2", "title", "x", "y");
        assert!(!marks(seeded, |log| log
            .push_duplicate_frame("/a", "TIT2", "title", "x", "y")));
        assert!(!marks(seeded, |log| log.push_duplicate_raw_tag(
            "/a",
            "TIT2",
            "title",
            vec!["x".into(), "y".into()]
        )));
        assert!(!marks(seeded, |log| log.retain(|_| true)));
        assert!(!marks(seeded, |log| log.clear_duplicate_frames("/other")));
    }

    #[test]
    fn suppress_for_missing_drops_detected_issues_but_keeps_notes_and_missing_file() {
        let missing: HashSet<&str> = ["/gone.mp3"].into();
        let issues = vec![
            issue(FileIssueKind::CorruptAudio, "/gone.mp3"),
            issue(FileIssueKind::DuplicateFrame, "/gone.mp3"),
            issue(FileIssueKind::Manual, "/gone.mp3"),
            issue(FileIssueKind::MissingFile, "/gone.mp3"),
            issue(FileIssueKind::CorruptAudio, "/here.mp3"),
        ];

        let kept: Vec<(FileIssueKind, String)> = suppress_for_missing(issues, &missing)
            .map(|i| (i.kind, i.file_path))
            .collect();

        assert_eq!(
            kept,
            vec![
                (FileIssueKind::Manual, "/gone.mp3".to_string()),
                (FileIssueKind::MissingFile, "/gone.mp3".to_string()),
                (FileIssueKind::CorruptAudio, "/here.mp3".to_string()),
            ]
        );
    }

    #[test]
    fn test_sorted_by_rating_puts_best_rated_files_first() {
        let sorted = sorted_paths(&[
            ("/low", Some(1.5)),
            ("/high", Some(4.5)),
            ("/mid", Some(3.5)),
        ]);
        assert_eq!(sorted, ["/high", "/mid", "/low"]);
    }

    #[test]
    fn test_sorted_by_rating_treats_unrated_files_as_three_stars() {
        let sorted = sorted_paths(&[("/two", Some(2.0)), ("/none", None), ("/four", Some(4.0))]);
        assert_eq!(sorted, ["/four", "/none", "/two"]);
    }

    #[test]
    fn test_sorted_by_rating_keeps_order_of_equal_ratings() {
        let sorted = sorted_paths(&[("/b", Some(3.0)), ("/none", None), ("/a", Some(3.0))]);
        assert_eq!(sorted, ["/b", "/none", "/a"]);
    }

    #[test]
    fn test_push_duplicate_frame_adds_issue() {
        let log = FileIssueLog::default();
        log.push_duplicate_frame("/path/a.mp3", "TIT2", "title", "Lofty Title", "First Title");
        let issues = log.all();
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].file_path, "/path/a.mp3");
        assert_eq!(issues[0].kind, FileIssueKind::DuplicateFrame);
        assert_eq!(issues[0].frame_id.as_deref(), Some("TIT2"));
        assert_eq!(issues[0].lofty_value.as_deref(), Some("Lofty Title"));
        assert_eq!(issues[0].corrected_value.as_deref(), Some("First Title"));
    }

    #[test]
    fn test_push_duplicate_frame_dedup_same_file_same_frame() {
        let log = FileIssueLog::default();
        log.push_duplicate_frame("/path/a.mp3", "TIT2", "title", "Lofty Title", "First Title");
        log.push_duplicate_frame("/path/a.mp3", "TIT2", "title", "Lofty Title", "First Title");
        let issues = log.all();
        // Pushing the same duplicate frame for the same file should not
        // create a second entry. (Requires dedup support in push_duplicate_frame.)
        assert_eq!(
            issues.len(),
            1,
            "pushing the same duplicate frame twice should result in one entry"
        );
    }

    #[test]
    fn test_push_duplicate_frame_different_frames_same_file() {
        let log = FileIssueLog::default();
        log.push_duplicate_frame("/path/a.mp3", "TIT2", "title", "Lofty Title", "First Title");
        log.push_duplicate_frame(
            "/path/a.mp3",
            "TPE1",
            "artist",
            "Lofty Artist",
            "First Artist",
        );
        let issues = log.all();
        assert_eq!(issues.len(), 2);
    }

    #[test]
    fn test_retain_removes_issues_by_predicate() {
        let log = FileIssueLog::default();
        log.push_duplicate_frame("/path/a.mp3", "TIT2", "title", "A", "B");
        log.push_duplicate_frame("/path/b.mp3", "TIT2", "title", "C", "D");
        log.retain(|issue| issue.file_path != "/path/a.mp3");
        let issues = log.all();
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].file_path, "/path/b.mp3");
    }

    #[test]
    fn test_retain_clears_all_duplicate_frame_issues_for_a_file() {
        let log = FileIssueLog::default();
        log.push_duplicate_frame("/path/a.mp3", "TIT2", "title", "A", "B");
        log.push_duplicate_frame("/path/a.mp3", "TPE1", "artist", "C", "D");
        log.push_duplicate_frame("/path/b.mp3", "TIT2", "title", "E", "F");

        // Simulate clearing all DuplicateFrame issues for /path/a.mp3
        log.retain(|issue| {
            !(issue.kind == FileIssueKind::DuplicateFrame && issue.file_path == "/path/a.mp3")
        });

        let issues = log.all();
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].file_path, "/path/b.mp3");
    }

    #[test]
    fn test_push_backup_exists() {
        let log = FileIssueLog::default();
        log.push_backup_exists(
            "/path/song.mp3",
            "/path/song.mp3.20260522-140431.thmp5bak",
            "src-1",
        );
        let issues = log.all();
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].file_path, "/path/song.mp3");
        assert_eq!(issues[0].kind, FileIssueKind::BackupFileExists);
        assert_eq!(issues[0].source_id.as_deref(), Some("src-1"));
        assert_eq!(
            issues[0].backup_path.as_deref(),
            Some("/path/song.mp3.20260522-140431.thmp5bak")
        );
    }

    #[test]
    fn test_clear_duplicate_frames_removes_only_that_files_duplicates() {
        let log = FileIssueLog::default();
        log.push_duplicate_frame("/path/a.mp3", "TIT2", "title", "A", "B");
        log.push_duplicate_frame("/path/a.mp3", "TPE1", "artist", "C", "D");
        log.push_duplicate_frame("/path/b.mp3", "TIT2", "title", "E", "F");
        log.push_backup_exists("/path/a.mp3", "/path/a.mp3.1.thmp5bak", "src-a");

        log.clear_duplicate_frames("/path/a.mp3");

        let issues = log.all();
        // a.mp3's duplicate-frame issues are gone, but its backup issue remains,
        // and b.mp3's duplicate-frame issue is untouched.
        assert_eq!(issues.len(), 2);
        assert!(issues.iter().any(|i| {
            i.kind == FileIssueKind::BackupFileExists && i.file_path == "/path/a.mp3"
        }));
        assert!(issues
            .iter()
            .any(|i| { i.kind == FileIssueKind::DuplicateFrame && i.file_path == "/path/b.mp3" }));
    }

    #[test]
    fn test_push_backup_exists_dedup() {
        let log = FileIssueLog::default();
        log.push_backup_exists(
            "/path/song.mp3",
            "/path/song.mp3.20260522-140431.thmp5bak",
            "src-1",
        );
        log.push_backup_exists(
            "/path/song.mp3",
            "/path/song.mp3.20260522-140431.thmp5bak",
            "src-1",
        );
        let issues = log.all();
        // push_backup_exists uses the base push method, no dedup — caller
        // (rescan_source) clears previous issues for the file before pushing.
        assert_eq!(issues.len(), 2);
    }
}
