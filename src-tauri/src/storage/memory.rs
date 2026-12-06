use crate::db::DbPool;
use crate::file_issues::FileIssue;
use crate::library::scanner::frame_id_to_field_name;
use crate::models::{
    ArtistDetail, ArtistReleaseGroup, ArtistRow, GuestAppearanceReleaseGroup, GuestAppearanceTrack,
    LibrarySummary, MediumDetail, MissingTrackDetail, RecordingArtistInfo, RecordingDetail,
    RecordingRow, ReleaseCompleteness, ReleaseDetail, ReleaseGroupDetail, ReleaseGroupRow,
    ReleaseInfo, RelinkCandidate, SmartPlaylistResult, SourceDetail, SourceRow, SourceTagInfo,
    TrackDetail,
};
use crate::query::{CmpOp, Expr, LastPlayedDir, LimitUnit, Predicate, StrOp, TimeUnit};
use anyhow::{Context, Result};
use nonempty::NonEmpty;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Source of catalog generation numbers; every built catalog takes the next one.
static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);

// ── Internal data structures ──────────────────────────────────────────────────

/// A local-file source and its path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalSource {
    pub id: String,
    pub file_path: String,
}

#[derive(Clone)]
struct RawSource {
    id: String,
    source_type: String,
    file_path: Option<String>,
    format: Option<String>,
    duration_ms: Option<i64>,
    file_hash: Option<String>,
    fingerprint: Option<String>,
    replay_gain_track_db: Option<f64>,
    replay_gain_track_peak: Option<f64>,
    tags: Vec<(String, String)>,
    rating: Option<i64>,
    play_count: i64,
    last_played: Option<String>,
}

impl RawSource {
    fn rating(&self) -> Option<f64> {
        self.rating.map(|r| r as f64)
    }
}

struct MemArtist {
    id: String,
    name: String,
    sort_name: String,
}

struct MemReleaseGroup {
    id: String,
    title: String,
    artist_id: Option<String>,
    artist_credit_name: Option<String>,
    release_date: Option<String>,
}

struct MemRecording {
    id: String,
    mbid: Option<String>,
    title: String,
    duration_ms: Option<i64>,
    genre: Option<String>,
    bpm: Option<f64>,
    comment: Option<String>,
    sources: Vec<RawSource>,
    // Artist info (index 0 = primary, 1.. = guests)
    primary_artist_id: Option<String>,
    artist_credit_name: Option<String>,
    artist_ids: Vec<String>,
    all_artist_names: Vec<String>,
    // Release info
    release_group_assocs: Vec<MemReleaseGroupAssoc>,
    tags: Vec<String>,
}

struct MemReleaseGroupAssoc {
    rg_id: String,
    track_position: Option<i64>,
    disc_position: Option<i64>,
    release_year: Option<String>,
}

impl MemRecording {
    /// Average of all source ratings for this recording.
    fn avg_rating(&self) -> Option<f64> {
        avg_f64(self.sources.iter().filter_map(|s| s.rating()))
    }

    fn total_play_count(&self) -> i64 {
        self.sources.iter().map(|s| s.play_count).sum()
    }

    fn last_played(&self) -> Option<&str> {
        self.sources
            .iter()
            .filter_map(|s| s.last_played.as_deref())
            .max()
    }

    fn assoc_for_rg(&self, rg_id: &str) -> Option<&MemReleaseGroupAssoc> {
        self.release_group_assocs.iter().find(|a| a.rg_id == rg_id)
    }
}

// ── Hierarchical rating helpers ───────────────────────────────────────────────

fn avg_f64(values: impl Iterator<Item = f64>) -> Option<f64> {
    let (sum, count) = values.fold((0.0f64, 0usize), |(s, c), v| (s + v, c + 1));
    if count == 0 {
        None
    } else {
        Some(sum / count as f64)
    }
}

/// Release rating: average of all track ratings, all tracks equally weighted.
/// In our model a track has exactly one recording, so this is the average of
/// all recording avg_ratings in the release.
fn release_avg_rating<'a>(recs: impl Iterator<Item = &'a MemRecording>) -> Option<f64> {
    avg_f64(recs.filter_map(|r| r.avg_rating()))
}

/// Release group rating: average of its release ratings.
/// We model one release per RG, so this delegates to release_avg_rating.
fn rg_avg_rating(rg_indices: &[usize], all: &[MemRecording]) -> Option<f64> {
    release_avg_rating(rg_indices.iter().map(|&i| &all[i]))
}

/// Predicted rating for a recording: collects the average rating of every artist
/// and the average rating of every album the recording appears on, filters out
/// null values, and returns the mean. Returns None if all inputs are null.
fn compute_predicted_rating(
    artist_avg_ratings: &[Option<f64>],
    album_avg_ratings: &[Option<f64>],
) -> Option<f64> {
    let values: Vec<f64> = artist_avg_ratings
        .iter()
        .chain(album_avg_ratings.iter())
        .filter_map(|&r| r)
        .collect();
    if values.is_empty() {
        None
    } else {
        Some(values.iter().sum::<f64>() / values.len() as f64)
    }
}

// ── Public catalog struct ─────────────────────────────────────────────────────

pub struct MemoryCatalog {
    /// Identifies this build of the catalog; every load gets a fresh, larger value.
    generation: u64,
    recordings: Vec<MemRecording>,
    recordings_by_id: HashMap<String, usize>,
    /// Source ID -> index into `recordings` of the recording that groups it.
    recording_index_by_source: HashMap<String, usize>,
    artists: Vec<MemArtist>,
    artists_by_id: HashMap<String, usize>,
    release_groups: Vec<MemReleaseGroup>,
    rgs_by_id: HashMap<String, usize>,
    recordings_by_rg: HashMap<String, Vec<usize>>,
    recordings_by_artist: HashMap<String, Vec<usize>>,
    artist_rg_ids: HashMap<String, HashSet<String>>,
    rg_disc_totals: HashMap<String, i64>,
    playlists: HashMap<String, HashSet<String>>,
    source_count: i64,
    /// File issues derived from source metadata (e.g. duplicate tag frames).
    file_issues: Vec<FileIssue>,
}

impl MemoryCatalog {
    /// Generation number of this catalog build; changes on every reload.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Returns the artist's name and sorted list of local-file source paths for all
    /// recordings associated with the given artist ID.
    pub fn source_paths_for_artist(&self, artist_id: &str) -> (Option<String>, Vec<String>) {
        let name = self
            .artists_by_id
            .get(artist_id)
            .map(|&i| self.artists[i].name.clone());
        let mut paths: Vec<String> = Vec::new();
        if let Some(rec_indices) = self.recordings_by_artist.get(artist_id) {
            for &idx in rec_indices {
                for src in &self.recordings[idx].sources {
                    if src.source_type == "local_file" {
                        if let Some(p) = &src.file_path {
                            if !paths.contains(p) {
                                paths.push(p.clone());
                            }
                        }
                    }
                }
            }
        }
        paths.sort();
        (name, paths)
    }

    pub fn source_paths_for_release_group(&self, rg_id: &str) -> Vec<String> {
        let mut paths: Vec<String> = Vec::new();
        if let Some(rec_indices) = self.recordings_by_rg.get(rg_id) {
            for &idx in rec_indices {
                for src in &self.recordings[idx].sources {
                    if src.source_type == "local_file" {
                        if let Some(p) = &src.file_path {
                            if !paths.contains(p) {
                                paths.push(p.clone());
                            }
                        }
                    }
                }
            }
        }
        paths.sort();
        paths
    }

    /// File issues derived from source-metadata analysis (e.g. duplicate
    /// ID3v2 tag frames) during the catalog rebuild.
    pub fn file_issues(&self) -> &[FileIssue] {
        &self.file_issues
    }

    /// The ID of the recording that groups the given source, if the source is
    /// in the catalog.
    pub fn recording_id_for_source(&self, source_id: &str) -> Option<String> {
        self.recording_index_by_source
            .get(source_id)
            .map(|&idx| self.recordings[idx].id.clone())
    }

    /// The other local sources grouped into the same recording as `source_id` (same MBID, file
    /// hash or fingerprint), ordered by path. Empty if the source is not in the catalog.
    /// Existence of the files is not checked here.
    pub fn other_local_sources_of_recording(&self, source_id: &str) -> Vec<LocalSource> {
        let mut sources: Vec<LocalSource> = self
            .recording_index_by_source
            .get(source_id)
            .map(|&idx| &self.recordings[idx].sources)
            .into_iter()
            .flatten()
            .filter(|s| s.source_type == "local_file" && s.id != source_id)
            .filter_map(|s| {
                s.file_path.as_ref().map(|path| LocalSource {
                    id: s.id.clone(),
                    file_path: path.clone(),
                })
            })
            .collect();
        sources.sort_by(|a, b| a.file_path.cmp(&b.file_path));
        sources
    }

    /// Local sources a missing source could be relinked onto, best matches first, at most
    /// `limit`. The dead source itself is excluded. Existence of the files is not checked here.
    ///
    /// With a non-blank `query`, every whitespace-separated term must appear (case-insensitively)
    /// in the title, artist, album or path. Otherwise the dead source's own title is used, so
    /// that likely replacements show first. Sources in the dead source's own recording always
    /// come first, then those that also match its artist.
    pub fn relink_candidates(
        &self,
        dead_source_id: &str,
        query: Option<&str>,
        limit: usize,
    ) -> Vec<RelinkCandidate> {
        let dead_rec = self
            .recording_index_by_source
            .get(dead_source_id)
            .map(|&idx| &self.recordings[idx]);
        let query_terms: Vec<String> = query
            .map(|q| q.split_whitespace().map(str::to_lowercase).collect())
            .unwrap_or_default();
        let default_title = dead_rec.map(|r| r.title.to_lowercase());
        let default_artist =
            dead_rec.and_then(|r| r.artist_credit_name.as_ref().map(|a| a.to_lowercase()));

        let mut scored: Vec<(u8, RelinkCandidate)> = self
            .recordings
            .iter()
            .flat_map(|rec| {
                rec.sources
                    .iter()
                    .filter(|s| s.source_type == "local_file" && s.id != dead_source_id)
                    .filter_map(move |s| s.file_path.as_ref().map(|path| (rec, s, path)))
            })
            .filter_map(|(rec, source, path)| {
                let album = rec
                    .release_group_assocs
                    .first()
                    .and_then(|a| self.rgs_by_id.get(&a.rg_id))
                    .map(|&idx| self.release_groups[idx].title.clone());
                let haystack = format!(
                    "{}\n{}\n{}\n{}",
                    rec.title,
                    rec.artist_credit_name.as_deref().unwrap_or_default(),
                    album.as_deref().unwrap_or_default(),
                    path
                )
                .to_lowercase();
                let same_recording = dead_rec.is_some_and(|d| d.id == rec.id);
                let matches = if query_terms.is_empty() {
                    default_title
                        .as_ref()
                        .is_some_and(|t| !t.is_empty() && haystack.contains(t.as_str()))
                } else {
                    query_terms.iter().all(|t| haystack.contains(t.as_str()))
                };
                if !matches && !(same_recording && query_terms.is_empty()) {
                    return None;
                }
                let artist_matches = default_artist.as_ref().is_some_and(|a| {
                    rec.artist_credit_name
                        .as_deref()
                        .is_some_and(|c| c.to_lowercase() == *a)
                });
                let rank = match (same_recording, artist_matches) {
                    (true, _) => 0,
                    (false, true) => 1,
                    (false, false) => 2,
                };
                Some((
                    rank,
                    RelinkCandidate {
                        source_id: source.id.clone(),
                        file_path: path.clone(),
                        recording_id: rec.id.clone(),
                        title: rec.title.clone(),
                        artist: rec.artist_credit_name.clone(),
                        album,
                        duration_ms: source.duration_ms,
                        rating: source.rating(),
                        same_recording,
                    },
                ))
            })
            .collect();
        scored.sort_by_key(|(rank, _)| *rank);
        scored
            .into_iter()
            .take(limit)
            .map(|(_, candidate)| candidate)
            .collect()
    }

    /// A lookup from file path to the rating of the recording that groups the
    /// file, falling back to its predicted rating. It gives `None` if the file
    /// isn't in the catalog or nothing about it has been rated. The path index
    /// it builds lives only as long as the lookup, so create one per use.
    pub fn effective_rating_lookup(&self) -> impl Fn(&str) -> Option<f64> + '_ {
        let recording_by_path: HashMap<&str, &MemRecording> = self
            .recordings
            .iter()
            .flat_map(|rec| {
                rec.sources
                    .iter()
                    .filter_map(move |s| s.file_path.as_deref().map(|path| (path, rec)))
            })
            .collect();
        move |file_path| {
            let rec = recording_by_path.get(file_path)?;
            rec.avg_rating().or_else(|| self.predicted_rating(rec))
        }
    }

    /// See [`compute_predicted_rating`].
    fn predicted_rating(&self, rec: &MemRecording) -> Option<f64> {
        let artist_ratings: Vec<Option<f64>> = rec
            .artist_ids
            .iter()
            .map(|aid| {
                self.recordings_by_artist.get(aid).and_then(|indices| {
                    avg_f64(
                        indices
                            .iter()
                            .filter_map(|&i| self.recordings[i].avg_rating()),
                    )
                })
            })
            .collect();
        let album_ratings: Vec<Option<f64>> = rec
            .release_group_assocs
            .iter()
            .map(|assoc| {
                self.recordings_by_rg
                    .get(&assoc.rg_id)
                    .and_then(|indices| rg_avg_rating(indices, &self.recordings))
            })
            .collect();
        compute_predicted_rating(&artist_ratings, &album_ratings)
    }

    fn summary(&self) -> LibrarySummary {
        LibrarySummary {
            recording_count: self.recordings.len() as i64,
            artist_count: self.artists.len() as i64,
            release_group_count: self.release_groups.len() as i64,
            source_count: self.source_count,
        }
    }

    pub fn stats(&self) -> super::CatalogStats {
        super::CatalogStats {
            summary: self.summary(),
            playlists: self.playlists.len(),
            file_issues: self.file_issues.len(),
        }
    }

    pub async fn load_from_db(db: &DbPool) -> Result<Self> {
        let mut conn = db.acquire("memory_catalog.load").await?;

        // ── Load source rows ──────────────────────────────────────────────────
        let source_rows = sqlx::query!(
            r#"SELECT id AS "id!", source_type, file_path, format, duration_ms,
                    file_hash, fingerprint,
                    replay_gain_track_db, replay_gain_track_peak, raw_tags_json
             FROM source"#
        )
        .fetch_all(&mut *conn)
        .await
        .context("Failed to load source rows for the in-memory catalog")?;
        let source_count = source_rows.len() as i64;

        // ── Load user data ────────────────────────────────────────────────────
        let source_ratings: HashMap<String, i64> =
            sqlx::query!(r#"SELECT source_id AS "source_id!", stars FROM source_rating"#)
                .fetch_all(&mut *conn)
                .await
                .context("Failed to load source ratings for the in-memory catalog")?
                .into_iter()
                .map(|r| (r.source_id, r.stars))
                .collect();

        let source_play_data: HashMap<String, (i64, String)> = sqlx::query!(
            r#"SELECT source_id AS "source_id!", COUNT(*) AS "play_count!: i64", MAX(played_at) AS "last_played!"
             FROM play_history GROUP BY source_id"#
        )
        .fetch_all(&mut *conn)
        .await
        .context("Failed to load play history for the in-memory catalog")?
        .into_iter()
        .map(|r| (r.source_id, (r.play_count, r.last_played)))
        .collect();

        // Playlists now reference source_id directly (no recording_id).
        let mut playlists: HashMap<String, HashSet<String>> = HashMap::new();
        for r in sqlx::query!(
            "SELECT p.name, pt.source_id
             FROM playlist p JOIN playlist_track pt ON pt.playlist_id = p.id"
        )
        .fetch_all(&mut *conn)
        .await
        .context("Failed to load playlist membership for the in-memory catalog")?
        {
            playlists.entry(r.name).or_default().insert(r.source_id);
        }

        drop(conn);

        // ── Build RawSource vector from rows ──────────────────────────────────
        let mut all_sources: Vec<RawSource> = Vec::with_capacity(source_rows.len());
        let mut all_issues: Vec<FileIssue> = Vec::new();
        for row in source_rows {
            let raw_tags: Vec<(String, String)> = row
                .raw_tags_json
                .as_deref()
                .and_then(|j| serde_json::from_str(j).ok())
                .unwrap_or_default();
            let source_id = row.id;
            let file_path = row.file_path;

            // Deduplicate raw tags that appear multiple times (consecutive ID3v2
            // tags), so that downstream logic sees a single coherent value.
            let (tags, dedup_issues) = file_path
                .as_deref()
                .map(|fp| deduplicate_raw_tags(fp, &source_id, &raw_tags))
                .unwrap_or_else(|| (raw_tags, Vec::new()));
            all_issues.extend(dedup_issues);

            let rating = source_ratings.get(&source_id).copied();
            let (play_count, last_played) = source_play_data
                .get(&source_id)
                .map(|(c, d)| (*c, Some(d.clone())))
                .unwrap_or((0, None));
            all_sources.push(RawSource {
                id: source_id,
                source_type: row.source_type,
                file_path,
                format: row.format,
                duration_ms: row.duration_ms,
                file_hash: row.file_hash,
                fingerprint: row.fingerprint,
                replay_gain_track_db: row.replay_gain_track_db,
                replay_gain_track_peak: row.replay_gain_track_peak,
                tags,
                rating,
                play_count,
                last_played,
            });
        }

        // ── Group sources into recordings (union-find) ───────────────────────
        // Phase 1 — MBID grouping: sources sharing a UFID:http://musicbrainz.org
        //   value are united (even if a single source erroneously asserts
        //   multiple MBIDs, the deduplicate_raw_tags step above has already
        //   collapsed them to one value and raised a FileIssue).
        // Phase 2 — file_hash grouping: sources with identical SHA-256 are
        //   always the same recording (byte-identical content).
        // Phase 3 — fingerprint grouping: Chromaprint-identical sources are
        //   united ONLY when they do not sit in different MBID components
        //   (e.g. pure silence on two different albums with different MBIDs
        //   must produce separate recordings).

        let mut parent: Vec<usize> = (0..all_sources.len()).collect();
        let mut rank: Vec<usize> = vec![0; all_sources.len()];

        // Phase 1: MBID
        {
            let mut mbid_map: HashMap<String, Vec<usize>> = HashMap::new();
            for (i, src) in all_sources.iter().enumerate() {
                for (key, value) in &src.tags {
                    if key == "UFID:http://musicbrainz.org" {
                        mbid_map.entry(value.clone()).or_default().push(i);
                    }
                }
            }
            for indices in mbid_map.values() {
                if indices.len() >= 2 {
                    let anchor = indices[0];
                    for &idx in &indices[1..] {
                        union_find(&mut parent, &mut rank, anchor, idx);
                    }
                }
            }
        }

        // Phase 2: file_hash
        {
            let mut hash_map: HashMap<&str, Vec<usize>> = HashMap::new();
            for (i, src) in all_sources.iter().enumerate() {
                if let Some(ref h) = src.file_hash {
                    if !h.is_empty() {
                        hash_map.entry(h.as_str()).or_default().push(i);
                    }
                }
            }
            for indices in hash_map.values() {
                if indices.len() >= 2 {
                    let anchor = indices[0];
                    for &idx in &indices[1..] {
                        union_find(&mut parent, &mut rank, anchor, idx);
                    }
                }
            }
        }

        // Phase 3: fingerprint (with MBID conflict detection)
        {
            // Compute per-component MBIDs after Phase 1+2.
            let mut comp_mbids: HashMap<usize, HashSet<String>> = HashMap::new();
            for (i, src) in all_sources.iter().enumerate() {
                let root = union_find_find(&mut parent, i);
                for (key, value) in &src.tags {
                    if key == "UFID:http://musicbrainz.org" {
                        comp_mbids.entry(root).or_default().insert(value.clone());
                    }
                }
            }

            let mut fp_map: HashMap<&str, Vec<usize>> = HashMap::new();
            for (i, src) in all_sources.iter().enumerate() {
                if let Some(ref fp) = src.fingerprint {
                    if !fp.is_empty() {
                        fp_map.entry(fp.as_str()).or_default().push(i);
                    }
                }
            }

            for indices in fp_map.values() {
                if indices.len() < 2 {
                    continue;
                }

                // Collect distinct roots in this fingerprint group.
                let roots: HashSet<usize> = indices
                    .iter()
                    .map(|&i| union_find_find(&mut parent, i))
                    .collect();
                if roots.len() < 2 {
                    continue;
                }

                // Check MBID conflict: how many roots carry a non-empty MBID set?
                let mbid_roots: Vec<&usize> = roots
                    .iter()
                    .filter(|r| comp_mbids.get(r).map(|s| !s.is_empty()).unwrap_or(false))
                    .collect();

                let ok_to_union = if mbid_roots.is_empty() {
                    // No MBID-bearing roots → safe.
                    true
                } else {
                    // One or more MBID-bearing roots; check they agree.
                    let all_mbids: HashSet<&str> = mbid_roots
                        .iter()
                        .flat_map(|r| comp_mbids.get(r).unwrap().iter().map(|s| s.as_str()))
                        .collect();
                    all_mbids.len() <= 1
                };

                if ok_to_union {
                    // Find the first source that belongs to a non-root, then
                    // union two arbitrary elements to merge the components.
                    let anchor_root = roots.iter().next().copied().unwrap();
                    for other_root in roots.iter().copied() {
                        if other_root == anchor_root {
                            continue;
                        }
                        let anchor_idx = *indices
                            .iter()
                            .find(|&&i| union_find_find(&mut parent, i) == anchor_root)
                            .unwrap();
                        let other_idx = *indices
                            .iter()
                            .find(|&&i| union_find_find(&mut parent, i) == other_root)
                            .unwrap();
                        union_find(&mut parent, &mut rank, anchor_idx, other_idx);
                    }
                }
                // else: conflicting MBIDs → keep separate recordings.
            }
        }

        // ── Build groups from union-find ─────────────────────────────────────
        let mut groups: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
        for i in 0..all_sources.len() {
            groups
                .entry(union_find_find(&mut parent, i))
                .or_default()
                .push(i);
        }

        // ── Build MemRecording, MemArtist, MemReleaseGroup ───────────────────
        let mut artist_map: HashMap<String, MemArtist> = HashMap::new();
        // rg_id -> (MemReleaseGroup, min release_date across recordings)
        let mut rg_map: HashMap<String, MemReleaseGroup> = HashMap::new();

        let mut recordings: Vec<MemRecording> = Vec::with_capacity(groups.len());

        for (_root, indices) in &groups {
            let mut sources: Vec<RawSource> =
                indices.iter().map(|&i| all_sources[i].clone()).collect();

            // Compute deterministic recording ID from group contents.
            let recording_id = compute_recording_id(&sources);

            // Derive common MBID (None when sources disagree or have none).
            let mbid = compute_common_mbid(&sources);

            // Derive tags from source comment tags instead of recording_tag table.
            let tags = derive_tags_from_comments(&sources);

            // Stable canonical source: smallest file_path among local_file sources.
            sources.sort_by(|a, b| a.file_path.cmp(&b.file_path));
            let canonical = sources
                .iter()
                .find(|s| s.source_type == "local_file")
                .or_else(|| sources.first());
            let canonical_tags: &[(String, String)] =
                canonical.map(|s| s.tags.as_slice()).unwrap_or(&[]);

            let title = tag_first(canonical_tags, "TIT2")
                .unwrap_or("(Unknown)")
                .to_string();
            let duration_ms = sources.iter().filter_map(|s| s.duration_ms).max();
            let genre = tag_first(canonical_tags, "TCON").map(str::to_string);
            let bpm = tag_first(canonical_tags, "TBPM").and_then(|s| s.parse::<f64>().ok());
            let comment = tag_first(canonical_tags, "COMM").map(str::to_string);

            let tpe1_name = tag_first(canonical_tags, "TPE1").map(str::to_string);
            let all_artist_names = extract_artist_names(canonical_tags);

            // primary_artist_name carries the credited-as name (TPE1) for
            // comparisons like release-group artist matching; fall back to
            // the first individual artist name if no TPE1 is present.
            let primary_artist_name = tpe1_name.or_else(|| all_artist_names.first().cloned());

            // Derive artist IDs (MBID when present, hash fallback)
            let primary_mbid = mbid_tag(canonical_tags, "TXXX:MusicBrainz Artist Id");
            let mut artist_ids: Vec<String> = Vec::new();
            for (i, name) in all_artist_names.iter().enumerate() {
                let id = if i == 0 {
                    primary_mbid
                        .map(str::to_string)
                        .unwrap_or_else(|| name_hash("artist", name))
                } else {
                    name_hash("artist", name)
                };
                artist_ids.push(id);
            }

            // Register artists
            let primary_sort = tag_first(canonical_tags, "TSOP").map(str::to_string);
            for (i, name) in all_artist_names.iter().enumerate() {
                let id = &artist_ids[i];
                artist_map.entry(id.clone()).or_insert_with(|| {
                    let sort_name = if i == 0 {
                        primary_sort
                            .clone()
                            .unwrap_or_else(|| derive_sort_name(name))
                    } else {
                        derive_sort_name(name)
                    };
                    MemArtist {
                        id: id.clone(),
                        name: name.clone(),
                        sort_name,
                    }
                });
            }

            let primary_artist_id = artist_ids.first().cloned();
            let artist_credit_name = primary_artist_name.clone();

            // Derive release groups from ALL sources, deduplicated by rg_id
            let mut release_group_assocs: Vec<MemReleaseGroupAssoc> = Vec::new();
            let mut seen_rg_ids = HashSet::new();
            for source in &sources {
                let album_title = tag_first(&source.tags, "TALB").map(str::to_string);
                let source_album_artist = tag_first(&source.tags, "TPE2")
                    .map(str::to_string)
                    .or_else(|| tag_first(&source.tags, "TPE1").map(str::to_string));
                if let (Some(album), Some(rg_artist)) = (&album_title, &source_album_artist) {
                    let rg_id = mbid_tag(&source.tags, "TXXX:MusicBrainz Release Group Id")
                        .map(str::to_string)
                        .unwrap_or_else(|| name_hash("rg", &format!("{}|{}", album, rg_artist)));

                    if seen_rg_ids.insert(rg_id.clone()) {
                        let track_pos = tag_first(&source.tags, "TRCK")
                            .map(parse_trck)
                            .and_then(|(pos, _)| pos);
                        let disc_pos = tag_first(&source.tags, "TPOS")
                            .and_then(|s| s.split('/').next())
                            .and_then(|s| s.trim_end_matches('\0').trim().parse::<i64>().ok());
                        let release_year = tag_first(&source.tags, "TDRC")
                            .or_else(|| tag_first(&source.tags, "TYER"))
                            .map(|s| s.chars().take(4).collect::<String>());

                        release_group_assocs.push(MemReleaseGroupAssoc {
                            rg_id: rg_id.clone(),
                            track_position: track_pos,
                            disc_position: disc_pos,
                            release_year: release_year.clone(),
                        });

                        // Register in rg_map
                        let rg_entry = rg_map.entry(rg_id.clone()).or_insert_with(|| {
                            let rg_artist_id = source_album_artist.as_ref().map(|n| {
                                if primary_artist_name.as_ref() == Some(n) {
                                    primary_artist_id
                                        .clone()
                                        .unwrap_or_else(|| name_hash("artist", n))
                                } else {
                                    primary_mbid
                                        .map(str::to_string)
                                        .unwrap_or_else(|| name_hash("artist", n))
                                }
                            });
                            MemReleaseGroup {
                                id: rg_id.clone(),
                                title: album_title.clone().unwrap_or_default(),
                                artist_id: rg_artist_id,
                                artist_credit_name: source_album_artist.clone(),
                                release_date: None,
                            }
                        });
                        // Update release_date with minimum (earliest)
                        if let Some(yr) = &release_year {
                            if !yr.is_empty() {
                                rg_entry.release_date = Some(match &rg_entry.release_date {
                                    Some(existing) => existing.min(yr).clone(),
                                    None => yr.clone(),
                                });
                            }
                        }
                    }
                }
            }

            recordings.push(MemRecording {
                id: recording_id,
                mbid,
                title,
                duration_ms,
                genre,
                bpm,
                comment,
                sources,
                primary_artist_id,
                artist_credit_name,
                artist_ids,
                all_artist_names,
                release_group_assocs,
                tags,
            });
        }

        // ── Build release groups list ─────────────────────────────────────────
        let mut release_groups: Vec<MemReleaseGroup> = rg_map.into_values().collect();

        // ── Build artists list ────────────────────────────────────────────────
        let mut artists: Vec<MemArtist> = artist_map.into_values().collect();
        artists.sort_by_key(|a| a.sort_name.to_lowercase());

        // ── Sort recordings by (artist sort_name, title) ──────────────────────
        // Build a temporary sort_name lookup
        let artist_sort_lookup: HashMap<String, String> = artists
            .iter()
            .map(|a| (a.id.clone(), a.sort_name.clone()))
            .collect();

        recordings.sort_by(|a, b| {
            let a_sort = a
                .primary_artist_id
                .as_ref()
                .and_then(|id| artist_sort_lookup.get(id))
                .map(|s| s.to_lowercase())
                .unwrap_or_default();
            let b_sort = b
                .primary_artist_id
                .as_ref()
                .and_then(|id| artist_sort_lookup.get(id))
                .map(|s| s.to_lowercase())
                .unwrap_or_default();
            a_sort
                .cmp(&b_sort)
                .then_with(|| a.title.to_lowercase().cmp(&b.title.to_lowercase()))
        });

        // Sort release groups by (artist sort_name, title)
        release_groups.sort_by(|a, b| {
            let a_sort = a
                .artist_id
                .as_ref()
                .and_then(|id| artist_sort_lookup.get(id))
                .map(|s| s.to_lowercase())
                .unwrap_or_default();
            let b_sort = b
                .artist_id
                .as_ref()
                .and_then(|id| artist_sort_lookup.get(id))
                .map(|s| s.to_lowercase())
                .unwrap_or_default();
            a_sort
                .cmp(&b_sort)
                .then_with(|| a.title.to_lowercase().cmp(&b.title.to_lowercase()))
        });

        // ── Build index maps ──────────────────────────────────────────────────
        let recordings_by_id: HashMap<String, usize> = recordings
            .iter()
            .enumerate()
            .map(|(i, r)| (r.id.clone(), i))
            .collect();

        let recording_index_by_source: HashMap<String, usize> = recordings
            .iter()
            .enumerate()
            .flat_map(|(i, r)| r.sources.iter().map(move |s| (s.id.clone(), i)))
            .collect();

        let artists_by_id: HashMap<String, usize> = artists
            .iter()
            .enumerate()
            .map(|(i, a)| (a.id.clone(), i))
            .collect();

        let rgs_by_id: HashMap<String, usize> = release_groups
            .iter()
            .enumerate()
            .map(|(i, rg)| (rg.id.clone(), i))
            .collect();

        let mut recordings_by_rg: HashMap<String, Vec<usize>> = HashMap::new();
        let mut recordings_by_artist: HashMap<String, Vec<usize>> = HashMap::new();
        let mut artist_rg_ids: HashMap<String, HashSet<String>> = HashMap::new();
        let mut rg_disc_totals: HashMap<String, i64> = HashMap::new();

        for (i, rec) in recordings.iter().enumerate() {
            // recordings_by_rg, rg_disc_totals, artist_rg_ids
            for assoc in &rec.release_group_assocs {
                recordings_by_rg
                    .entry(assoc.rg_id.clone())
                    .or_default()
                    .push(i);
                let disc = assoc.disc_position.unwrap_or(1);
                let cur = rg_disc_totals.entry(assoc.rg_id.clone()).or_insert(0);
                if disc > *cur {
                    *cur = disc;
                }
                for aid in &rec.artist_ids {
                    artist_rg_ids
                        .entry(aid.clone())
                        .or_default()
                        .insert(assoc.rg_id.clone());
                }
            }
            // recordings_by_artist
            for aid in &rec.artist_ids {
                recordings_by_artist.entry(aid.clone()).or_default().push(i);
            }
        }

        Ok(MemoryCatalog {
            generation: NEXT_GENERATION.fetch_add(1, Ordering::Relaxed),
            recordings,
            recordings_by_id,
            recording_index_by_source,
            artists,
            artists_by_id,
            release_groups,
            rgs_by_id,
            recordings_by_rg,
            recordings_by_artist,
            artist_rg_ids,
            rg_disc_totals,
            playlists,
            source_count,
            file_issues: all_issues,
        })
    }
}

// ── Tag helpers ───────────────────────────────────────────────────────────────

fn tag_first<'a>(tags: &'a [(String, String)], key: &str) -> Option<&'a str> {
    tags.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
}

/// Like `tag_first`, but returns `None` for absent or empty values.
/// Used for MusicBrainz ID tags where an empty string must not be treated as a
/// valid identifier (otherwise all untagged sources collapse into one entity).
fn mbid_tag<'a>(tags: &'a [(String, String)], key: &str) -> Option<&'a str> {
    tag_first(tags, key).filter(|v| !v.is_empty())
}

/// Extract individual artist names from canonical tags.
///
/// Prefers [`TXXX:ARTISTS`] when available.  Null bytes separate individual
/// artists in raw ID3v2 tags; the Lofty path joins them with `"; "`.  When a
/// NUL byte is present we split on NUL only (so semicolons inside an artist
/// name are preserved); otherwise split on `';'`.  Falls back to [`TPE1`] when
/// `TXXX:ARTISTS` is absent.
pub(crate) fn extract_artist_names(tags: &[(String, String)]) -> Vec<String> {
    let tpe1_name = tag_first(tags, "TPE1");
    let mut all = Vec::new();
    if let Some(extra) = tag_first(tags, "TXXX:ARTISTS") {
        let sep = if extra.contains('\0') { '\0' } else { ';' };
        for part in extra.split(sep) {
            let t = part.trim();
            if !t.is_empty() {
                all.push(t.to_string());
            }
        }
    } else if let Some(n) = tpe1_name {
        all.push(n.to_string());
    }
    all
}

/// Parse "N" or "N/M" track string; returns (position, total).
fn parse_trck(s: &str) -> (Option<i64>, Option<i64>) {
    // Some taggers write a trailing NUL byte (e.g. "2/50\0").
    let s = s.trim_end_matches('\0');
    let mut parts = s.splitn(2, '/');
    let pos = parts.next().and_then(|p| p.trim().parse::<i64>().ok());
    let total = parts.next().and_then(|p| p.trim().parse::<i64>().ok());
    (pos, total)
}

fn parse_trck_total(s: &str) -> Option<i64> {
    s.trim_end_matches('\0')
        .split_once('/')
        .and_then(|(_, p)| p.trim().parse::<i64>().ok())
}

/// Resolve duplicate frame IDs in raw tag data (from consecutive ID3v2 tags).
///
/// When the same frame ID appears multiple times:
/// - **TRCK**: if values are "N" and "N/M" with consistent N and M across all
///   occurrences, silently take the "N/M" form so track_total is preserved.
/// - Any other duplicate with identical values: deduplicate silently.
/// - Any other duplicate with different values: emit a `FileIssue` and keep the
///   first occurrence.
///
/// Returns (deduplicated_tags, newly_derived_file_issues).
fn deduplicate_raw_tags(
    file_path: &str,
    source_id: &str,
    tags: &[(String, String)],
) -> (Vec<(String, String)>, Vec<FileIssue>) {
    let mut groups: HashMap<String, Vec<String>> = HashMap::new();
    let mut order: Vec<String> = Vec::new();
    for (k, v) in tags {
        if !groups.contains_key(k) {
            order.push(k.clone());
        }
        groups.entry(k.clone()).or_default().push(v.clone());
    }

    let mut result: Vec<(String, String)> = Vec::new();
    let mut issues: Vec<FileIssue> = Vec::new();

    for frame_id in &order {
        let values = &groups[frame_id];
        if values.len() == 1 {
            result.push((frame_id.clone(), values[0].clone()));
            continue;
        }

        // ── Trailing-null resolution (generic, all frame types) ───────────
        // Some taggers write a trailing NUL byte; if the only difference
        // between duplicate entries is a trailing NUL, prefer the clean value.
        let trimmed: Vec<&str> = values.iter().map(|v| v.trim_end_matches('\0')).collect();
        let trimmed_set: std::collections::BTreeSet<&str> = trimmed.iter().copied().collect();
        if trimmed_set.len() == 1 {
            // Equivalent after stripping nulls — pick the non-null value.
            let preferred = values
                .iter()
                .find(|v| !v.ends_with('\0'))
                .map(|v| v.as_str())
                .unwrap_or(trimmed[0]);
            result.push((frame_id.clone(), preferred.to_string()));
            continue;
        }

        // ── TRCK special handling ─────────────────────────────────────────
        if frame_id == "TRCK" {
            // Parse each distinct (trimmed) value as a track string.
            let distinct_trimmed: Vec<&str> = trimmed_set.iter().copied().collect();
            let parsed: Vec<(Option<i64>, Option<i64>)> =
                distinct_trimmed.iter().map(|v| parse_trck(v)).collect();
            let ns: Vec<i64> = parsed.iter().filter_map(|(n, _)| *n).collect();
            let ms: Vec<i64> = parsed.iter().filter_map(|(_, m)| *m).collect();
            let ns_ok = ns.len() <= 1 || ns.iter().all(|&x| x == ns[0]);
            let ms_ok = ms.len() <= 1 || ms.iter().all(|&x| x == ms[0]);

            if ns_ok && ms_ok {
                // Prefer the value that has a "/" (contains the total).
                if let Some(with_total) = values.iter().find(|v| v.contains('/')) {
                    result.push((frame_id.clone(), with_total.clone()));
                } else {
                    result.push((frame_id.clone(), values[0].clone()));
                }
                continue;
            }
            // Inconsistent N or M — fall through to generic duplicate reporting.
        }

        // ── All values identical ──────────────────────────────────────────
        let all_same = values.iter().all(|v| v == &values[0]);
        if all_same {
            result.push((frame_id.clone(), values[0].clone()));
            continue;
        }

        // ── Genuine conflict — emit issue and keep first ──────────────────
        let distinct: Vec<String> = {
            let mut seen = Vec::new();
            for v in values {
                // Normalise trailing NUL so the issue message doesn't show
                // confusing "\0" differences when the real conflict is elsewhere.
                let normalised = v.trim_end_matches('\0').to_string();
                if !seen.contains(&normalised) {
                    seen.push(normalised);
                }
            }
            seen
        };
        let field_name = frame_id_to_field_name(frame_id);
        let value_list = distinct
            .iter()
            .map(|v| format!("{v:?}"))
            .collect::<Vec<_>>()
            .join(", ");
        issues.push(FileIssue {
            file_path: file_path.to_string(),
            kind: crate::file_issues::FileIssueKind::DuplicateFrame,
            message: format!(
                "ID3v2 {field_name} (frame {frame_id}) appears {n} times with different values: {value_list}",
                n = distinct.len(),
            ),
            source_id: Some(source_id.to_string()),
            recording_id: None,
            frame_id: Some(frame_id.clone()),
            field_name: Some(field_name.to_string()),
            lofty_value: Some(distinct.last().cloned().unwrap_or_default()),
            corrected_value: Some(distinct.first().cloned().unwrap_or_default()),
            backup_path: None,
        });
        result.push((frame_id.clone(), values[0].clone()));
    }

    (result, issues)
}

/// SHA-256-based deterministic ID, prefixed with `kind`.
fn name_hash(kind: &str, key: &str) -> String {
    let mut h = Sha256::new();
    h.update(key.to_lowercase().trim().as_bytes());
    let digest = h.finalize();
    format!("mem-{}-{}", kind, hex::encode(&digest[..8]))
}

fn derive_sort_name(name: &str) -> String {
    let lower = name.to_lowercase();
    if lower.starts_with("the ") {
        format!("{}, The", &name[4..])
    } else if lower.starts_with("a ") {
        format!("{}, A", &name[2..])
    } else if lower.starts_with("an ") {
        format!("{}, An", &name[3..])
    } else {
        name.to_string()
    }
}

// ── Union-find helpers ────────────────────────────────────────────────────────

fn union_find_find(parent: &mut [usize], x: usize) -> usize {
    if parent[x] != x {
        parent[x] = union_find_find(parent, parent[x]);
    }
    parent[x]
}

fn union_find(parent: &mut [usize], rank: &mut [usize], a: usize, b: usize) {
    let ra = union_find_find(parent, a);
    let rb = union_find_find(parent, b);
    if ra == rb {
        return;
    }
    if rank[ra] < rank[rb] {
        parent[ra] = rb;
    } else if rank[ra] > rank[rb] {
        parent[rb] = ra;
    } else {
        parent[rb] = ra;
        rank[ra] += 1;
    }
}

/// Compute a deterministic recording ID for a group of sources.
///
/// Strategy:
///   1. If all sources with an MBID agree on the same MBID → hash the MBID.
///   2. Otherwise sort all source IDs and hash their concatenation.
/// This produces a stable identifier across restarts.
fn compute_recording_id(sources: &[RawSource]) -> String {
    // Check for a common MBID across all MBID-bearing sources.
    let mbids: HashSet<&str> = sources
        .iter()
        .flat_map(|s| s.tags.iter())
        .filter(|(k, _)| k == "UFID:http://musicbrainz.org")
        .map(|(_, v)| v.as_str())
        .collect();
    if mbids.len() == 1 {
        let mbid = mbids.into_iter().next().unwrap();
        let mut h = Sha256::new();
        h.update(b"mbid:");
        h.update(mbid.as_bytes());
        return format!("mem-rec-{}", hex::encode(&h.finalize()[..8]));
    }

    // Fallback: hash the sorted concatenation of all source IDs.
    let mut source_ids: Vec<&str> = sources.iter().map(|s| s.id.as_str()).collect();
    source_ids.sort();
    let mut h = Sha256::new();
    h.update(b"sources:");
    for sid in &source_ids {
        h.update(sid.as_bytes());
        h.update(b",");
    }
    format!("mem-rec-{}", hex::encode(&h.finalize()[..8]))
}

/// Return the common MBID if all MBID-bearing sources in the group agree on
/// the same value, or `None` otherwise (including when no source has an MBID).
fn compute_common_mbid(sources: &[RawSource]) -> Option<String> {
    let mbids: HashSet<&str> = sources
        .iter()
        .flat_map(|s| s.tags.iter())
        .filter(|(k, _)| k == "UFID:http://musicbrainz.org")
        .map(|(_, v)| v.as_str())
        .collect();
    if mbids.len() == 1 {
        mbids.into_iter().next().map(String::from)
    } else {
        None
    }
}

/// Extract tags from COMM (comment) fields across all sources in a group.
/// Tags are comma-separated within the comment text.
fn derive_tags_from_comments(sources: &[RawSource]) -> Vec<String> {
    let mut tag_set = Vec::new();
    for source in sources {
        for (key, value) in &source.tags {
            if key == "COMM" {
                // The COMM value may have the format "description\0content"
                // or just plain content. Take the last segment after NUL.
                let content = value.split('\0').last().unwrap_or(value);
                for part in content.split(',') {
                    let t = part.trim().to_string();
                    if !t.is_empty() && !tag_set.contains(&t) {
                        tag_set.push(t);
                    }
                }
            }
        }
    }
    tag_set
}

/// Convert a SQLite datetime string ("YYYY-MM-DD HH:MM:SS") to Unix seconds.
fn sqlite_datetime_to_unix(s: &str) -> Option<i64> {
    if s.len() < 19 {
        return None;
    }
    let year: i64 = s[0..4].parse().ok()?;
    let month: i64 = s[5..7].parse().ok()?;
    let day: i64 = s[8..10].parse().ok()?;
    let hour: i64 = s[11..13].parse().ok()?;
    let min: i64 = s[14..16].parse().ok()?;
    let sec: i64 = s[17..19].parse().ok()?;
    // Julian Day Number (Gregorian)
    let a = (14 - month) / 12;
    let y = year + 4800 - a;
    let m = month + 12 * a - 3;
    let jdn = day + (153 * m + 2) / 5 + 365 * y + y / 4 - y / 100 + y / 400 - 32045;
    let days = jdn - 2_440_588; // Unix epoch = JDN 2440588
    Some(days * 86400 + hour * 3600 + min * 60 + sec)
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

fn id3_field_name(frame_id: &str) -> String {
    match frame_id {
        "TIT2" => "Title".into(),
        "TPE1" => "Artist".into(),
        "TPE2" => "Album Artist".into(),
        "TALB" => "Album".into(),
        "TRCK" => "Track Number".into(),
        "TPOS" => "Disc Number".into(),
        "TYER" | "TDRC" => "Year".into(),
        "TCON" => "Genre".into(),
        "TBPM" => "BPM".into(),
        "COMM" => "Comment".into(),
        "TSOP" => "Performer Sort Order".into(),
        other if other.starts_with("TXXX:") => {
            format!("User Text ({})", &other[5..])
        }
        "UFID:http://musicbrainz.org" => "MusicBrainz Recording Id".into(),
        other => other.into(),
    }
}

fn raw_tags_to_source_tags(tags: &[(String, String)]) -> Vec<SourceTagInfo> {
    tags.iter()
        .map(|(k, v)| SourceTagInfo {
            frame_id: k.clone(),
            field_name: id3_field_name(k),
            value: v.clone(),
        })
        .collect()
}

// ── Smart-playlist in-memory evaluator ───────────────────────────────────────

fn apply_cmp(op: CmpOp, a: i64, b: i64) -> bool {
    match op {
        CmpOp::Gte => a >= b,
        CmpOp::Lte => a <= b,
        CmpOp::Gt => a > b,
        CmpOp::Lt => a < b,
        CmpOp::Eq => a == b,
        CmpOp::Ne => a != b,
    }
}

/// Compare an averaged rating against a query's integer star value. The
/// average is rounded to the nearest star first, so `Rating` and `AlbumRating`
/// treat e.g. a 4.6 average as 5 stars consistently.
fn cmp_avg_rating(op: CmpOp, avg: f64, stars: i64) -> bool {
    apply_cmp(op, avg.round() as i64, stars)
}

fn match_str(op: StrOp, haystack: &str, needle: &str) -> bool {
    let h = haystack.to_lowercase();
    let n = needle.to_lowercase();
    match op {
        StrOp::Is => h == n,
        StrOp::Contains => h.contains(&n),
    }
}

fn eval_expr(
    expr: &Expr,
    rec: &MemRecording,
    playlists: &HashMap<String, HashSet<String>>,
    rg_avg_ratings: &HashMap<String, f64>,
    now: i64,
) -> bool {
    match expr {
        Expr::And(a, b) => {
            eval_expr(a, rec, playlists, rg_avg_ratings, now)
                && eval_expr(b, rec, playlists, rg_avg_ratings, now)
        }
        Expr::Or(a, b) => {
            eval_expr(a, rec, playlists, rg_avg_ratings, now)
                || eval_expr(b, rec, playlists, rg_avg_ratings, now)
        }
        Expr::Not(e) => !eval_expr(e, rec, playlists, rg_avg_ratings, now),
        Expr::Pred(pred) => eval_pred(pred, rec, playlists, rg_avg_ratings, now),
    }
}

fn eval_pred(
    pred: &Predicate,
    rec: &MemRecording,
    playlists: &HashMap<String, HashSet<String>>,
    rg_avg_ratings: &HashMap<String, f64>,
    now: i64,
) -> bool {
    match pred {
        Predicate::RatingNull => rec.avg_rating().is_none(),
        Predicate::Rating(op, n) => rec.avg_rating().is_some_and(|r| cmp_avg_rating(*op, r, *n)),
        Predicate::AlbumRating(op, n) => rec.release_group_assocs.iter().any(|assoc| {
            rg_avg_ratings
                .get(&assoc.rg_id)
                .is_some_and(|&r| cmp_avg_rating(*op, r, *n))
        }),
        Predicate::PlayCount(op, n) => apply_cmp(*op, rec.total_play_count(), *n),
        Predicate::LastPlayed(dir, n, unit) => {
            let days: i64 = match unit {
                TimeUnit::Days => *n,
                TimeUnit::Weeks => n * 7,
                TimeUnit::Months => n * 30,
                TimeUnit::Years => n * 365,
            };
            let threshold = now - days * 86400;
            match (dir, rec.last_played()) {
                (LastPlayedDir::InLast, Some(lp)) => sqlite_datetime_to_unix(lp)
                    .map(|t| t >= threshold)
                    .unwrap_or(false),
                (LastPlayedDir::InLast, None) => false,
                (LastPlayedDir::NotInLast, None) => true,
                (LastPlayedDir::NotInLast, Some(lp)) => sqlite_datetime_to_unix(lp)
                    .map(|t| t < threshold)
                    .unwrap_or(true),
            }
        }
        Predicate::InPlaylist(name) => playlists
            .get(name.as_str())
            .map(|playlist_sources| rec.sources.iter().any(|s| playlist_sources.contains(&s.id)))
            .unwrap_or(false),
        Predicate::NotInPlaylist(name) => !playlists
            .get(name.as_str())
            .map(|playlist_sources| rec.sources.iter().any(|s| playlist_sources.contains(&s.id)))
            .unwrap_or(false),
        Predicate::HasTag(tag) => rec.tags.iter().any(|t| t == tag),
        Predicate::Title(op, s) => match_str(*op, &rec.title, s),
        Predicate::Genre(op, s) => rec
            .genre
            .as_deref()
            .map(|g| match_str(*op, g, s))
            .unwrap_or(false),
        Predicate::Artist(op, s) => rec.all_artist_names.iter().any(|n| match_str(*op, n, s)),
        Predicate::Year(op, n) => rec.release_group_assocs.iter().any(|assoc| {
            assoc
                .release_year
                .as_deref()
                .and_then(|y| y.parse::<i64>().ok())
                .map(|y| apply_cmp(*op, y, *n))
                .unwrap_or(false)
        }),
    }
}

// ── Completeness analysis ─────────────────────────────────────────────────────

enum DiscCompleteness {
    Complete,
    Incomplete(Vec<MissingTrackDetail>),
    Unknown(String),
}

fn disc_completeness(
    disc_pos: i64,
    present: &HashSet<i64>,
    claimed_totals: &BTreeMap<i64, usize>,
) -> DiscCompleteness {
    if claimed_totals.is_empty() {
        return DiscCompleteness::Unknown(
            "No source files provide track_total information.".into(),
        );
    }
    if claimed_totals.len() > 1 {
        let parts: Vec<String> = claimed_totals
            .iter()
            .map(|(total, count)| {
                format!(
                    "{} track{} from {} source{}",
                    total,
                    if *total == 1 { "" } else { "s" },
                    count,
                    if *count == 1 { "" } else { "s" }
                )
            })
            .collect();
        return DiscCompleteness::Unknown(format!(
            "Sources disagree on total track count: {}",
            parts.join(", ")
        ));
    }
    let (&total, _) = claimed_totals.iter().next().unwrap();
    if total == 0 {
        return DiscCompleteness::Unknown("Track total is zero.".into());
    }
    let missing: Vec<MissingTrackDetail> = (1..=total)
        .filter(|p| !present.contains(p))
        .map(|p| MissingTrackDetail {
            disc_position: disc_pos,
            track_position: p,
            title: String::new(),
            recording_id: None,
        })
        .collect();
    if missing.is_empty() {
        DiscCompleteness::Complete
    } else {
        DiscCompleteness::Incomplete(missing)
    }
}

// ── Shared conversion ─────────────────────────────────────────────────────────

fn mem_recording_to_row(rec: &MemRecording, catalog: &MemoryCatalog) -> RecordingRow {
    let primary_source = rec.sources.iter().find(|s| s.source_type == "local_file");
    let releases: Vec<ReleaseInfo> = rec
        .release_group_assocs
        .iter()
        .map(|assoc| {
            let rg_title = catalog
                .rgs_by_id
                .get(&assoc.rg_id)
                .map(|&idx| catalog.release_groups[idx].title.clone())
                .unwrap_or_default();
            let disc_total = catalog.rg_disc_totals.get(&assoc.rg_id).copied();
            ReleaseInfo {
                release_group_id: assoc.rg_id.clone(),
                release_group_title: rg_title,
                track_position: assoc.track_position,
                disc_position: assoc.disc_position,
                disc_total,
            }
        })
        .collect();

    RecordingRow {
        id: rec.id.clone(),
        title: rec.title.clone(),
        duration_ms: rec.duration_ms,
        primary_artist_id: rec.primary_artist_id.clone(),
        artist_credit_name: rec.artist_credit_name.clone(),
        genre: rec.genre.clone(),
        rating: rec.avg_rating(),
        predicted_rating: catalog.predicted_rating(rec),
        play_count: rec.total_play_count(),
        last_played: rec.last_played().map(String::from),
        primary_source_id: primary_source.map(|s| s.id.clone()),
        primary_source_path: primary_source.and_then(|s| s.file_path.clone()),
        tags: rec.tags.clone(),
        artist_ids: rec.artist_ids.clone(),
        source_paths: rec
            .sources
            .iter()
            .filter_map(|s| s.file_path.clone())
            .collect(),
        sources: rec
            .sources
            .iter()
            .map(|s| SourceRow {
                id: s.id.clone(),
                file_path: s.file_path.clone(),
                duration_ms: s.duration_ms,
                format: s.format.clone(),
                rating: s.rating(),
                play_count: s.play_count,
                last_played: s.last_played.clone(),
            })
            .collect(),
        releases,
    }
}

// ── CatalogReader implementation ──────────────────────────────────────────────

impl super::CatalogReader for MemoryCatalog {
    async fn list_recordings(&self) -> Result<Vec<RecordingRow>> {
        self.list_recordings_page(0, usize::MAX).await
    }

    async fn list_recordings_page(&self, offset: usize, limit: usize) -> Result<Vec<RecordingRow>> {
        Ok(self
            .recordings
            .iter()
            .skip(offset)
            .take(limit)
            .map(|r| mem_recording_to_row(r, self))
            .collect())
    }

    async fn list_artists(&self) -> Result<Vec<ArtistRow>> {
        Ok(self
            .artists
            .iter()
            .map(|a| {
                let rec_indices = self
                    .recordings_by_artist
                    .get(&a.id)
                    .map(|v| v.as_slice())
                    .unwrap_or(&[]);
                let rating = avg_f64(
                    rec_indices
                        .iter()
                        .filter_map(|&i| self.recordings[i].avg_rating()),
                );
                let last_played = rec_indices
                    .iter()
                    .filter_map(|&i| self.recordings[i].last_played().map(String::from))
                    .max();
                let rg_count = self
                    .release_groups
                    .iter()
                    .filter(|rg| rg.artist_id.as_deref() == Some(a.id.as_str()))
                    .count() as i64;
                ArtistRow {
                    id: a.id.clone(),
                    name: a.name.clone(),
                    sort_name: a.sort_name.clone(),
                    release_group_count: rg_count,
                    recording_count: rec_indices.len() as i64,
                    rating,
                    last_played,
                }
            })
            .collect())
    }

    async fn list_release_groups(
        &self,
        artist_id: Option<&str>,
        search: Option<&str>,
    ) -> Result<Vec<ReleaseGroupRow>> {
        let rows: Vec<ReleaseGroupRow> = self
            .release_groups
            .iter()
            .filter(|rg| {
                // Artist filter
                if let Some(aid) = artist_id {
                    let in_rg = self
                        .artist_rg_ids
                        .get(aid)
                        .map(|s| s.contains(rg.id.as_str()))
                        .unwrap_or(false);
                    if !in_rg {
                        return false;
                    }
                }
                // Search filter
                if let Some(q) = search {
                    let q_low = q.to_lowercase();
                    let title_match = rg.title.to_lowercase().contains(&q_low);
                    let artist_match = rg
                        .artist_credit_name
                        .as_deref()
                        .map(|n| n.to_lowercase().contains(&q_low))
                        .unwrap_or(false);
                    if !title_match && !artist_match {
                        return false;
                    }
                }
                true
            })
            .map(|rg| {
                let rec_indices = self
                    .recordings_by_rg
                    .get(&rg.id)
                    .map(|v| v.as_slice())
                    .unwrap_or(&[]);
                let rating = rg_avg_rating(rec_indices, &self.recordings);
                let last_played = rec_indices
                    .iter()
                    .filter_map(|&i| self.recordings[i].last_played().map(String::from))
                    .max();
                ReleaseGroupRow {
                    id: rg.id.clone(),
                    title: rg.title.clone(),
                    artist_credit_name: rg.artist_credit_name.clone(),
                    primary_artist_id: rg.artist_id.clone(),
                    release_count: 1,
                    recording_count: rec_indices.len() as i64,
                    release_date: rg.release_date.clone(),
                    rating,
                    last_played,
                }
            })
            .collect();
        Ok(rows)
    }

    async fn get_library_summary(&self) -> Result<LibrarySummary> {
        Ok(self.summary())
    }

    async fn list_all_tags(&self) -> Result<Vec<String>> {
        let mut all: HashSet<String> = HashSet::new();
        for rec in &self.recordings {
            all.extend(rec.tags.iter().cloned());
        }
        let mut sorted: Vec<String> = all.into_iter().collect();
        sorted.sort();
        Ok(sorted)
    }

    async fn evaluate_smart_playlist(&self, query: &str) -> Result<SmartPlaylistResult> {
        let parsed = crate::query::parse(query)?;
        let now = now_unix();

        let rg_avg_ratings: HashMap<String, f64> = self
            .recordings_by_rg
            .iter()
            .filter_map(|(rg_id, indices)| {
                rg_avg_rating(indices, &self.recordings).map(|r| (rg_id.clone(), r))
            })
            .collect();

        let mut recordings: Vec<RecordingRow> = self
            .recordings
            .iter()
            .filter(|rec| eval_expr(&parsed.expr, rec, &self.playlists, &rg_avg_ratings, now))
            .map(|rec| mem_recording_to_row(rec, self))
            .collect();

        // Shuffle (deterministic random not available without rng crate; use index-based shuffle)
        // Use a simple Fisher-Yates with a seed derived from current time
        let seed = now as u64;
        pseudo_shuffle(&mut recordings, seed);

        // Apply limit
        if let Some(lim) = &parsed.limit {
            match lim.unit {
                LimitUnit::Tracks => {
                    recordings.truncate(lim.value as usize);
                }
                LimitUnit::Minutes | LimitUnit::Hours => {
                    let target_ms = match lim.unit {
                        LimitUnit::Minutes => lim.value * 60_000,
                        LimitUnit::Hours => lim.value * 3_600_000,
                        LimitUnit::Tracks => unreachable!(),
                    };
                    let mut acc: i64 = 0;
                    recordings.retain(|r| {
                        if acc >= target_ms {
                            return false;
                        }
                        acc += r.duration_ms.unwrap_or(0);
                        true
                    });
                }
            }
        }

        let total_duration_ms = recordings.iter().map(|r| r.duration_ms.unwrap_or(0)).sum();
        Ok(SmartPlaylistResult {
            recordings,
            total_duration_ms,
            sql: format!("(evaluated in-memory from query: {})", query),
        })
    }

    async fn get_artist_detail(&self, id: &str) -> Result<Option<ArtistDetail>> {
        let Some(&artist_idx) = self.artists_by_id.get(id) else {
            return Ok(None);
        };
        let artist = &self.artists[artist_idx];

        let rec_indices = self
            .recordings_by_artist
            .get(id)
            .map(|v| v.as_slice())
            .unwrap_or(&[]);

        let rating = avg_f64(
            rec_indices
                .iter()
                .filter_map(|&i| self.recordings[i].avg_rating()),
        );
        let last_played = rec_indices
            .iter()
            .filter_map(|&i| self.recordings[i].last_played().map(String::from))
            .max();

        // Primary release groups (this artist is primary RG artist)
        let primary_rg_ids: HashSet<&str> = self
            .release_groups
            .iter()
            .filter(|rg| rg.artist_id.as_deref() == Some(id))
            .map(|rg| rg.id.as_str())
            .collect();

        let mut release_groups: Vec<ArtistReleaseGroup> = self
            .release_groups
            .iter()
            .filter(|rg| rg.artist_id.as_deref() == Some(id))
            .map(|rg| {
                let rg_recs = self
                    .recordings_by_rg
                    .get(&rg.id)
                    .map(|v| v.as_slice())
                    .unwrap_or(&[]);
                let rg_rating = rg_avg_rating(rg_recs, &self.recordings);
                ArtistReleaseGroup {
                    id: rg.id.clone(),
                    title: rg.title.clone(),
                    rg_type: None,
                    release_date: rg.release_date.clone(),
                    recording_count: rg_recs.len() as i64,
                    rating: rg_rating,
                    primary_artist_id: rg.artist_id.clone(),
                    artist_credit_name: rg.artist_credit_name.clone(),
                }
            })
            .collect();
        release_groups.sort_by(|a, b| a.title.cmp(&b.title));

        // Guest appearances: recordings where artist is not position-0, in RGs they don't own
        let mut guest_rg_tracks: HashMap<String, Vec<GuestAppearanceTrack>> = HashMap::new();
        for &rec_idx in rec_indices {
            let rec = &self.recordings[rec_idx];
            // Guest = artist is in artist_ids but not at index 0
            let is_guest = rec.artist_ids.first().map(|a| a != id).unwrap_or(false)
                && rec.artist_ids.iter().any(|a| a == id);
            if !is_guest {
                continue;
            }
            for assoc in &rec.release_group_assocs {
                if primary_rg_ids.contains(assoc.rg_id.as_str()) {
                    continue;
                }
                guest_rg_tracks
                    .entry(assoc.rg_id.clone())
                    .or_default()
                    .push(GuestAppearanceTrack {
                        recording_id: rec.id.clone(),
                        recording_title: rec.title.clone(),
                        track_position: assoc.track_position,
                        disc_position: assoc.disc_position,
                    });
            }
        }

        let mut guest_appearances: Vec<GuestAppearanceReleaseGroup> = guest_rg_tracks
            .into_iter()
            .filter_map(|(rg_id, mut tracks)| {
                let rg = self
                    .rgs_by_id
                    .get(&rg_id)
                    .map(|&idx| &self.release_groups[idx])?;
                tracks.sort_by_key(|t| (t.disc_position, t.track_position));
                Some(GuestAppearanceReleaseGroup {
                    id: rg_id,
                    title: rg.title.clone(),
                    rg_type: None,
                    release_date: rg.release_date.clone(),
                    primary_artist_id: rg.artist_id.clone(),
                    artist_credit_name: rg.artist_credit_name.clone(),
                    tracks,
                })
            })
            .collect();
        guest_appearances.sort_by(|a, b| a.title.cmp(&b.title));

        Ok(Some(ArtistDetail {
            id: artist.id.clone(),
            name: artist.name.clone(),
            sort_name: artist.sort_name.clone(),
            mbid: None,
            rating,
            last_played,
            recording_count: rec_indices.len() as i64,
            release_group_count: release_groups.len() as i64,
            release_groups,
            guest_appearances,
        }))
    }

    async fn get_release_group_detail(&self, id: &str) -> Result<Option<ReleaseGroupDetail>> {
        let Some(&rg_idx) = self.rgs_by_id.get(id) else {
            return Ok(None);
        };
        let rg = &self.release_groups[rg_idx];

        let rec_indices = self
            .recordings_by_rg
            .get(id)
            .map(|v| v.as_slice())
            .unwrap_or(&[]);

        let rating = rg_avg_rating(rec_indices, &self.recordings);
        let last_played = rec_indices
            .iter()
            .filter_map(|&i| self.recordings[i].last_played().map(String::from))
            .max();

        if rec_indices.is_empty() {
            return Ok(Some(ReleaseGroupDetail {
                id: rg.id.clone(),
                title: rg.title.clone(),
                rg_type: None,
                artist_credit_name: rg.artist_credit_name.clone(),
                primary_artist_id: rg.artist_id.clone(),
                rating,
                last_played,
                release_date: rg.release_date.clone(),
                releases: Vec::new(),
            }));
        }

        // Group recordings by disc (TPOS, default 1)
        // disc_pos -> Vec<(track_pos, rec_idx)>
        let mut disc_map: BTreeMap<i64, Vec<(i64, usize)>> = BTreeMap::new();
        for &rec_idx in rec_indices {
            let rec = &self.recordings[rec_idx];
            let assoc = rec.assoc_for_rg(id);
            let disc = assoc.and_then(|a| a.disc_position).unwrap_or(1);
            let track = assoc.and_then(|a| a.track_position).unwrap_or(0);
            disc_map.entry(disc).or_default().push((track, rec_idx));
        }

        // Build mediums and compute completeness
        let mut mediums: Vec<MediumDetail> = Vec::new();
        let mut all_missing: Vec<MissingTrackDetail> = Vec::new();
        let mut unknown_reason: Option<String> = None;

        for (&disc_pos, track_list) in &disc_map {
            let mut present: HashSet<i64> = HashSet::new();
            let mut claimed_totals: BTreeMap<i64, usize> = BTreeMap::new();
            let mut tracks: Vec<TrackDetail> = Vec::new();

            let mut sorted_list = track_list.clone();
            sorted_list.sort_by_key(|&(tp, _)| tp);

            for (track_pos, rec_idx) in sorted_list {
                let rec = &self.recordings[rec_idx];
                let primary_src = rec.sources.iter().find(|s| s.source_type == "local_file");

                // Collect track total from TRCK tag
                if let Some(total) = rec
                    .sources
                    .iter()
                    .find(|s| s.source_type == "local_file")
                    .and_then(|s| tag_first(&s.tags, "TRCK"))
                    .and_then(parse_trck_total)
                {
                    *claimed_totals.entry(total).or_default() += 1;
                }

                if track_pos > 0 {
                    present.insert(track_pos);
                }

                tracks.push(TrackDetail {
                    id: format!(
                        "mem-track-{}-{}-{}",
                        &id[..id.len().min(16)],
                        disc_pos,
                        track_pos
                    ),
                    position: track_pos,
                    title: None,
                    duration_ms: rec.duration_ms,
                    recording_id: rec.id.clone(),
                    recording_title: rec.title.clone(),
                    artist_credit_name: rec.artist_credit_name.clone(),
                    primary_artist_id: rec.primary_artist_id.clone(),
                    has_source: !rec.sources.is_empty(),
                    primary_source_id: primary_src.map(|s| s.id.clone()),
                });
            }

            match disc_completeness(disc_pos, &present, &claimed_totals) {
                DiscCompleteness::Complete => {}
                DiscCompleteness::Incomplete(missing) => all_missing.extend(missing),
                DiscCompleteness::Unknown(reason) => {
                    if unknown_reason.is_none() {
                        unknown_reason = Some(reason);
                    }
                }
            }

            mediums.push(MediumDetail {
                id: format!("mem-medium-{}-{}", &id[..id.len().min(16)], disc_pos),
                position: disc_pos,
                format: None,
                tracks,
            });
        }

        let completeness = if let Some(reason) = unknown_reason {
            ReleaseCompleteness::Unknown {
                reason,
                disagreement_groups: Vec::new(),
            }
        } else if let Some(missing) = NonEmpty::from_vec(all_missing) {
            ReleaseCompleteness::Incomplete {
                missing_tracks: missing,
            }
        } else {
            ReleaseCompleteness::Complete
        };

        let release = ReleaseDetail {
            id: format!("mem-rel-{}", &id[..id.len().min(16)]),
            title: rg.title.clone(),
            release_date: rg.release_date.clone(),
            country: None,
            label: None,
            catalog_number: None,
            mediums,
            completeness,
        };

        Ok(Some(ReleaseGroupDetail {
            id: rg.id.clone(),
            title: rg.title.clone(),
            rg_type: None,
            artist_credit_name: rg.artist_credit_name.clone(),
            primary_artist_id: rg.artist_id.clone(),
            rating,
            last_played,
            release_date: rg.release_date.clone(),
            releases: vec![release],
        }))
    }

    async fn get_recording_detail(&self, id: &str) -> Result<Option<RecordingDetail>> {
        let Some(&rec_idx) = self.recordings_by_id.get(id) else {
            return Ok(None);
        };
        let rec = &self.recordings[rec_idx];

        let artists: Vec<RecordingArtistInfo> = rec
            .artist_ids
            .iter()
            .enumerate()
            .map(|(pos, artist_id)| RecordingArtistInfo {
                artist_id: artist_id.clone(),
                name: rec.all_artist_names.get(pos).cloned().unwrap_or_default(),
                position: pos as i64,
                role: if pos == 0 {
                    "main".into()
                } else {
                    "featuring".into()
                },
                credited_as: None,
            })
            .collect();

        let releases: Vec<ReleaseInfo> = rec
            .release_group_assocs
            .iter()
            .map(|assoc| {
                let rg_title = self
                    .rgs_by_id
                    .get(&assoc.rg_id)
                    .map(|&idx| self.release_groups[idx].title.clone())
                    .unwrap_or_default();
                let disc_total = self.rg_disc_totals.get(&assoc.rg_id).copied();
                ReleaseInfo {
                    release_group_id: assoc.rg_id.clone(),
                    release_group_title: rg_title,
                    track_position: assoc.track_position,
                    disc_position: assoc.disc_position,
                    disc_total,
                }
            })
            .collect();

        let sources: Vec<SourceDetail> = rec
            .sources
            .iter()
            .map(|src| SourceDetail {
                id: src.id.clone(),
                source_type: src.source_type.clone(),
                file_path: src.file_path.clone(),
                format: src.format.clone(),
                duration_ms: src.duration_ms,
                replay_gain_track_db: src.replay_gain_track_db,
                replay_gain_track_peak: src.replay_gain_track_peak,
                tags: raw_tags_to_source_tags(&src.tags),
            })
            .collect();

        Ok(Some(RecordingDetail {
            id: rec.id.clone(),
            title: rec.title.clone(),
            duration_ms: rec.duration_ms,
            genre: rec.genre.clone(),
            bpm: rec.bpm,
            comment: rec.comment.clone(),
            artist_credit_name: rec.artist_credit_name.clone(),
            primary_artist_id: rec.primary_artist_id.clone(),
            artist_credit_text: None,
            mbid: rec.mbid.clone(),
            acoustid: None,
            rating: rec.avg_rating(),
            play_count: rec.total_play_count(),
            last_played: rec.last_played().map(String::from),
            artists,
            releases,
            sources,
        }))
    }
}

// ── Pseudo-shuffle (no rng crate dependency) ──────────────────────────────────

/// Simple linear-congruential Fisher-Yates shuffle.
fn pseudo_shuffle<T>(v: &mut [T], seed: u64) {
    let n = v.len();
    if n <= 1 {
        return;
    }
    let mut state = seed.wrapping_add(6364136223846793005);
    for i in (1..n).rev() {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let j = (state >> 33) as usize % (i + 1);
        v.swap(i, j);
    }
}

#[cfg(test)]
mod tests {
    use super::MemoryCatalog;
    use super::{cmp_avg_rating, compute_predicted_rating, extract_artist_names};
    use crate::query::CmpOp;
    use crate::storage::CatalogReader;

    #[test]
    fn avg_rating_rounds_to_nearest_star() {
        // An album averaging 4.8 stars is a 5-star album, not a 4-star one.
        assert!(cmp_avg_rating(CmpOp::Eq, 4.8, 5));
        assert!(cmp_avg_rating(CmpOp::Gte, 4.8, 5));
        assert!(!cmp_avg_rating(CmpOp::Lt, 4.8, 5));
        assert!(cmp_avg_rating(CmpOp::Eq, 4.4, 4));
        assert!(cmp_avg_rating(CmpOp::Gt, 3.5, 3));
    }

    #[test]
    fn parse_trck_tolerates_trailing_nul() {
        assert_eq!(super::parse_trck("2/50\0"), (Some(2), Some(50)));
        assert_eq!(super::parse_trck_total("2/50\0"), Some(50));
    }

    #[test]
    fn single_artist_with_rating_no_album() {
        let result = compute_predicted_rating(&[Some(4.0)], &[None]);
        assert_eq!(result, Some(4.0));
    }

    #[test]
    fn two_artists_no_album() {
        let result = compute_predicted_rating(&[Some(4.0), Some(3.5)], &[None]);
        assert_eq!(result, Some(3.75));
    }

    #[test]
    fn no_artists_album_with_rating() {
        let result = compute_predicted_rating(&[], &[Some(4.5)]);
        assert_eq!(result, Some(4.5));
    }

    #[test]
    fn mixed_some_nulls() {
        let result = compute_predicted_rating(&[Some(4.0), None], &[Some(3.0)]);
        assert_eq!(result, Some(3.5));
    }

    #[test]
    fn all_nulls_or_empty() {
        let result = compute_predicted_rating(&[None], &[None]);
        assert_eq!(result, None);
    }

    #[test]
    fn single_artist_and_album_same_value() {
        let result = compute_predicted_rating(&[Some(4.0)], &[Some(4.0)]);
        assert_eq!(result, Some(4.0));
    }

    #[test]
    fn two_albums_one_artist() {
        let result = compute_predicted_rating(&[Some(4.0)], &[Some(3.0), Some(5.0)]);
        assert_eq!(result, Some(4.0));
    }

    #[test]
    fn empty_slices() {
        let result = compute_predicted_rating(&[], &[]);
        assert_eq!(result, None);
    }

    #[test]
    fn txxx_artists_null_separated_preferred_over_tpe1() {
        let tags = vec![
            ("TPE1".into(), "Saori Kobayashi & Mariko Nanba".into()),
            (
                "TXXX:ARTISTS".into(),
                "Saori Kobayashi\0Mariko Nanba".into(),
            ),
        ];
        let names = extract_artist_names(&tags);
        assert_eq!(names, vec!["Saori Kobayashi", "Mariko Nanba"]);
    }

    #[test]
    fn txxx_artists_semicolon_separated() {
        let tags = vec![
            ("TPE1".into(), "Various Artists".into()),
            ("TXXX:ARTISTS".into(), "Artist A; Artist B".into()),
        ];
        let names = extract_artist_names(&tags);
        assert_eq!(names, vec!["Artist A", "Artist B"]);
    }

    #[test]
    fn fallback_to_tpe1_when_txxx_artists_missing() {
        let tags = vec![("TPE1".into(), "Solo Artist".into())];
        let names = extract_artist_names(&tags);
        assert_eq!(names, vec!["Solo Artist"]);
    }

    #[test]
    fn no_tpe1_no_txxx_artists_produces_empty_list() {
        let tags = vec![("TIT2".into(), "Some Song".into())];
        let names = extract_artist_names(&tags);
        assert!(names.is_empty());
    }

    #[test]
    fn semicolon_in_artist_name_preserved_when_null_delimiter_used() {
        let tags = vec![
            ("TPE1".into(), "Band, The".into()),
            (
                "TXXX:ARTISTS".into(),
                "Band, The\0Feat. Semicolon; Band".into(),
            ),
        ];
        let names = extract_artist_names(&tags);
        assert_eq!(names, vec!["Band, The", "Feat. Semicolon; Band"]);
    }

    #[test]
    fn tpe1_not_in_artist_list_when_txxx_artists_present() {
        let tags = vec![
            ("TPE1".into(), "Saori Kobayashi & Mariko Nanba".into()),
            (
                "TXXX:ARTISTS".into(),
                "Saori Kobayashi\0Mariko Nanba".into(),
            ),
        ];
        let names = extract_artist_names(&tags);
        assert!(
            !names.iter().any(|n| n == "Saori Kobayashi & Mariko Nanba"),
            "TPE1 compound name must not appear when TXXX:ARTISTS is present"
        );
        assert!(
            !names.iter().any(|n| n.contains('\0')),
            "no artist name should contain a raw NUL byte"
        );
    }

    #[test]
    fn single_artist_no_separator_in_txxx_artists() {
        let tags = vec![("TXXX:ARTISTS".into(), "Single Artist".into())];
        let names = extract_artist_names(&tags);
        assert_eq!(names, vec!["Single Artist"]);
    }

    // ── Paged recording reads ───────────────────────────────────────────

    #[tokio::test]
    async fn test_list_recordings_pages_cover_every_recording_exactly_once() {
        let tmp = tempfile::TempDir::new().unwrap();
        let pool = crate::db::init_pool(&tmp.path().join("test.db"))
            .await
            .unwrap();
        let serializer = tokio::sync::Semaphore::new(1);
        crate::library::import::tests::import_titles(
            &tmp,
            &pool,
            &serializer,
            &["a", "b", "c", "d", "e"],
        )
        .await;
        let catalog = MemoryCatalog::load_from_db(&pool).await.unwrap();

        let all = catalog.list_recordings().await.unwrap();
        let mut paged = Vec::new();
        for offset in (0..all.len()).step_by(2) {
            paged.extend(catalog.list_recordings_page(offset, 2).await.unwrap());
        }

        let ids = |rows: &[crate::models::RecordingRow]| {
            rows.iter().map(|r| r.id.clone()).collect::<Vec<_>>()
        };
        assert_eq!(all.len(), 5);
        assert_eq!(ids(&paged), ids(&all));
        assert!(catalog
            .list_recordings_page(all.len(), 2)
            .await
            .unwrap()
            .is_empty());
    }

    async fn insert_tagged_source(
        pool: &crate::db::DbPool,
        id: &str,
        path: &str,
        hash: &str,
        title: &str,
        artist: &str,
    ) {
        let tags =
            serde_json::json!([["TIT2", title], ["TPE1", artist], ["TALB", "Album"]]).to_string();
        let mut conn = pool.acquire("test.insert_tagged_source").await.unwrap();
        sqlx::query!(
            "INSERT INTO source (id, source_type, file_path, file_hash, duration_ms, raw_tags_json)
             VALUES (?, 'local_file', ?, ?, 1000, ?)",
            id,
            path,
            hash,
            tags,
        )
        .execute(&mut *conn)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn relink_candidates_exclude_dead_source_and_rank_same_recording_first() {
        let tmp = tempfile::TempDir::new().unwrap();
        let pool = crate::db::init_pool(&tmp.path().join("test.db"))
            .await
            .unwrap();
        insert_tagged_source(&pool, "dead", "/old/song.mp3", "h1", "Song", "Band").await;
        insert_tagged_source(&pool, "moved", "/new/song.mp3", "h1", "Song", "Band").await;
        insert_tagged_source(&pool, "cover", "/x/cover.mp3", "h2", "Song", "Other").await;
        insert_tagged_source(
            &pool,
            "unrelated",
            "/x/other.mp3",
            "h3",
            "Different",
            "Band",
        )
        .await;
        let catalog = MemoryCatalog::load_from_db(&pool).await.unwrap();

        let ids = |query: Option<&str>| -> Vec<String> {
            catalog
                .relink_candidates("dead", query, 50)
                .into_iter()
                .map(|c| c.source_id)
                .collect()
        };

        assert_eq!(ids(None), ["moved", "cover"]);
        assert_eq!(ids(Some("different band")), ["unrelated"]);
        assert_eq!(ids(Some("CoVeR")), ["cover"]);
        assert!(ids(Some("no such thing")).is_empty());
        assert!(catalog
            .relink_candidates("dead", None, 50)
            .iter()
            .find(|c| c.source_id == "moved")
            .is_some_and(|c| c.same_recording));
        assert_eq!(catalog.relink_candidates("dead", Some("song"), 1).len(), 1);
    }

    #[tokio::test]
    async fn other_local_sources_of_recording_lists_only_same_recording_siblings_by_path() {
        let tmp = tempfile::TempDir::new().unwrap();
        let pool = crate::db::init_pool(&tmp.path().join("test.db"))
            .await
            .unwrap();
        insert_tagged_source(&pool, "missing", "/old/song.mp3", "h1", "Song", "Band").await;
        insert_tagged_source(&pool, "copy-z", "/z/song.mp3", "h1", "Song", "Band").await;
        insert_tagged_source(&pool, "copy-a", "/a/song.mp3", "h1", "Song", "Band").await;
        insert_tagged_source(&pool, "cover", "/x/cover.mp3", "h2", "Song", "Other").await;
        let catalog = MemoryCatalog::load_from_db(&pool).await.unwrap();

        assert_eq!(
            catalog.other_local_sources_of_recording("missing"),
            [
                super::LocalSource {
                    id: "copy-a".into(),
                    file_path: "/a/song.mp3".into()
                },
                super::LocalSource {
                    id: "copy-z".into(),
                    file_path: "/z/song.mp3".into()
                },
            ]
        );
        assert!(catalog.other_local_sources_of_recording("cover").is_empty());
        assert!(catalog
            .other_local_sources_of_recording("not-in-catalog")
            .is_empty());
    }
}
