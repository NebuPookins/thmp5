import { FormEvent, memo, useCallback, useEffect, useLayoutEffect, useMemo, useReducer, useRef, useState } from "react";
import { useVirtualizer } from "@tanstack/react-virtual";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { open as openDialog } from "@tauri-apps/plugin-dialog";
import { openUrl } from "@tauri-apps/plugin-opener";
import EntityDetailView, { type DetailNav } from "./EntityDetailView";
import { pickNextTrack, pinPrimarySource, pinSource, type QueueItem, type RecordingRow } from "./autoDj";
import { applySourceRating, applySourceRatingToItem } from "./sourceRating";
import { describeLastPlayed } from "./lastPlayed";
import { NO_TRACKS, applyTrackEdits, buildTrackSet, hasTrack, loveToggleAction, sameTrack, withTrack, type LovedTrack, type TrackEdit } from "./lastfmLove";
import { calculatePomodoroBatch, parsePomodoroDuration, formatPomodoroDuration, DEFAULT_TARGET_MS } from "./pomodoro";
import {
  type QueueEntry,
  type DropKind,
  makeQueueEntry,
  moveEntryByKey,
  mapQueueEntryRecording,
  filterMapStable,
  lastAddedEntryKey,
} from "./queue";
import { refreshItem, repinItem, snapshotOf } from "./queueReconciliation";
import {
  type CompoundArtistCheck,
  type MergeConflict,
  artistFixReducer,
  mergeModalReducer,
  canSubmitRelink,
  relinkModalReducer,
  removeMissingReducer,
  type FileDisposal,
  type ReplaceCorruptOutcome,
  type RelinkCandidate,
  type RelinkKind,
  type RelinkSubject,
  type SplitSourceDetail,
  type SplitRecordingDetail,
  splitModalReducer,
} from "./modalReducers";
import { useRequestId } from "./useRequestId";
import { frontendLog } from "./frontendLog";
import { endedEventAppliesTo } from "./trackEnded";
import { clampMenuPosition } from "./contextMenuPosition";
import { formatDuration, formatDurationCompact } from "./formatDuration";
import { RelinkModal, RELINK_KINDS } from "./RelinkModal";
import { FileIssueList, type FileIssue, type FileIssueListActions } from "./FileIssueList";
import { FileIssueIndicator } from "./FileIssueIndicator";
import "./App.css";

type LibrarySummary = {
  recording_count: number;
  artist_count: number;
  release_group_count: number;
  source_count: number;
};

type DbPoolLeaseInfo = {
  id: number;
  purpose: string;
  acquired_at_unix_ms: number;
  held_for_ms: number;
};

type DbPoolWaiterInfo = {
  id: number;
  purpose: string;
  requested_at_unix_ms: number;
  waiting_for_ms: number;
};

type DbPoolDebugSnapshot = {
  size: number;
  idle: number;
  active_connection_count: number;
  waiting_request_count: number;
  active_connections: DbPoolLeaseInfo[];
  waiting_requests: DbPoolWaiterInfo[];
};

type ImportProgress = {
  is_running: boolean;
  root_path: string | null;
  current_path: string | null;
  scanned: number;
  imported: number;
  skipped: number;
  errors: number;
  error_messages: string[];
  started_at: string | null;
  fingerprinting_count: number;
  finished_at: string | null;
};

type ExternalCommand = {
  name: string;
  template: string;
};

type AppConfig = {
  music_root: string | null;
  queue_history_limit: number;
  external_commands: ExternalCommand[];
};

type AppBootstrap = {
  needs_setup: boolean;
  config: AppConfig;
  import_progress: ImportProgress;
  library_summary: LibrarySummary;
};

const RECORDINGS_PAGE_SIZE = 5_000;
const RECORDINGS_LOAD_MAX_ATTEMPTS = 3;

/** Bookkeeping that serializes every library load; see `requestLibraryLoad`. */
type CatalogSync = {
  running: boolean;
  /** Newest catalog generation announced by the backend. */
  wantedGeneration: number;
  /** Newest generation a load has been started for (successful or not). */
  attemptedGeneration: number;
  /** Explicit load requests made so far. */
  forcedRequests: number;
  /** Explicit load requests covered by a load that has completed. */
  servedRequests: number;
  waiters: { request: number; resolve: () => void }[];
};

/** What triggers a library load: a catalog generation the backend announced, or a caller that needs a fresh load. */
type LibraryLoadRequest = { readonly generation: number } | { readonly force: true };

/** Mirrors the backend's `RecordingPage`: rows plus the catalog generation they came from. */
type RecordingPage = {
  generation: number;
  rows: RecordingRow[];
};

type ArtistRow = {
  id: string;
  name: string;
  sort_name: string;
  release_group_count: number;
  recording_count: number;
  rating: number | null;
  last_played: string | null;
};

type ReleaseGroupRow = {
  id: string;
  title: string;
  artist_credit_name: string | null;
  primary_artist_id: string | null;
  release_count: number;
  recording_count: number;
  release_date: string | null;
  rating: number | null;
  last_played: string | null;
};

type EntityRatingUpdate = {
  id: string;
  rating: number | null;
};

type RecordingRatingUpdateResult = {
  recording: EntityRatingUpdate;
  release_groups: EntityRatingUpdate[];
  artists: EntityRatingUpdate[];
  affected_recordings: EntityRatingUpdate[];
};

type SmartPlaylistResult = {
  recordings: RecordingRow[];
  total_duration_ms: number;
  sql: string;
};

type PlaylistRow = {
  id: number;
  name: string;
  kind: string;
  query: string | null;
};

type PlaybackStatus = "stopped" | "loading" | "playing" | "paused";

/** Mirrors `commands::PlayStarted`: the source the backend actually started. */
type PlayStarted = { source_id: string };

type PlayerState = {
  status: PlaybackStatus;
  source_id: string | null;
  title: string | null;
  artist: string | null;
  duration_ms: number | null;
  position_ms: number;
  volume: number;
  normalization_enabled: boolean;
  normalization_gain: number;
  normalization_source: string;
};

type PlayerErrorEvent = {
  message: string;
};

type TrackEndedEvent = {
  source_id: string;
  position_ms: number;
  /** "failed": the decoder errored (reported via player-error); not counted as a play. */
  reason: "completed" | "failed";
};

const areIssuesEqual = (a: readonly FileIssue[], b: readonly FileIssue[]): boolean =>
  a.length === b.length && JSON.stringify(a) === JSON.stringify(b);

type LastFmStatus = {
  configured: boolean;
  logged_in: boolean;
  username: string | null;
};

type LastFmLovedStatusEvent = {
  /** null when the lookup failed: unknown, not "not loved". */
  loved: boolean | null;
  source_id: string;
  artist: string;
  track: string;
};

type ContextMenuState =
  | { kind: "recording"; x: number; y: number; path: string; recording: RecordingRow }
  | { kind: "source"; x: number; y: number; path: string; recording_id: string | null }
  | { kind: "artist"; x: number; y: number; artist_id: string; artist_name: string }
  | { kind: "release_group"; x: number; y: number; release_group_id: string; title: string };

const DEFAULT_PLAYER_STATE: PlayerState = {
  status: "stopped",
  source_id: null,
  title: null,
  artist: null,
  duration_ms: null,
  position_ms: 0,
  volume: 1,
  normalization_enabled: false,
  normalization_gain: 1,
  normalization_source: "",
};

function formatNormGain(gain: number): string {
  if (gain <= 0) return "0 dB";
  const db = 20 * Math.log10(gain);
  return `${db >= 0 ? "+" : ""}${db.toFixed(1)} dB`;
}

// Helper: derive metadata from selected sources' tags (first source wins per field)
function firstTag(sources: SplitSourceDetail[], frameId: string): string | null {
  for (const src of sources) {
    const tag = src.tags.find((t) => t.frame_id === frameId);
    if (tag?.value) return tag.value;
  }
  return null;
}

function allUniqueTags(sources: SplitSourceDetail[], frameId: string): string[] {
  const values = new Set<string>();
  for (const src of sources) {
    for (const t of src.tags) {
      if (t.frame_id === frameId && t.value) values.add(t.value);
    }
  }
  return Array.from(values);
}

function abbreviatePaths(sources: SplitSourceDetail[]): Map<string, string> {
  const paths = sources.map((s) => s.file_path).filter((p): p is string => p !== null);
  const map = new Map<string, string>();

  if (paths.length <= 1) {
    for (const s of sources) {
      map.set(s.id, s.file_path ?? "(no file path)");
    }
    return map;
  }

  // Split all paths into segments
  const segmented = paths.map((p) => p.split("/"));
  const minLen = Math.min(...segmented.map((s) => s.length));

  // Find common prefix segments
  let prefixLen = 0;
  while (prefixLen < minLen) {
    const first = segmented[0][prefixLen];
    if (segmented.every((s) => s[prefixLen] === first)) {
      prefixLen++;
    } else {
      break;
    }
  }

  // Find common suffix segments
  let suffixLen = 0;
  while (suffixLen < minLen - prefixLen) {
    const last = segmented[0][segmented[0].length - 1 - suffixLen];
    if (segmented.every((s) => s[s.length - 1 - suffixLen] === last)) {
      suffixLen++;
    } else {
      break;
    }
  }

  for (const s of sources) {
    if (!s.file_path) {
      map.set(s.id, "(no file path)");
      continue;
    }
    const segs = s.file_path.split("/");
    const middle = segs.slice(prefixLen, suffixLen === 0 ? undefined : segs.length - suffixLen);

    let abbreviated = "";
    if (prefixLen > 0) abbreviated = "…/";
    abbreviated += middle.join("/");
    if (suffixLen > 0 && middle.length > 0) abbreviated += "/…";

    // Fallback: if nothing unique remains, show just the filename
    if (!abbreviated || abbreviated === "…/") {
      abbreviated = "…/" + segs[segs.length - 1];
    }

    map.set(s.id, abbreviated);
  }
  return map;
}


function formatEtaTime(date: Date): string {
  return date
    .toLocaleTimeString([], { hour: "numeric", minute: "2-digit" })
    .replace(/[\s  ]+/g, "");
}

function formatLastPlayed(value: string | null): string {
  return value ?? "Never";
}

function formatYear(value: string | null): string {
  return value?.slice(0, 4) ?? "Unknown year";
}

function formatAlbumRating(value: number | null): string {
  if (value === null) {
    return "Unrated album";
  }

  return `Avg ${value.toFixed(1)}`;
}

type SortColumn = "title" | "artist" | "releases" | "genre" | "rating" | "duration" | "plays" | "last_played";

function compareAggregateRatings(
  aRating: number | null,
  bRating: number | null,
): number {
  if (aRating === null && bRating === null) {
    return 0;
  }

  if (aRating === null) {
    return -1;
  }

  if (bRating === null) {
    return 1;
  }

  return bRating - aRating;
}

function compareAggregateLastPlayed(
  aLastPlayed: string | null,
  bLastPlayed: string | null,
): number {
  if (aLastPlayed === null && bLastPlayed === null) {
    return 0;
  }

  if (aLastPlayed === null) {
    return -1;
  }

  if (bLastPlayed === null) {
    return 1;
  }

  return aLastPlayed.localeCompare(bLastPlayed);
}

function compareRecordings(a: RecordingRow, b: RecordingRow, col: SortColumn, asc: boolean): number {
  let delta = 0;
  switch (col) {
    case "title":
      delta = a.title.localeCompare(b.title);
      break;
    case "artist":
      delta = (a.artist_credit_name ?? "").localeCompare(b.artist_credit_name ?? "");
      if (delta === 0) delta = a.title.localeCompare(b.title);
      break;
    case "releases":
      delta = (a.releases[0]?.release_group_title ?? "").localeCompare(b.releases[0]?.release_group_title ?? "");
      if (delta === 0) delta = (a.releases[0]?.disc_position ?? Infinity) - (b.releases[0]?.disc_position ?? Infinity);
      if (delta === 0) delta = (a.releases[0]?.track_position ?? Infinity) - (b.releases[0]?.track_position ?? Infinity);
      break;
    case "genre":
      delta = (a.genre ?? "").localeCompare(b.genre ?? "");
      break;
    case "rating":
      delta = (a.rating ?? a.predicted_rating ?? 0) - (b.rating ?? b.predicted_rating ?? 0);
      break;
    case "duration":
      delta = (a.duration_ms ?? 0) - (b.duration_ms ?? 0);
      break;
    case "plays":
      delta = a.play_count - b.play_count;
      break;
    case "last_played":
      delta = (a.last_played ?? "").localeCompare(b.last_played ?? "");
      break;
  }
  return asc ? delta : -delta;
}

/** The track a love/unlove request applies to. Artist is required: Last.fm cannot love an artist-less track. */
type LoveTarget = { artist: string; title: string };

/** The user's Last.fm loved list: not fetched yet, failed to fetch, or loaded. */
type LovedList =
  | { status: "loading" }
  | { status: "failed"; message: string }
  | { status: "loaded"; keys: ReadonlySet<string> };

/** The love target for a track, or null when it has no artist or title. */
function toLoveTarget(track: QueueItem): LoveTarget | null {
  return track.artist_credit_name && track.title
    ? { artist: track.artist_credit_name, title: track.title }
    : null;
}

type QueueLovedHeartProps = {
  artist: string | null;
  title: string;
  /** False until the loved list has loaded: a hollow heart must mean "not loved", not "unknown". */
  enabled: boolean;
  loved: boolean;
  pending: boolean;
  onToggle: (track: LoveTarget, currentlyLoved: boolean) => void;
};

/** Last.fm love toggle for queue rows; renders nothing when the track cannot be loved. */
const QueueLovedHeart = memo(function QueueLovedHeart({ artist, title, enabled, loved, pending, onToggle }: QueueLovedHeartProps) {
  if (!enabled || !artist || !title) return null;
  const label = loved ? "Unlove on Last.fm" : "Love on Last.fm";
  return (
    <button
      className={"love-btn queue-love-btn" + (loved ? " love-btn-loved" : "")}
      disabled={pending}
      onClick={() => onToggle({ artist, title }, loved)}
      title={label}
      aria-label={label}
      type="button"
    >{loved ? "♥" : "♡"}</button>
  );
});

type RatingStarsProps = {
  value: number | null;
  /** The source the rating applies to; null when there is nothing playable to rate. */
  sourceId: string | null;
  onRate: (sourceId: string, value: number | null) => void;
  disabled?: boolean;
  isPredicted?: boolean;
};

const RatingStars = memo(function RatingStars({ value, sourceId, onRate, disabled = false, isPredicted = false }: RatingStarsProps) {
  const fillClass = isPredicted ? "rating-star-predicted" : "rating-star-filled";
  return (
    <div className="rating-stars" role="group">
      {[1, 2, 3, 4, 5].map((star) => {
        const filled = value !== null && star <= value;
        return (
          <button
            aria-label={`Set rating to ${star}`}
            className={`rating-star ${filled ? fillClass : ""}`}
            disabled={disabled || sourceId === null}
            key={star}
            onClick={(event) => {
              event.preventDefault();
              event.stopPropagation();
              if (sourceId !== null) {
                onRate(sourceId, isPredicted ? star : (value === star ? null : star));
              }
            }}
            type="button"
          >
            ★
          </button>
        );
      })}
    </div>
  );
});

/** A pending file issues refresh; `forceImmediate` bypasses the hover hold. */
type IssuesRefreshRequest = { readonly forceImmediate: boolean };

function mergeRefreshRequests(pending: IssuesRefreshRequest | null, forceImmediate: boolean): IssuesRefreshRequest {
  return { forceImmediate: forceImmediate || (pending?.forceImmediate ?? false) };
}

async function reportPoolTimeout(context: string, value: unknown) {
  const message = value instanceof Error ? value.message : String(value);
  if (!message.includes("pool timed out while waiting for an open connection")) {
    return;
  }

  try {
    const snapshot = await invoke<DbPoolDebugSnapshot>("get_db_pool_debug_snapshot");
    console.error(`DB pool snapshot after timeout in ${context}`, snapshot);
  } catch (snapshotError) {
    console.error(`Failed to fetch DB pool snapshot after timeout in ${context}`, snapshotError);
  }
}

function reconcileRecording(recording: RecordingRow, recordingsById: ReadonlyMap<string, RecordingRow>): RecordingRow {
  return recordingsById.get(recording.id) ?? recording;
}

function applyAggregateRatings<T extends { id: string; rating: number | null }>(
  rows: T[],
  updates: EntityRatingUpdate[],
): T[] {
  if (updates.length === 0) {
    return rows;
  }

  const ratingsById = new Map(updates.map((update) => [update.id, update.rating] as const));
  return rows.map((row) => (
    ratingsById.has(row.id)
      ? { ...row, rating: ratingsById.get(row.id) ?? null }
      : row
  ));
}

function applyPredictedRatings<T extends { id: string; predicted_rating: number | null }>(
  rows: T[],
  updates: EntityRatingUpdate[],
): T[] {
  if (updates.length === 0) {
    return rows;
  }

  const predictedById = new Map(updates.map((update) => [update.id, update.rating] as const));
  return rows.map((row) => applyPredictedRating(row, predictedById));
}

function applyAggregateRating<T extends { id: string; rating: number | null }>(
  row: T,
  update: EntityRatingUpdate,
): T {
  return row.id === update.id ? { ...row, rating: update.rating } : row;
}

function applyPredictedRating<T extends { id: string; predicted_rating: number | null }>(
  row: T,
  predictedById: Map<string, number | null>,
): T {
  return predictedById.has(row.id)
    ? { ...row, predicted_rating: predictedById.get(row.id) ?? null }
    : row;
}

// ── Detail view navigation stack ──────────────────────────────────────────────

type NavState = { stack: DetailNav[]; index: number };

type NavAction =
  | { type: "navigate"; nav: DetailNav }
  | { type: "back" }
  | { type: "forward" }
  | { type: "close" };

function navReducer(state: NavState | null, action: NavAction): NavState | null {
  switch (action.type) {
    case "navigate":
      if (!state) return { stack: [action.nav], index: 0 };
      return {
        stack: [...state.stack.slice(0, state.index + 1), action.nav],
        index: state.index + 1,
      };
    case "back":
      if (!state || state.index <= 0) return state;
      return { ...state, index: state.index - 1 };
    case "forward":
      if (!state || state.index >= state.stack.length - 1) return state;
      return { ...state, index: state.index + 1 };
    case "close":
      return null;
  }
}

// Quick-fill presets for the Pomodoro buttons in the timeline header.
const POMODORO_PRESETS = [
  { durationMs: DEFAULT_TARGET_MS }, // 25m focus session
  { durationMs: 5 * 60 * 1000 }, // 5m quick break
];

function errorMessage(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

/** Why the current track was cleared; logged so the cause shows up in thmp5.log. */
type ClearReason = "track ended" | "track failed" | "skip" | "play error" | "source merged away";

function App() {
  const [bootstrap, setBootstrap] = useState<AppBootstrap | null>(null);
  const [recordings, setRecordings] = useState<RecordingRow[]>([]);
  const [artists, setArtists] = useState<ArtistRow[]>([]);
  const [releaseGroups, setReleaseGroups] = useState<ReleaseGroupRow[]>([]);
  const [queue, setQueue] = useState<QueueEntry[]>([]);
  const [history, setHistory] = useState<QueueItem[]>([]);
  const [autoDj, setAutoDj] = useState(false);
  const [pomodoroPrompt, setPomodoroPrompt] = useState<{ x: number; y: number; value: string } | null>(null);
  const [currentTrack, setCurrentTrack] = useState<QueueItem | null>(null);
  const currentTrackRef = useRef<QueueItem | null>(null);
  const playerSourceIdRef = useRef<string | null>(null);
  // Dead source id -> the source Relink / Replace corrupt merged it onto, so a
  // queued or played item follows its data even onto a different recording.
  const sourceRedirectsRef = useRef<ReadonlyMap<string, string>>(new Map());
  // The source the backend actually started for a requested one (they differ
  // when a missing file fell back to another copy). Set when `play` resolves.
  const startedSourceRef = useRef<{ requested: string; actual: string } | null>(null);
  const [playerState, setPlayerState] = useState<PlayerState>(DEFAULT_PLAYER_STATE);
  const [search, setSearch] = useState("");
  const [selectedArtistId, setSelectedArtistId] = useState<string | null>(null);
  const [selectedReleaseGroupId, setSelectedReleaseGroupId] = useState<string | null>(null);
  const [wizardPath, setWizardPath] = useState("");
  const [queueHistoryLimitInput, setQueueHistoryLimitInput] = useState("5");
  const [musicRootInput, setMusicRootInput] = useState("");
  const [isSavingMusicRoot, setIsSavingMusicRoot] = useState(false);
  const [isBootstrapping, setIsBootstrapping] = useState(true);
  const [isSubmittingWizard, setIsSubmittingWizard] = useState(false);
  const [isSavingQueueSettings, setIsSavingQueueSettings] = useState(false);
  const [ratingKeyInFlight, setRatingKeyInFlight] = useState<string | null>(null);
  const [playerCoverArt, setPlayerCoverArt] = useState<string | null>(null);
  const [waveformData, setWaveformData] = useState<number[] | null>(null);
  const waveformCanvasRef = useRef<HTMLCanvasElement>(null);
  const waveformContainerRef = useRef<HTMLDivElement>(null);
  const [isModalOpen, setIsModalOpen] = useState(false);
  const [isIssuesPanelOpen, setIsIssuesPanelOpen] = useState(false);
  const [revealPaths, setRevealPaths] = useState<readonly string[] | null>(null);
  // False from opening the panel until a refresh started since then is applied,
  // so a reveal doesn't scroll to a row that the refresh then moves or replaces.
  const [hasFetchedSinceOpen, setHasFetchedSinceOpen] = useState(false);
  // A fresh token for each opening of the panel (null while closed), so a refresh
  // started before a close can't mark a later opening as fetched.
  const issuesPanelSessionRef = useRef<object | null>(null);
  const [fileIssues, setFileIssues] = useState<FileIssue[]>([]);
  const [pendingFileIssues, setPendingFileIssues] = useState<FileIssue[] | null>(null);
  // While the pointer is over the panel, background updates are held so rows
  // don't shift under it; they are applied when the pointer leaves.
  const isPointerOverIssuesPanelRef = useRef(false);
  // Bumped when an issue mutation starts and again when it settles, so a refresh
  // that began before a mutation can't overwrite its result with older data.
  const issueMutationCounterRef = useRef(0);
  // Issue mutations currently running.
  const activeIssueMutationsRef = useRef(0);
  // A refresh dropped for racing with a mutation that is still running, to be
  // redone once no mutation is running (null when there is none).
  const refetchIssuesAfterMutationRef = useRef<IssuesRefreshRequest | null>(null);
  // Refreshes run one at a time: while one is in flight, further requests are
  // folded into a single follow-up (null when none is queued).
  const isIssuesRefreshInFlightRef = useRef(false);
  const queuedIssuesRefreshRef = useRef<IssuesRefreshRequest | null>(null);
  // The last refresh failure logged, so a persistent error isn't logged repeatedly.
  const lastIssuesErrorRef = useRef<string | null>(null);
  // The latest refresh failure, shown in the panel; null once a refresh succeeds.
  const [issuesRefreshError, setIssuesRefreshError] = useState<string | null>(null);
  const fileIssuesRef = useRef<FileIssue[]>(fileIssues);
  fileIssuesRef.current = fileIssues;
  const pendingFileIssuesRef = useRef<FileIssue[] | null>(pendingFileIssues);
  pendingFileIssuesRef.current = pendingFileIssues;
  const issuesByPath = useMemo(() => {
    const result = new Map<string, FileIssue[]>();
    for (const issue of fileIssues) {
      const current = result.get(issue.file_path);
      if (current) current.push(issue);
      else result.set(issue.file_path, [issue]);
    }
    return result;
  }, [fileIssues]);

  const [deletingBackups, setDeletingBackups] = useState<Set<string>>(new Set());
  const [mergeModal, mergeDispatch] = useReducer(mergeModalReducer, { phase: "closed" });
  const nextMergeRequestId = useRequestId();

  // Derived view of the modal state, using `null`/empty values when closed so
  // the JSX below reads the same as before.
  const mergeFilePath = mergeModal.phase === "closed" ? null : mergeModal.filePath;
  const mergeConflicts =
    mergeModal.phase === "ready" || mergeModal.phase === "submitting" ? mergeModal.conflicts : [];
  const mergeChoices =
    mergeModal.phase === "ready" || mergeModal.phase === "submitting" ? mergeModal.choices : {};
  const mergeError = mergeModal.phase === "ready" ? mergeModal.error : null;
  const mergeIsSubmitting = mergeModal.phase === "submitting";
  const mergeIsLoading = mergeModal.phase === "loading";

  const closeMerge = () => {
    if (mergeModal.phase === "submitting") return; // an in-flight write can't be cancelled
    mergeDispatch({ type: "close" });
  };
  const openMerge = (filePath: string) => {
    const requestId = nextMergeRequestId();
    mergeDispatch({ type: "open", filePath, requestId });
    void (async () => {
      try {
        const conflicts = await invoke<MergeConflict[]>("preview_duplicate_merge", { filePath });
        mergeDispatch({ type: "previewOk", requestId, conflicts });
      } catch (e) {
        mergeDispatch({ type: "previewErr", requestId, error: e instanceof Error ? e.message : String(e) });
      }
    })();
  };
  const chooseMergeValue = (frameId: string, value: string) => mergeDispatch({ type: "choose", frameId, value });
  const applyMerge = () => {
    if (mergeModal.phase !== "ready") return;
    const filePath = mergeModal.filePath;
    const requestId = mergeModal.requestId;
    const decisions = mergeModal.conflicts.map((c) => ({
      frame_id: c.frame_id,
      value: mergeModal.choices[c.frame_id] ?? c.values[0],
    }));
    mergeDispatch({ type: "submit" });
    void (async () => {
      // Failures are shown in the merge modal rather than the global banner.
      const ok = await runIssueMutation(
        `apply duplicate merge for ${filePath} (${decisions.length} decisions)`,
        async () => {
          await invoke("apply_duplicate_merge", { filePath, decisions });
          // The file was written regardless of what the modal shows now; drop its
          // resolved duplicate issues unconditionally.
          removeFileIssues((fi) => fi.kind === "duplicate_frame" && fi.file_path === filePath);
        },
        (message) => mergeDispatch({ type: "submitErr", requestId, error: message }),
      );
      if (ok) mergeDispatch({ type: "submitOk", requestId });
    })();
  };
  // ── Missing-file issues: relink onto another source, or remove ──────────
  const [relinkModal, relinkDispatch] = useReducer(relinkModalReducer, { phase: "closed" });
  const nextRelinkRequestId = useRequestId();
  const [removeMissing, removeMissingDispatch] = useReducer(removeMissingReducer, { phase: "closed" });
  const relinkOpen = relinkModal.phase === "open" ? relinkModal : null;

  const subjectOfIssue = (issue: FileIssue): RelinkSubject | null => {
    if (issue.source_id === undefined) {
      console.error("File issue has no source id", issue);
      setError(`Cannot act on "${issue.file_path}": the issue has no source id.`);
      return null;
    }
    return { sourceId: issue.source_id, filePath: issue.file_path, message: issue.message };
  };
  const searchRelinkCandidates = (sourceId: string, query: string, requestId: number) => {
    void (async () => {
      try {
        const candidates = await invoke<RelinkCandidate[]>("search_relink_candidates", {
          sourceId,
          query: query.trim() === "" ? null : query,
        });
        relinkDispatch({ type: "searchOk", requestId, candidates });
      } catch (e) {
        frontendLog("error", "Relink candidate search failed", { sourceId, query, error: String(e) });
        relinkDispatch({ type: "searchErr", requestId, error: e instanceof Error ? e.message : String(e) });
      }
    })();
  };
  const openRelinkModal = (issue: FileIssue, kind: RelinkKind) => {
    const subject = subjectOfIssue(issue);
    if (!subject) return;
    const requestId = nextRelinkRequestId();
    relinkDispatch({ type: "open", kind, subject, requestId });
    searchRelinkCandidates(subject.sourceId, "", requestId);
  };
  const openRelink = (issue: FileIssue) => openRelinkModal(issue, "relink_missing");
  const openReplaceCorrupt = (issue: FileIssue) => openRelinkModal(issue, "replace_corrupt");
  // Debounced search as the user types; skipped when the query was already issued.
  useEffect(() => {
    if (relinkOpen === null || relinkOpen.status === "submitting" || relinkOpen.query === relinkOpen.issuedQuery) return;
    const { query, subject } = relinkOpen;
    const timer = window.setTimeout(() => {
      const requestId = nextRelinkRequestId();
      relinkDispatch({ type: "search", query, requestId });
      searchRelinkCandidates(subject.sourceId, query, requestId);
    }, 250);
    return () => window.clearTimeout(timer);
  }, [relinkOpen?.query, relinkOpen?.subject.sourceId]);

  /**
   * After a source is merged away or removed: drop its issues from the list, and stop it if it is
   * the current track. The catalog reload re-pins the queue and history (see `repinToLiveSources`).
   */
  function afterSourceMergedAway(subject: RelinkSubject) {
    removeFileIssues((fi) => fi.source_id === subject.sourceId || fi.file_path === subject.filePath);
    // The source row is gone (e.g. the corrupt side was being auditioned in the compare step), so
    // stop it rather than later recording a play or rating against a deleted source id.
    if (currentTrackRef.current?.source.id === subject.sourceId) void stopMergedAwayTrack(subject.sourceId);
  }
  async function stopMergedAwayTrack(sourceId: string) {
    try {
      await invoke<PlayerState>("stop");
    } catch (stopError) {
      frontendLog("error", "Stopping a merged-away source failed", { source_id: sourceId, error: String(stopError) });
      setError(errorMessage(stopError));
    }
    // A different track may have been started during the await; leave it alone.
    if (currentTrackRef.current?.source.id === sourceId) clearCurrentTrack("source merged away");
  }
  /**
   * Record the redirect before the merge command runs: the backend announces the catalog reload
   * before the command returns, so the reload can land first. A redirect is only followed once its
   * dead source is gone from the catalog, so a failed merge leaves it inert.
   */
  function rememberSourceRedirect(deadSourceId: string, targetSourceId: string) {
    sourceRedirectsRef.current = new Map(sourceRedirectsRef.current).set(deadSourceId, targetSourceId);
  }
  /** Undo `rememberSourceRedirect` for a merge that did not happen, unless a later merge replaced it. */
  function forgetSourceRedirect(deadSourceId: string, targetSourceId: string) {
    if (sourceRedirectsRef.current.get(deadSourceId) !== targetSourceId) return;
    sourceRedirectsRef.current = new Map([...sourceRedirectsRef.current].filter(([dead]) => dead !== deadSourceId));
  }
  const applyRelink = (disposal: FileDisposal = "trash") => {
    if (relinkModal.phase !== "open" || relinkModal.selectedSourceId === null || !canSubmitRelink(relinkModal)) return;
    const { subject, requestId, selectedSourceId } = relinkModal;
    const { kind } = relinkModal;
    const { command } = RELINK_KINDS[kind];
    relinkDispatch({ type: "submit" });
    rememberSourceRedirect(subject.sourceId, selectedSourceId);
    void (async () => {
      let trashFailedMessage: string | null = null;
      const ok = await runIssueMutation(
        `${command} ${subject.sourceId} (${subject.filePath}) onto ${selectedSourceId}`,
        async () => {
          if (kind === "relink_missing") {
            await invoke(command, { sourceId: subject.sourceId, targetSourceId: selectedSourceId });
          } else {
            const result = await invoke<ReplaceCorruptOutcome>(command, {
              sourceId: subject.sourceId,
              targetSourceId: selectedSourceId,
              disposal,
            });
            if (result.outcome === "trash_failed") {
              frontendLog("warn", "Moving the corrupt file to the trash failed; offering permanent delete", {
                source_id: subject.sourceId,
                target_source_id: selectedSourceId,
                file_path: subject.filePath,
                message: result.message,
              });
              trashFailedMessage = result.message;
              forgetSourceRedirect(subject.sourceId, selectedSourceId);
              return;
            }
          }
          afterSourceMergedAway(subject);
        },
        (message) => {
          forgetSourceRedirect(subject.sourceId, selectedSourceId);
          relinkDispatch({ type: "submitErr", requestId, error: message });
        },
      );
      if (ok) {
        relinkDispatch(
          trashFailedMessage === null
            ? { type: "submitOk", requestId }
            : { type: "trashFailed", requestId, message: trashFailedMessage },
        );
      }
    })();
  };
  const openRemoveMissing = (issue: FileIssue) => {
    const subject = subjectOfIssue(issue);
    if (subject) removeMissingDispatch({ type: "open", subject });
  };
  const closeRemoveMissing = () => removeMissingDispatch({ type: "close" });
  const applyRemoveMissing = () => {
    if (removeMissing.phase !== "open" || removeMissing.status !== "ready") return;
    const { subject } = removeMissing;
    removeMissingDispatch({ type: "remove" });
    void (async () => {
      const ok = await runIssueMutation(
        `remove missing source ${subject.sourceId} (${subject.filePath})`,
        async () => {
          await invoke("remove_missing_source", { sourceId: subject.sourceId });
          afterSourceMergedAway(subject);
        },
        (message) => removeMissingDispatch({ type: "removeErr", error: message }),
      );
      if (ok) removeMissingDispatch({ type: "removeOk" });
    })();
  };
  const missingFileIssue = (path: string): FileIssue | undefined =>
    (issuesByPath.get(path) ?? []).find((fi) => fi.kind === "missing_file");

  // Index of the first duplicate_frame issue per file, so the merge button is
  // rendered once per file rather than once per conflicting frame.
  const firstDupIndexByFile = useMemo(() => {
    const map = new Map<string, number>();
    fileIssues.forEach((fi, idx) => {
      if (fi.kind === "duplicate_frame" && !map.has(fi.file_path)) {
        map.set(fi.file_path, idx);
      }
    });
    return map;
  }, [fileIssues]);
  const [error, setError] = useState<string | null>(null);

  /**
   * Runs a write that changes the issue list. Brackets it with counter bumps so
   * in-flight refreshes are discarded (and redone afterwards), and reports
   * failures (log + `onError`) instead of letting them vanish. Resolves to
   * whether `action` succeeded.
   */
  async function runIssueMutation(
    description: string,
    action: () => Promise<void>,
    onError: (message: string) => void = setError,
  ): Promise<boolean> {
    issueMutationCounterRef.current += 1;
    activeIssueMutationsRef.current += 1;
    try {
      await action();
      return true;
    } catch (mutationError) {
      console.error(`File issue operation failed: ${description}`, mutationError);
      onError(mutationError instanceof Error ? mutationError.message : String(mutationError));
      return false;
    } finally {
      issueMutationCounterRef.current += 1;
      activeIssueMutationsRef.current -= 1;
      const redo = refetchIssuesAfterMutationRef.current;
      if (redo !== null && activeIssueMutationsRef.current === 0) {
        refetchIssuesAfterMutationRef.current = null;
        void refreshFileIssues(redo.forceImmediate);
      }
    }
  }

  function removeFileIssues(shouldRemove: (issue: FileIssue) => boolean) {
    setFileIssues((prev) => prev.filter((fi) => !shouldRemove(fi)));
    setPendingFileIssues((prev) => (prev ? prev.filter((fi) => !shouldRemove(fi)) : null));
  }
  const [selectedTag, setSelectedTag] = useState<string | null>(null);
  const [_allTags, setAllTags] = useState<string[]>([]);
  const [browserLeftTab, setBrowserLeftTab] = useState<"artists" | "albums" | "smartplaylists">("artists");
  const [smartQuery, setSmartQuery] = useState("");
  const [smartResult, setSmartResult] = useState<SmartPlaylistResult | null>(null);
  const [smartError, setSmartError] = useState<string | null>(null);
  const [isRunningQuery, setIsRunningQuery] = useState(false);
  const [playlists, setPlaylists] = useState<PlaylistRow[]>([]);
  const [savePlaylistName, setSavePlaylistName] = useState("");
  const [isSavingPlaylist, setIsSavingPlaylist] = useState(false);
  const [externalCommands, setExternalCommands] = useState<ExternalCommand[]>([]);
  const [newCmdName, setNewCmdName] = useState("");
  const [newCmdTemplate, setNewCmdTemplate] = useState("");
  const [lastfmStatus, setLastfmStatus] = useState<LastFmStatus | null>(null);
  const [lastfmAuthUrl, setLastfmAuthUrl] = useState<string | null>(null);
  const [isLastfmConnecting, setIsLastfmConnecting] = useState(false);
  const [isLastfmCompleting, setIsLastfmCompleting] = useState(false);
  const [lastfmApiKeyInput, setLastfmApiKeyInput] = useState("");
  const [lastfmSharedSecretInput, setLastfmSharedSecretInput] = useState("");
  const [isSavingLastfmCredentials, setIsSavingLastfmCredentials] = useState(false);
  const [currentTrackLoved, setCurrentTrackLoved] = useState(false);
  const [lovedList, setLovedList] = useState<LovedList>({ status: "loading" });
  const lovedKeys = lovedList.status === "loaded" ? lovedList.keys : null;
  // Edits made while the list isn't loaded, replayed onto it when it arrives; null once loaded.
  const pendingLoveEditsRef = useRef<readonly TrackEdit[] | null>([]);
  const loveLoadInFlightRef = useRef(false);
  const loveLoadGenerationRef = useRef(0);
  /** The one route for every change to the loved list. */
  const applyLoveEdit = useCallback((artist: string, title: string, loved: boolean) => {
    setLovedList((prev) => {
      if (prev.status !== "loaded") return prev;
      const keys = withTrack(prev.keys, artist, title, loved);
      return keys === prev.keys ? prev : { status: "loaded", keys };
    });
    const recorded = pendingLoveEditsRef.current;
    if (recorded) pendingLoveEditsRef.current = [...recorded, { artist, title, loved }];
  }, []);
  // Tracks with a love/unlove request in flight; their buttons are disabled.
  const [lovePending, setLovePending] = useState<ReadonlySet<string>>(NO_TRACKS);
  const [contextMenu, setContextMenu] = useState<ContextMenuState | null>(null);
  const [artistFix, artistFixDispatch] = useReducer(artistFixReducer, { phase: "closed" });
  const nextArtistFixRequestId = useRequestId();
  const openArtistFix = (artistId: string, artistName: string) => {
    artistFixDispatch({ type: "open", artistId, artistName });
  };
  const closeArtistFix = () => artistFixDispatch({ type: "close" });
  const runArtistFixChecks = () => {
    if (artistFix.phase === "closed" || artistFix.phase === "checking") return;
    const requestId = nextArtistFixRequestId();
    const artistId = artistFix.artistId;
    artistFixDispatch({ type: "runChecks", requestId });
    void (async () => {
      try {
        const result = await invoke<CompoundArtistCheck>("check_artist_compound", { artistId });
        artistFixDispatch({ type: "checkOk", requestId, result });
      } catch (e) {
        artistFixDispatch({ type: "checkErr", requestId, error: e instanceof Error ? e.message : String(e) });
      }
    })();
  };

  const [splitModal, splitDispatch] = useReducer(splitModalReducer, { phase: "closed" });
  const nextSplitRequestId = useRequestId();
  const openSplit = (recordingId: string) => {
    const requestId = nextSplitRequestId();
    splitDispatch({ type: "open", requestId });
    void (async () => {
      try {
        const data = await invoke<SplitRecordingDetail>("get_recording_detail", { id: recordingId });
        splitDispatch({ type: "loadOk", requestId, data });
      } catch (e) {
        splitDispatch({ type: "loadErr", requestId, error: e instanceof Error ? e.message : String(e) });
      }
    })();
  };
  const closeSplit = () => {
    if (splitModal.phase === "submitting") return; // an in-flight write can't be cancelled
    splitDispatch({ type: "close" });
  };
  const toggleSplitSource = (sourceId: string) => splitDispatch({ type: "toggleSource", sourceId });
  const [sortColumn, setSortColumn] = useState<SortColumn>("artist");
  const [sortAsc, setSortAsc] = useState(true);

  const COLUMN_KEYS = ["title", "artist", "releases", "genre", "rating", "duration", "tags", "plays", "last_played", "sources"] as const;
  const DEFAULT_COL_WIDTHS: Record<string, number> = {
    title: 300, artist: 200, releases: 280, genre: 90, rating: 110,
    duration: 80, tags: 150, plays: 65, last_played: 120, sources: 300,
  };
  const [colWidths, setColWidths] = useState<Record<string, number>>(() => {
    try {
      const saved = localStorage.getItem("colWidths");
      if (saved) return { ...DEFAULT_COL_WIDTHS, ...JSON.parse(saved) };
    } catch { /* ignore */ }
    return DEFAULT_COL_WIDTHS;
  });
  useEffect(() => {
    const timer = setTimeout(() => localStorage.setItem("colWidths", JSON.stringify(colWidths)), 300);
    return () => clearTimeout(timer);
  }, [colWidths]);
  const activeResize = useRef<{ column: string; startX: number; startWidth: number } | null>(null);
  const [navState, dispatchNav] = useReducer(navReducer, null);
  const detailView = navState ? navState.stack[navState.index] : null;
  const canGoBack = navState ? navState.index > 0 : false;
  const canGoForward = navState ? navState.index < navState.stack.length - 1 : false;
  const [pendingJobs, setPendingJobs] = useState(0);
  const [currentJobType, setCurrentJobType] = useState("");
  const [integrityProgress, setIntegrityProgress] = useState<{done: number; total: number; damaged: number} | null>(null);
  const releaseGroupSearchInFlightRef = useRef(false);
  const releaseGroupPruneInFlightRef = useRef(false);
  const queuedReleaseGroupSearchRef = useRef<{ artistId: string | null; search: string } | null>(null);

  const queueHistoryLimit = bootstrap?.config.queue_history_limit ?? 5;
  const isPlaying = playerState.status === "playing";
  const activeDurationMs = playerState.duration_ms ?? currentTrack?.duration_ms ?? 0;

  const queuedDurationMs = useMemo(
    () => queue.reduce((sum, item) => sum + (item.recording.duration_ms ?? 0), 0),
    [queue],
  );

  const currentRemaining = currentTrack
    ? Math.max(0, activeDurationMs - playerState.position_ms)
    : 0;
  const totalRemainingMs = currentRemaining + queuedDurationMs;
  const totalCount = queue.length + (currentTrack ? 1 : 0);

  const selectedArtist = useMemo(
    () => artists.find((artist) => artist.id === selectedArtistId) ?? null,
    [artists, selectedArtistId],
  );

  const selectedReleaseGroup = useMemo(
    () => releaseGroups.find((releaseGroup) => releaseGroup.id === selectedReleaseGroupId) ?? null,
    [releaseGroups, selectedReleaseGroupId],
  );

  const visibleArtists = useMemo(() => {
    const needle = search.trim().toLowerCase();
    const filteredArtists = !needle
      ? artists
      : artists.filter((artist) => artist.name.toLowerCase().includes(needle));

    return [...filteredArtists].sort((a, b) => {
      const ratingDelta = compareAggregateRatings(a.rating, b.rating);
      if (ratingDelta !== 0) {
        return ratingDelta;
      }

      const lastPlayedDelta = compareAggregateLastPlayed(a.last_played, b.last_played);
      if (lastPlayedDelta !== 0) {
        return lastPlayedDelta;
      }

      const recordingCountDelta = b.recording_count - a.recording_count;
      if (recordingCountDelta !== 0) {
        return recordingCountDelta;
      }

      return a.sort_name.localeCompare(b.sort_name) || a.name.localeCompare(b.name);
    });
  }, [artists, search]);

  const visibleReleaseGroups = useMemo(() => (
    [...releaseGroups].sort((a, b) => {
      const ratingDelta = compareAggregateRatings(a.rating, b.rating);
      if (ratingDelta !== 0) {
        return ratingDelta;
      }

      const lastPlayedDelta = compareAggregateLastPlayed(a.last_played, b.last_played);
      if (lastPlayedDelta !== 0) {
        return lastPlayedDelta;
      }

      const recordingCountDelta = b.recording_count - a.recording_count;
      if (recordingCountDelta !== 0) {
        return recordingCountDelta;
      }

      return a.title.localeCompare(b.title) || (a.artist_credit_name ?? "").localeCompare(b.artist_credit_name ?? "");
    })
  ), [releaseGroups]);

  const filteredRecordings = useMemo(() => {
    const needle = search.trim().toLowerCase();

    return recordings
      .filter((recording) => {
        if (selectedArtist) {
          if (
            recording.primary_artist_id !== selectedArtist.id &&
            !recording.artist_ids.includes(selectedArtist.id)
          ) {
            return false;
          }
        }

        if (selectedReleaseGroup) {
          if (!recording.releases.some(r => r.release_group_id === selectedReleaseGroup.id)) {
            return false;
          }
        }

        if (selectedTag) {
          if (!recording.tags.includes(selectedTag)) {
            return false;
          }
        }

        if (!needle) {
          return true;
        }

        return (
          [recording.artist_credit_name, recording.title, recording.genre]
            .filter(Boolean)
            .some((value) => value!.toLowerCase().includes(needle)) ||
          recording.releases.some(r => r.release_group_title.toLowerCase().includes(needle)) ||
          (recording.source_paths ?? []).some((p) => p.toLowerCase().includes(needle))
        );
      })
      .sort((a, b) => compareRecordings(a, b, sortColumn, sortAsc));
  }, [recordings, search, selectedArtist, selectedReleaseGroup, selectedTag, sortColumn, sortAsc]);

  const trackTableScrollRef = useRef<HTMLDivElement>(null);
  const rowVirtualizer = useVirtualizer({
    count: filteredRecordings.length,
    getScrollElement: () => trackTableScrollRef.current,
    estimateSize: () => 41,
    overscan: 10,
  });

  const loadedGenerationRef = useRef(0);
  const catalogSyncRef = useRef<CatalogSync>({
    running: false,
    wantedGeneration: 0,
    attemptedGeneration: 0,
    forcedRequests: 0,
    servedRequests: 0,
    waiters: [],
  });
  const libraryReadyRef = useRef(false);

  /**
   * Re-pin queued and played items whose source has gone (Remove, Relink, Replace corrupt, a
   * rescan...) to a live one, or drop them. Only call with the rows of a complete, consistent
   * load. Skipped while a newer generation is still to be loaded, since the rows may then lack
   * recordings the queue already holds; that load calls this again. The current track is left
   * alone: changing its source would restart playback, and commands that delete a source stop it.
   */
  function repinToLiveSources(rows: readonly RecordingRow[], generation: number) {
    const { wantedGeneration } = catalogSyncRef.current;
    if (wantedGeneration > generation) {
      frontendLog("debug", "Deferred re-pinning queue to live sources: a newer catalog generation is pending", {
        wanted: wantedGeneration,
        loaded: generation,
      });
      return;
    }
    const snapshot = snapshotOf(rows);
    const redirects = sourceRedirectsRef.current;
    setQueue((current) => mapQueueEntryRecording(current, (item) => repinItem(item, snapshot, redirects)));
    setHistory((current) => filterMapStable(current, (item) => repinItem(item, snapshot, redirects)));
  }

  /** Loads every recording and returns the catalog generation they were read from. */
  async function loadRecordings(): Promise<number> {
    // Pages are only consistent with each other when read from one catalog
    // generation, so a catalog reload mid-pagination restarts the load. The
    // final attempt is not strict: it logs the change and keeps going rather
    // than leave the list empty.
    type PagedLoad =
      | { readonly kind: "loaded"; readonly rows: RecordingRow[]; readonly generation: number; readonly consistent: boolean }
      | { readonly kind: "changed"; readonly from: number; readonly to: number };

    const loadPages = async (
      strict: boolean,
      generation: number | null = null,
      pages: readonly RecordingRow[][] = [],
      offset = 0,
      consistent = true,
    ): Promise<PagedLoad> => {
      const page = await invoke<RecordingPage>("list_recordings", {
        limit: RECORDINGS_PAGE_SIZE,
        offset,
      });
      const torn = generation !== null && page.generation !== generation;
      if (torn) {
        if (strict) {
          return { kind: "changed", from: generation, to: page.generation };
        }
        frontendLog("error", "Catalog changed while loading recordings on the final attempt; rows may be missing until the next reload", {
          attempts: RECORDINGS_LOAD_MAX_ATTEMPTS,
          oldGeneration: generation,
          newGeneration: page.generation,
        });
      }
      // Generations only grow, so the first page's is the oldest. A torn
      // result reports that one, so the newer generation still gets reloaded.
      const oldest = generation ?? page.generation;
      const loaded = [...pages, page.rows];
      return page.rows.length < RECORDINGS_PAGE_SIZE
        ? { kind: "loaded", rows: loaded.flat(), generation: oldest, consistent: consistent && !torn }
        : loadPages(strict, oldest, loaded, offset + page.rows.length, consistent && !torn);
    };

    for (let attempt = 1; ; attempt++) {
      const result = await loadPages(attempt < RECORDINGS_LOAD_MAX_ATTEMPTS);
      if (result.kind === "loaded") {
        setRecordings(result.rows);
        if (result.consistent) repinToLiveSources(result.rows, result.generation);
        loadedGenerationRef.current = Math.max(loadedGenerationRef.current, result.generation);
        return result.generation;
      }
      frontendLog("warn", "Catalog changed while loading recordings; restarting", {
        attempt,
        oldGeneration: result.from,
        newGeneration: result.to,
      });
    }
  }

  async function loadAllTags() {
    const tags = await invoke<string[]>("list_all_tags");
    setAllTags(tags);
  }

  async function loadPlaylists() {
    const rows = await invoke<PlaylistRow[]>("list_playlists");
    setPlaylists(rows);
  }

  async function runSmartQuery() {
    const q = smartQuery.trim();
    if (!q) return;
    setIsRunningQuery(true);
    setSmartError(null);
    try {
      const result = await invoke<SmartPlaylistResult>("evaluate_smart_playlist", { query: q });
      setSmartResult(result);
    } catch (e) {
      setSmartError(e instanceof Error ? e.message : String(e));
      setSmartResult(null);
    } finally {
      setIsRunningQuery(false);
    }
  }

  async function saveSmartPlaylist() {
    const name = savePlaylistName.trim();
    const q = smartQuery.trim();
    if (!name || !q) return;
    setIsSavingPlaylist(true);
    setSmartError(null);
    try {
      await invoke<PlaylistRow>("save_smart_playlist", { request: { name, query: q } });
      setSavePlaylistName("");
      await loadPlaylists();
    } catch (e) {
      setSmartError(e instanceof Error ? e.message : String(e));
    } finally {
      setIsSavingPlaylist(false);
    }
  }

  async function deletePlaylist(id: number) {
    try {
      await invoke("delete_playlist", { id });
      await loadPlaylists();
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    }
  }

  function handleColumnSort(col: SortColumn) {
    if (sortColumn === col) {
      setSortAsc((prev) => !prev);
    } else {
      setSortColumn(col);
      setSortAsc(true);
    }
  }

  function onColumnResizeStart(e: React.MouseEvent, column: string) {
    e.preventDefault();
    e.stopPropagation();
    const th = (e.currentTarget as HTMLElement).closest("th");
    if (!th) return;
    const rect = th.getBoundingClientRect();
    activeResize.current = { column, startX: e.clientX, startWidth: rect.width };

    document.body.style.cursor = "col-resize";
    document.body.style.userSelect = "none";

    const onMouseMove = (e: MouseEvent) => {
      if (!activeResize.current) return;
      const { column, startX, startWidth } = activeResize.current;
      const newWidth = Math.round(Math.max(40, startWidth + (e.clientX - startX)));
      setColWidths((prev) => ({ ...prev, [column]: newWidth }));
    };

    const onMouseUp = () => {
      activeResize.current = null;
      document.body.style.cursor = "";
      document.body.style.userSelect = "";
      document.removeEventListener("mousemove", onMouseMove);
      document.removeEventListener("mouseup", onMouseUp);
    };

    document.addEventListener("mousemove", onMouseMove);
    document.addEventListener("mouseup", onMouseUp);
  }

  function enqueueAll(recordings: RecordingRow[]) {
    const playable = recordings.flatMap((r) => pinPrimarySource(r) ?? []);
    if (playable.length === 0) {
      setError("No playable tracks in results.");
      return;
    }
    setError(null);
    if (!currentTrack && playerState.status === "stopped" && playable.length > 0) {
      const [first, ...rest] = playable;
      const restEntries = rest.map((item) => makeQueueEntry(item));
      setCurrentTrack(first);
      setQueue((q) => [...q, ...restEntries]);
    } else {
      const entries = playable.map((item) => makeQueueEntry(item));
      setQueue((q) => [...q, ...entries]);
    }
  }

  function handlePomodoroFill(targetDurationMs: number) {
    setError(null);

    const playable = recordings.filter((r) => r.primary_source_id !== null);
    if (playable.length === 0) {
      setError("No playable tracks available for Pomodoro.");
      return;
    }

    const batch = calculatePomodoroBatch({
      playable,
      queue: queue.map((entry) => entry.recording),
      history,
      currentTrack,
      targetDurationMs,
    });

    if (batch.length === 0) {
      setError("Not enough tracks to fill the Pomodoro duration.");
      return;
    }

    enqueueAll(batch);
  }

  function openPomodoroPrompt(e: React.MouseEvent) {
    e.preventDefault();
    setPomodoroPrompt({ x: e.clientX, y: e.clientY, value: "" });
  }

  function submitPomodoroPrompt() {
    if (!pomodoroPrompt) return;
    const targetDurationMs = parsePomodoroDuration(pomodoroPrompt.value);
    if (targetDurationMs === null) {
      setError("Invalid Pomodoro duration. Try e.g. 25m, 1h, or 1h30m.");
      return;
    }
    setPomodoroPrompt(null);
    handlePomodoroFill(targetDurationMs);
  }

  async function loadArtists() {
    const rows = await invoke<ArtistRow[]>("list_artists");
    setArtists(rows);
    setSelectedArtistId((current) => (
      current && !rows.some((artist) => artist.id === current) ? null : current
    ));
    return rows;
  }

  async function loadReleaseGroups(nextArtistId: string | null, nextSearch: string) {
    const rows = await invoke<ReleaseGroupRow[]>("list_release_groups", {
      artistId: nextArtistId,
      search: nextSearch.trim() || null,
    });
    const visibleRows = rows.filter((releaseGroup) => releaseGroup.recording_count > 0);
    setReleaseGroups(visibleRows);
    setSelectedReleaseGroupId((current) => (
      current && !visibleRows.some((releaseGroup) => releaseGroup.id === current) ? null : current
    ));
    if (visibleRows.length !== rows.length && !releaseGroupPruneInFlightRef.current) {
      releaseGroupPruneInFlightRef.current = true;
      void (async () => {
        try {
          await invoke("prune_empty_library_entities_command");
          const artistRows = await loadArtists();
          const resolvedArtistId = nextArtistId && artistRows.some((artist) => artist.id === nextArtistId)
            ? nextArtistId
            : null;
          await loadReleaseGroups(resolvedArtistId, nextSearch);
        } catch (pruneError) {
          await reportPoolTimeout("empty album cleanup", pruneError);
          setError(pruneError instanceof Error ? pruneError.message : String(pruneError));
        } finally {
          releaseGroupPruneInFlightRef.current = false;
        }
      })();
    }
    return visibleRows;
  }

  function scheduleReleaseGroupSearch(nextArtistId: string | null, nextSearch: string) {
    queuedReleaseGroupSearchRef.current = {
      artistId: nextArtistId,
      search: nextSearch,
    };

    if (releaseGroupSearchInFlightRef.current) {
      return;
    }

    releaseGroupSearchInFlightRef.current = true;
    void (async () => {
      while (queuedReleaseGroupSearchRef.current) {
        const request = queuedReleaseGroupSearchRef.current;
        queuedReleaseGroupSearchRef.current = null;

        try {
          await loadReleaseGroups(request.artistId, request.search);
        } catch (loadError) {
          await reportPoolTimeout("release group search", loadError);
          setError(loadError instanceof Error ? loadError.message : String(loadError));
        }
      }

      releaseGroupSearchInFlightRef.current = false;
      const pendingRequest = queuedReleaseGroupSearchRef.current as { artistId: string | null; search: string } | null;
      if (pendingRequest) {
        scheduleReleaseGroupSearch(pendingRequest.artistId, pendingRequest.search);
      }
    })();
  }

  /**
   * The only way to load library data. Loads never overlap, so a stale result
   * cannot overwrite a newer one. Requests arriving mid-load are folded into
   * one follow-up load. A generation request is skipped when that generation
   * is already loaded. The returned promise resolves once a load that started
   * after the request was made has completed (immediately for a generation
   * request, which nobody awaits).
   */
  function requestLibraryLoad(request: LibraryLoadRequest): Promise<void> {
    const sync = catalogSyncRef.current;
    if ("generation" in request) {
      if (!libraryReadyRef.current) {
        frontendLog("debug", "Skipped catalog-reloaded: library not set up yet", {
          generation: request.generation,
        });
        return Promise.resolve();
      }
      sync.wantedGeneration = Math.max(sync.wantedGeneration, request.generation);
    } else {
      sync.forcedRequests += 1;
    }
    const ticket = "force" in request ? sync.forcedRequests : 0;
    const done =
      ticket > 0
        ? new Promise<void>((resolve) => sync.waiters.push({ request: ticket, resolve }))
        : Promise.resolve();
    if (sync.running) {
      frontendLog("debug", "Coalesced library load request into the load in flight", { ...request });
    } else {
      void runLibraryLoads();
    }
    return done;
  }

  async function runLibraryLoads() {
    const sync = catalogSyncRef.current;
    sync.running = true;
    try {
      const pending = () =>
        sync.forcedRequests > sync.servedRequests ||
        sync.wantedGeneration > Math.max(sync.attemptedGeneration, loadedGenerationRef.current);
      while (pending()) {
        const targetGeneration = sync.wantedGeneration;
        const targetRequests = sync.forcedRequests;
        frontendLog("debug", "Loading library data", {
          targetGeneration,
          loaded: loadedGenerationRef.current,
        });
        // loadLibraryData logs and reports its own failures and never rejects.
        // Recording the targets afterwards (not on success) keeps a persistent
        // failure from spinning this loop.
        await loadLibraryDataRef.current();
        sync.attemptedGeneration = targetGeneration;
        sync.servedRequests = targetRequests;
        sync.waiters
          .filter((waiter) => waiter.request <= targetRequests)
          .forEach((waiter) => waiter.resolve());
        sync.waiters = sync.waiters.filter((waiter) => waiter.request > targetRequests);
      }
    } finally {
      sync.running = false;
    }
  }

  async function loadLibraryData(nextArtistId = selectedArtistId, nextSearch = search) {
    try {
      await loadRecordings();
      const artistRows = await loadArtists();
      const resolvedArtistId = nextArtistId && artistRows.some((artist) => artist.id === nextArtistId)
        ? nextArtistId
        : null;
      await loadReleaseGroups(resolvedArtistId, nextSearch);
      await loadAllTags();
      await loadPlaylists();
    } catch (loadError) {
      frontendLog("error", "loadLibraryData failed", { error: errorMessage(loadError) });
      await reportPoolTimeout("loadLibraryData", loadError);
      setError(loadError instanceof Error ? loadError.message : String(loadError));
    }
  }

  async function loadBootstrap() {
    try {
      const [bootstrapResult, currentPlayerState, lastfmStatusResult] = await Promise.all([
        invoke<AppBootstrap>("get_app_bootstrap"),
        invoke<PlayerState>("get_player_state"),
        invoke<LastFmStatus>("get_lastfm_status"),
      ]);
      setBootstrap(bootstrapResult);
      setQueueHistoryLimitInput(String(bootstrapResult.config.queue_history_limit));
      setMusicRootInput(bootstrapResult.config.music_root ?? "");
      setExternalCommands(bootstrapResult.config.external_commands ?? []);
      setPlayerState(currentPlayerState);
      setLastfmStatus(lastfmStatusResult);
    } catch (loadError) {
      await reportPoolTimeout("loadBootstrap", loadError);
      setError(loadError instanceof Error ? loadError.message : String(loadError));
    } finally {
      setIsBootstrapping(false);
    }
  }

  useEffect(() => {
    void loadBootstrap();
  }, []);

  // Background updates are held while the pointer is over the panel;
  // direct user updates pass forceImmediate = true.
  const updateFileIssues = useCallback((newIssues: FileIssue[], forceImmediate = false) => {
    if (areIssuesEqual(newIssues, fileIssuesRef.current)) {
      setPendingFileIssues(null);
    } else if (!forceImmediate && isPointerOverIssuesPanelRef.current) {
      const pending = pendingFileIssuesRef.current;
      if (pending === null || !areIssuesEqual(newIssues, pending)) setPendingFileIssues(newIssues);
    } else {
      setFileIssues(newIssues);
      setPendingFileIssues(null);
    }
  }, []);

  const flushPendingFileIssues = useCallback(() => {
    const pending = pendingFileIssuesRef.current;
    if (pending !== null) {
      setFileIssues(pending);
      setPendingFileIssues(null);
    }
  }, []);

  /**
   * Refetch the issue list. Called when the backend emits `file-issues-changed`,
   * when the panel opens, and once after bootstrap; nothing polls.
   *
   * Single-flight: a request made while a fetch is running queues one follow-up
   * fetch instead of piling requests onto the DB pool. A result that raced with
   * a user mutation is dropped and fetched again once the mutation settles (see
   * `runIssueMutation`). Failures are shown in the panel (`issuesRefreshError`)
   * and logged once per distinct message.
   */
  const refreshFileIssues = useCallback(async (forceImmediate = false) => {
    if (isIssuesRefreshInFlightRef.current) {
      queuedIssuesRefreshRef.current = mergeRefreshRequests(queuedIssuesRefreshRef.current, forceImmediate);
      return;
    }
    isIssuesRefreshInFlightRef.current = true;
    const mutationsAtStart = issueMutationCounterRef.current;
    const panelSession = issuesPanelSessionRef.current;
    try {
      const fetched = await invoke<FileIssue[]>("get_file_issues");
      lastIssuesErrorRef.current = null;
      setIssuesRefreshError(null);
      if (issueMutationCounterRef.current !== mutationsAtStart) {
        console.debug("Discarded a file issues refresh that raced with a mutation");
        // Redo it once no mutation is running; if they have all settled already,
        // nothing else would.
        const redoRef = activeIssueMutationsRef.current > 0 ? refetchIssuesAfterMutationRef : queuedIssuesRefreshRef;
        redoRef.current = mergeRefreshRequests(redoRef.current, forceImmediate);
      } else {
        updateFileIssues(fetched, forceImmediate);
        // Fresh data since this opening of the panel, so a pending reveal can be
        // resolved against it instead of a stale snapshot.
        if (panelSession !== null && panelSession === issuesPanelSessionRef.current) {
          setHasFetchedSinceOpen(true);
        }
      }
    } catch (err) {
      const message = String(err);
      setIssuesRefreshError(message);
      if (message !== lastIssuesErrorRef.current) {
        lastIssuesErrorRef.current = message;
        console.error("Failed to refresh file issues", err);
        await reportPoolTimeout("file issues refresh", err);
      }
    } finally {
      isIssuesRefreshInFlightRef.current = false;
    }
    const queued = queuedIssuesRefreshRef.current;
    if (queued !== null) {
      queuedIssuesRefreshRef.current = null;
      await refreshFileIssues(queued.forceImmediate);
    }
  }, [updateFileIssues]);

  // `mouseleave` doesn't fire when the panel unmounts, so closing resets the
  // hover state itself.
  const closeIssuesPanel = useCallback(() => {
    isPointerOverIssuesPanelRef.current = false;
    setIsIssuesPanelOpen(false);
    setRevealPaths(null);
    flushPendingFileIssues();
  }, [flushPendingFileIssues]);

  const revealFileIssues = useCallback((filePaths: readonly string[]) => {
    setIsIssuesPanelOpen(true);
    setRevealPaths(filePaths);
  }, []);
  const clearRevealPaths = useCallback(() => { setRevealPaths(null); }, []);

  // After bootstrap, load the issue list once. (`bootstrap` itself is replaced
  // by every import-progress poll, so don't depend on it.)
  const hasBootstrap = bootstrap !== null;
  useEffect(() => {
    if (hasBootstrap) void refreshFileIssues();
  }, [hasBootstrap, refreshFileIssues]);

  // Load the issue list when the panel opens. Later changes arrive through
  // `file-issues-changed`.
  useEffect(() => {
    if (!isIssuesPanelOpen) return;
    issuesPanelSessionRef.current = {};
    void refreshFileIssues(true);
    return () => {
      issuesPanelSessionRef.current = null;
      setHasFetchedSinceOpen(false);
    };
  }, [isIssuesPanelOpen, refreshFileIssues]);

  useEffect(() => {
    if (!bootstrap || bootstrap.needs_setup) {
      return;
    }

    void requestLibraryLoad({ force: true });
  }, [bootstrap?.needs_setup]);

  // Always points at the latest render's loadLibraryData (current artist/search),
  // so the long-lived catalog-reloaded listener never loads with stale selections.
  const loadLibraryDataRef = useRef(loadLibraryData);
  loadLibraryDataRef.current = loadLibraryData;
  libraryReadyRef.current = bootstrap !== null && !bootstrap.needs_setup;

  useEffect(() => {
    let isMounted = true;
    const unlistenPromise = listen<{ generation: number }>("catalog-reloaded", (event) => {
      if (isMounted) {
        void requestLibraryLoad({ generation: event.payload.generation });
      }
    });
    return () => {
      isMounted = false;
      void unlistenPromise.then((unlisten) => unlisten());
    };
  }, []);

  useEffect(() => {
    if (!bootstrap || bootstrap.needs_setup) {
      return;
    }

    const timeoutId = window.setTimeout(() => {
      scheduleReleaseGroupSearch(selectedArtistId, search);
    }, 250);

    return () => window.clearTimeout(timeoutId);
  }, [bootstrap?.needs_setup, search, selectedArtistId]);

  useEffect(() => {
    if (!selectedReleaseGroupId) {
      return;
    }

    const stillExists = releaseGroups.some((releaseGroup) => releaseGroup.id === selectedReleaseGroupId);
    if (!stillExists) {
      setSelectedReleaseGroupId(null);
    }
  }, [releaseGroups, selectedReleaseGroupId]);

  useEffect(() => {
    if (!bootstrap || bootstrap.needs_setup) {
      return;
    }

    const isRunning = bootstrap.import_progress.is_running;
    let cancelled = false;
    let timeoutId: number | null = null;

    async function poll() {
      try {
        const progress = await invoke<ImportProgress>("get_import_progress");
        const summary = await invoke<LibrarySummary>("get_library_summary");
        setBootstrap((current) =>
          current
            ? {
                ...current,
                import_progress: progress,
                library_summary: summary,
              }
            : current,
        );

        if (!cancelled) {
          const interval = progress.is_running ? 2000 : 60000;
          timeoutId = window.setTimeout(() => {
            void poll();
          }, interval);
        }
      } catch (pollError) {
        await reportPoolTimeout("import progress poll", pollError);
        setError(pollError instanceof Error ? pollError.message : String(pollError));
        if (!cancelled) {
          timeoutId = window.setTimeout(() => {
            void poll();
          }, 60000);
        }
      }
    }

    const initialInterval = isRunning ? 2000 : 60000;
    timeoutId = window.setTimeout(() => {
      void poll();
    }, initialInterval);

    return () => {
      cancelled = true;
      if (timeoutId !== null) {
        window.clearTimeout(timeoutId);
      }
    };
  }, [bootstrap?.needs_setup, bootstrap?.import_progress.is_running]);

  const recordingsSnapshot = useMemo(() => snapshotOf(recordings), [recordings]);
  useEffect(() => {
    if (recordings.length === 0) {
      return;
    }

    const { recordingsById } = recordingsSnapshot;
    setHistory((current) => filterMapStable(current, (item) => refreshItem(item, recordingsSnapshot)));
    setQueue((current) => mapQueueEntryRecording(current, (item) => refreshItem(item, recordingsSnapshot)));
    setCurrentTrack((current) => (current ? refreshItem(current, recordingsSnapshot) : current));
    setSmartResult((current) => (
      current
        ? {
            ...current,
            recordings: filterMapStable(current.recordings, (recording) => reconcileRecording(recording, recordingsById)),
          }
        : current
    ));
    setContextMenu((current) => (
      current && current.kind === "recording"
        ? {
            ...current,
            recording: reconcileRecording(current.recording, recordingsById),
          }
        : current
    ));
  }, [recordingsSnapshot, currentTrack, queue, history, smartResult]);


  useEffect(() => {
    let isMounted = true;

    async function subscribe() {
      const unlistenState = await listen<PlayerState>("player-state", (event) => {
        if (isMounted) {
          setPlayerState(event.payload);
        }
      });
      const unlistenPosition = await listen<number>("player-position", (event) => {
        if (!isMounted) {
          return;
        }

        setPlayerState((current) => ({
          ...current,
          position_ms: event.payload,
        }));
	      });
	      const unlistenEnded = await listen<TrackEndedEvent>("player-track-ended", (event) => {
        if (!isMounted) {
          return;
        }
        const currentId = currentTrackRef.current?.source.id;
        const started = startedSourceRef.current;
        const startedId = started && started.requested === currentId ? started.actual : undefined;
        if (!endedEventAppliesTo(event.payload.source_id, [currentId, startedId])) {
          frontendLog("info", "Ignored stale player-track-ended event", {
            ended_source_id: event.payload.source_id,
            current_source_id: currentId ?? null,
            started_source_id: startedId ?? null,
            reason: event.payload.reason,
          });
          return;
        }
        if (event.payload.reason === "failed") {
          clearCurrentTrack("track failed");
        } else {
          completeCurrentTrack(event.payload.position_ms, "track ended");
        }
      });
      const unlistenError = await listen<PlayerErrorEvent>("player-error", (event) => {
        if (isMounted) {
          setError(event.payload.message);
        }
      });
      // The backend emits this (coalesced) whenever the issue list may have
      // changed, so the ⚠ count and an open panel stay current without polling.
      const unlistenFileIssues = await listen("file-issues-changed", () => {
        if (isMounted) {
          void refreshFileIssues();
        }
      });
      const unlistenJobUpdate = await listen<{remaining: number; job_type: string}>("job-update", (event) => {
        if (isMounted) {
          setPendingJobs(Math.max(0, event.payload.remaining));
          setCurrentJobType(event.payload.job_type);
        }
      });
      // Newly found corrupt files arrive through `file-issues-changed`.
      const unlistenIntegrity = await listen<{done: number; total: number; damaged: number}>("integrity-progress", (event) => {
        if (!isMounted) return;
        const progress = event.payload;
        setIntegrityProgress(progress.done < progress.total ? progress : null);
      });
      const unlistenLoved = await listen<LastFmLovedStatusEvent>("lastfm-loved-status", (event) => {
        const { loved, source_id, artist, track } = event.payload;
        const current = currentTrackRef.current;
        // currentTrack is set before play(), while the player's source_id lags; require both to agree so a stale lookup is dropped.
        if (!isMounted || loved === null || source_id !== playerSourceIdRef.current || current?.source.id !== source_id) return;
        setCurrentTrackLoved(loved);
        if (loved) {
          // Add under the catalog names the queue rows look up.
          const target = toLoveTarget(current);
          if (target) applyLoveEdit(target.artist, target.title, true);
        } else {
          // Remove the names actually looked up (raw tags). If they differ from
          // the catalog's, this says nothing about the catalog-named entry.
          applyLoveEdit(artist, track, false);
        }
      });

      return () => {
        unlistenState();
        unlistenPosition();
        unlistenEnded();
        unlistenError();
        unlistenFileIssues();
        unlistenJobUpdate();
        unlistenLoved();
        unlistenIntegrity();
      };
    }

    const unsubscribePromise = subscribe();

    return () => {
      isMounted = false;
      void unsubscribePromise.then((unsubscribe) => unsubscribe?.());
    };
  }, [queueHistoryLimit]);

  useEffect(() => {
    if (currentTrack || queue.length === 0 || playerState.status === "loading") {
      return;
    }

    const [nextTrack, ...rest] = queue;
    setCurrentTrack(nextTrack.recording);
    setQueue(rest);
  }, [currentTrack, playerState.status, queue]);

  useEffect(() => {
    if (!autoDj || queue.length > 0) {
      return;
    }
    const playable = recordings.filter((r) => r.primary_source_id !== null);
    if (playable.length === 0) {
      return;
    }

    const pick = pickNextTrack({
      playable,
      queue: queue.map((entry) => entry.recording),
      history,
      currentTrack,
    });

    const pinnedPick = pick ? pinPrimarySource(pick) : null;
    if (pinnedPick) {
      const entry = makeQueueEntry(pinnedPick);
      setQueue((current) => [...current, entry]);
    }
  }, [autoDj, queue, recordings, history, currentTrack]);

  useEffect(() => {
    if (!currentTrack) {
      return;
    }

    setError(null);
    startPlayback(currentTrack.source.id);
  }, [currentTrack?.source.id]);

  useEffect(() => {
    if (!playerState.source_id) {
      setPlayerCoverArt(null);
      setWaveformData(null);
      return;
    }
    void invoke<string | null>("get_cover_art", { sourceId: playerState.source_id }).then(
      (art) => setPlayerCoverArt(art),
      () => setPlayerCoverArt(null),
    );
    void invoke<number[]>("get_waveform", { sourceId: playerState.source_id }).then(
      setWaveformData,
      () => setWaveformData(null),
    );
  }, [playerState.source_id]);

  // Load the loved-tracks list once logged in; while it isn't loaded, each track change retries.
  const isLovedListLoaded = lovedList.status === "loaded";
  useEffect(() => {
    if (!lastfmStatus?.logged_in) {
      // Logout: ignore any in-flight result and forget everything fetched or recorded.
      loveLoadGenerationRef.current += 1;
      loveLoadInFlightRef.current = false;
      pendingLoveEditsRef.current = [];
      setLovedList({ status: "loading" });
      return;
    }
    if (isLovedListLoaded || loveLoadInFlightRef.current) return;
    loveLoadInFlightRef.current = true;
    const generation = loveLoadGenerationRef.current;
    invoke<LovedTrack[]>("lastfm_get_loved_tracks").then(
      (tracks) => {
        if (generation !== loveLoadGenerationRef.current) return;
        loveLoadInFlightRef.current = false;
        const edits = pendingLoveEditsRef.current ?? [];
        pendingLoveEditsRef.current = null;
        setLovedList({ status: "loaded", keys: applyTrackEdits(buildTrackSet(tracks), edits) });
      },
      (e) => {
        if (generation !== loveLoadGenerationRef.current) return;
        loveLoadInFlightRef.current = false;
        console.error("Failed to load Last.fm loved tracks; queue hearts are hidden until a retry succeeds", e);
        setLovedList({ status: "failed", message: e instanceof Error ? e.message : String(e) });
      },
    );
  }, [lastfmStatus?.logged_in, isLovedListLoaded, playerState.source_id]);

  // Reset loved status on track change; backend emits lastfm-loved-status with the actual value.
  useEffect(() => {
    if (!lastfmStatus?.logged_in) return;
    setCurrentTrackLoved(false);
  }, [playerState.source_id, lastfmStatus?.logged_in]);

  // Draw waveform on canvas whenever data, position, or container size changes.
  useEffect(() => {
    const canvas = waveformCanvasRef.current;
    const container = waveformContainerRef.current;
    if (!canvas || !container || !waveformData || waveformData.length === 0) {
      return;
    }

    let animFrameId: number;

    function draw() {
      const dpr = window.devicePixelRatio || 1;
      const canvas = waveformCanvasRef.current;
      const container = waveformContainerRef.current;
      const data = waveformData;
      if (!canvas || !container || !data || data.length === 0) return;
      const rect = container.getBoundingClientRect();
      const w = rect.width;
      const h = rect.height;
      if (w <= 0 || h <= 0) return;

      // Resize canvas backing store only when needed (avoids flicker)
      if (canvas.width !== Math.round(w * dpr) || canvas.height !== Math.round(h * dpr)) {
        canvas.width = Math.round(w * dpr);
        canvas.height = Math.round(h * dpr);
        canvas.style.width = `${w}px`;
        canvas.style.height = `${h}px`;
      }

      const ctx = canvas.getContext("2d");
      if (!ctx) return;

      ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
      ctx.clearRect(0, 0, w, h);

      // Calculate the split point for played vs unplayed
      const playRatio = activeDurationMs > 0
        ? Math.min(playerState.position_ms / activeDurationMs, 1)
        : 0;
      const splitX = w * playRatio;

      const barWidth = w / data.length;
      const midY = h / 2;
      const maxBarHeight = Math.max(h * 0.85, 2);

      // Draw dim (unplayed) portion first — full waveform in dim color
      ctx.fillStyle = "rgba(143, 165, 194, 0.25)";
      for (let i = 0; i < data.length; i++) {
        const barHeight = Math.max(data[i] * maxBarHeight, 1);
        const x = i * barWidth;
        ctx.fillRect(x, midY - barHeight / 2, Math.max(1, barWidth - 1), barHeight);
      }

      // Draw bright (played) portion on top — clipped to the left of splitX
      ctx.save();
      ctx.beginPath();
      ctx.rect(0, 0, splitX, h);
      ctx.clip();

      ctx.fillStyle = "#efb15a";
      for (let i = 0; i < data.length; i++) {
        const barHeight = Math.max(data[i] * maxBarHeight, 1);
        const x = i * barWidth;
        ctx.fillRect(x, midY - barHeight / 2, Math.max(1, barWidth - 1), barHeight);
      }

      ctx.restore();
    }

    const resizeObserver = new ResizeObserver(() => {
      cancelAnimationFrame(animFrameId);
      animFrameId = requestAnimationFrame(draw);
    });
    resizeObserver.observe(container);

    // Initial draw
    animFrameId = requestAnimationFrame(draw);

    return () => {
      cancelAnimationFrame(animFrameId);
      resizeObserver.disconnect();
    };
  }, [waveformData, playerState.position_ms, activeDurationMs]);

  // Keep refs in sync so stale-closure callbacks (e.g. player-track-ended listener)
  // always see the latest value.
  currentTrackRef.current = currentTrack;
  const playerLoveTarget = currentTrack ? toLoveTarget(currentTrack) : null;
  // Single effective loved state for the player's heart and the now-playing row, so they can't disagree.
  const nowPlayingLoved = currentTrack !== null && (currentTrackLoved || hasTrack(lovedKeys, currentTrack.artist_credit_name, currentTrack.title));
  playerSourceIdRef.current = playerState.source_id;

  /**
   * Apply the UI transition for a finished track synchronously (so a newer
   * track started meanwhile is never clobbered), then record the play and
   * refresh the library in the background.
   */
  function completeCurrentTrack(positionMs: number | undefined, reason: ClearReason) {
    const finishedTrack = currentTrackRef.current;
    if (finishedTrack) {
      setHistory((current) => [finishedTrack, ...current].slice(0, queueHistoryLimit));
    }
    clearCurrentTrack(reason);
    if (finishedTrack) {
      void recordPlayAndRefresh(finishedTrack, positionMs ?? playerState.position_ms);
    }
  }

  /** Background bookkeeping after a track finishes; never touches the current track or reloads the library itself. */
  async function recordPlayAndRefresh(finishedTrack: QueueItem, playedMs: number) {
    const sourceId = finishedTrack.source.id;
    try {
      await invoke("record_play_history", {
        input: { source_id: sourceId, duration_played_ms: playedMs },
      });
    } catch (recordError) {
      frontendLog("error", "record_play_history failed", {
        source_id: sourceId,
        duration_played_ms: playedMs,
        error: errorMessage(recordError),
      });
      setError(errorMessage(recordError));
    }
    // The backend reloads its catalog when the play is recorded and announces
    // it with `catalog-reloaded`, which refreshes the library.
  }

  /** The single place that asks the backend to play a source. */
  function startPlayback(sourceId: string) {
    void invoke<PlayStarted>("play", { request: { source_id: sourceId } }).then((started) => {
      if (currentTrackRef.current?.source.id === sourceId) {
        startedSourceRef.current = { requested: sourceId, actual: started.source_id };
      }
    }, (playError: unknown) => {
      const stillCurrent = currentTrackRef.current?.source.id === sourceId;
      frontendLog("error", "play invoke failed", {
        source_id: sourceId,
        still_current: stillCurrent,
        error: errorMessage(playError),
      });
      setError(errorMessage(playError));
      // A late failure for a track that's already been replaced must not clear the newer one.
      if (stillCurrent) {
        clearCurrentTrack("play error");
      }
    });
  }

  function clearCurrentTrack(reason: ClearReason) {
    frontendLog("info", "Clearing current track", {
      reason,
      source_id: currentTrackRef.current?.source.id ?? null,
      player_source_id: playerSourceIdRef.current,
    });
    setCurrentTrack(null);
    setPlayerState((current) => ({
      ...current,
      position_ms: 0,
      duration_ms: null,
      status: "stopped",
      recording_id: null,
      source_id: null,
    }));
  }

  async function handleWizardSubmit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    setIsSubmittingWizard(true);
    setError(null);

    try {
      const config = await invoke<AppConfig>("complete_initial_setup", {
        request: { music_root: wizardPath },
      });
      const summary = await invoke<LibrarySummary>("get_library_summary");
      const progress = await invoke<ImportProgress>("get_import_progress");
      setBootstrap({
        needs_setup: false,
        config,
        import_progress: progress,
        library_summary: summary,
      });
      setQueueHistoryLimitInput(String(config.queue_history_limit));
      await requestLibraryLoad({ force: true });
    } catch (submitError) {
      setError(submitError instanceof Error ? submitError.message : String(submitError));
    } finally {
      setIsSubmittingWizard(false);
    }
  }

  async function handleRescan() {
    setError(null);
    try {
      const progress = await invoke<ImportProgress>("trigger_library_scan");
      setBootstrap((current) =>
        current
          ? {
              ...current,
              import_progress: progress,
            }
          : current,
      );
    } catch (scanError) {
      setError(scanError instanceof Error ? scanError.message : String(scanError));
    }
  }

  async function handleRescanAll() {
    setError(null);
    try {
      await invoke("rescan_all_sources");
    } catch (scanError) {
      setError(scanError instanceof Error ? scanError.message : String(scanError));
    }
  }

  async function handleRescanFolder() {
    setError(null);
    try {
      const folder = await openDialog({
        directory: true,
        multiple: false,
        defaultPath: bootstrap?.config.music_root ?? undefined,
        title: "Rescan folder",
      });
      if (folder === null) return;
      await invoke("rescan_folder", { path: folder });
    } catch (scanError) {
      setError(errorMessage(scanError));
    }
  }

  async function saveQueueSettings() {
    const parsed = Number.parseInt(queueHistoryLimitInput, 10);
    if (!Number.isFinite(parsed) || parsed < 1) {
      setError("Queue history limit must be at least 1.");
      return;
    }

    setIsSavingQueueSettings(true);
    setError(null);

    try {
      const config = await invoke<AppConfig>("update_queue_settings", {
        update: { queue_history_limit: parsed },
      });
      setBootstrap((current) =>
        current
          ? {
              ...current,
              config,
            }
          : current,
      );
      setHistory((current) => current.slice(0, config.queue_history_limit));
    } catch (saveError) {
      setError(saveError instanceof Error ? saveError.message : String(saveError));
    } finally {
      setIsSavingQueueSettings(false);
    }
  }

  async function saveMusicRoot() {
    setIsSavingMusicRoot(true);
    setError(null);
    try {
      const config = await invoke<AppConfig>("set_music_root", { path: musicRootInput });
      setBootstrap((current) => current ? { ...current, config } : current);
    } catch (saveError) {
      setError(saveError instanceof Error ? saveError.message : String(saveError));
    } finally {
      setIsSavingMusicRoot(false);
    }
  }

  async function saveExternalCommands(cmds: ExternalCommand[]) {
    try {
      const config = await invoke<AppConfig>("save_external_commands", { commands: cmds });
      setExternalCommands(config.external_commands ?? []);
      setBootstrap((current) => current ? { ...current, config } : current);
    } catch (saveError) {
      setError(saveError instanceof Error ? saveError.message : String(saveError));
    }
  }

  async function handleSpawnExternalCommand(template: string, filePath: string) {
    try {
      await invoke("spawn_external_command", { template, filePath });
    } catch (spawnError) {
      setError(spawnError instanceof Error ? spawnError.message : String(spawnError));
    }
  }

  async function handleRescanSource(path: string) {
    try {
      setError(null);
      await invoke("rescan_source", { path });
    } catch (rescanError) {
      await reportPoolTimeout("source rescan", rescanError);
      setError(rescanError instanceof Error ? rescanError.message : String(rescanError));
    }
    // A rescan that changes anything makes the backend reload and announce its
    // catalog (`catalog-reloaded`), which refreshes the library. A rejected
    // rescan changes nothing, so there is nothing to refresh.
  }

  async function handleFileIssue(path: string, existingNote: string | null) {
    const note = window.prompt(existingNote === null ? "Describe the file issue:" : "Edit the file issue:", existingNote ?? "");
    if (note === null) return;
    if (!note.trim() && existingNote === null) return;
    await runIssueMutation(`${existingNote === null ? "record" : "edit"} file issue for ${path}`, async () => {
      if (note.trim()) {
        await invoke("set_source_file_issue", { filePath: path, note });
      } else {
        await invoke("clear_source_file_issue", { filePath: path });
      }
      updateFileIssues(await invoke<FileIssue[]>("get_file_issues"), true);
    });
  }

  async function handleClearFileIssue(path: string) {
    await runIssueMutation(`clear file issue for ${path}`, async () => {
      await invoke("clear_source_file_issue", { filePath: path });
      updateFileIssues(await invoke<FileIssue[]>("get_file_issues"), true);
    });
  }

  async function handleRescanSources(paths: string[]) {
    try {
      setError(null);
      await invoke("rescan_sources", { paths });
    } catch (rescanError) {
      await reportPoolTimeout("source rescan", rescanError);
      setError(rescanError instanceof Error ? rescanError.message : String(rescanError));
    }
    // A rescan that changes anything makes the backend reload and announce its
    // catalog (`catalog-reloaded`), which refreshes the library. A rejected
    // rescan changes nothing, so there is nothing to refresh.
  }

  async function handleRescanArtist(artistId: string) {
    try {
      setError(null);
      await invoke("rescan_sources_for_artist", { artistId });
    } catch (rescanError) {
      await reportPoolTimeout("source rescan", rescanError);
      setError(rescanError instanceof Error ? rescanError.message : String(rescanError));
    }
    // A rescan that changes anything makes the backend reload and announce its
    // catalog (`catalog-reloaded`), which refreshes the library. A rejected
    // rescan changes nothing, so there is nothing to refresh.
  }

  async function handleRescanRecording(recordingId: string) {
    try {
      setError(null);
      await invoke("rescan_sources_for_recording", { recordingId });
    } catch (rescanError) {
      await reportPoolTimeout("source rescan", rescanError);
      setError(rescanError instanceof Error ? rescanError.message : String(rescanError));
    }
    // A rescan that changes anything makes the backend reload and announce its
    // catalog (`catalog-reloaded`), which refreshes the library. A rejected
    // rescan changes nothing, so there is nothing to refresh.
  }

  async function handleRescanReleaseGroup(releaseGroupId: string) {
    try {
      setError(null);
      await invoke("rescan_sources_for_release_group", { releaseGroupId });
    } catch (rescanError) {
      await reportPoolTimeout("source rescan", rescanError);
      setError(rescanError instanceof Error ? rescanError.message : String(rescanError));
    }
    // A rescan that changes anything makes the backend reload and announce its
    // catalog (`catalog-reloaded`), which refreshes the library. A rejected
    // rescan changes nothing, so there is nothing to refresh.
  }

  function openRecordingContextMenu(e: React.MouseEvent, recording: RecordingRow) {
    e.preventDefault();
    const path = recording.primary_source_path ?? recording.source_paths[0];
    setContextMenu({ kind: "recording", x: e.clientX, y: e.clientY, path: path ?? "", recording });
  }

  function openEntitySourceContextMenu(e: React.MouseEvent, filePath: string, recordingId: string | null = null) {
    e.preventDefault();
    setContextMenu({ kind: "source", x: e.clientX, y: e.clientY, path: filePath, recording_id: recordingId });
  }

  function openQueueSourceContextMenu(e: React.MouseEvent, item: QueueItem) {
    const path = item.source.file_path;
    if (path) openEntitySourceContextMenu(e, path, item.id);
    else openRecordingContextMenu(e, item);
  }

  function recordingDetailsMenuItems(recordingId: string) {
    return (
      <>
        <li>
          <button
            className="ctx-menu-item"
            type="button"
            onClick={() => {
              dispatchNav({ type: "navigate", nav: { type: "recording", id: recordingId } });
              setContextMenu(null);
            }}
          >
            View details
          </button>
        </li>
        <li className="ctx-menu-divider" />
      </>
    );
  }

  function manualFileIssue(path: string): string | null {
    return (issuesByPath.get(path) ?? []).find((issue) => issue.kind === "manual")?.message ?? null;
  }

  function enqueueRecording(recording: RecordingRow) {
    const item = pinPrimarySource(recording);
    if (!item) {
      setError(`No playable local file is available for "${recording.title}".`);
      return;
    }
    enqueueItem(item);
  }

  function enqueueItem(item: QueueItem) {
    setError(null);
    if (!currentTrack && playerState.status === "stopped") {
      setCurrentTrack(item);
      return;
    }

    const entry = makeQueueEntry(item);
    setQueue((current) => [...current, entry]);
  }

  /** Pin a library recording to one of its sources, reporting an error if unknown. */
  function pinLibrarySource(recordingId: string, sourceId: string | null, label: string): QueueItem | null {
    const recording = recordings.find((r) => r.id === recordingId);
    const item = recording ? pinSource(recording, sourceId) : null;
    if (!item) {
      setError(`No playable source available for "${label}".`);
    }
    return item;
  }

  function removeFromQueue(index: number) {
    setQueue((current) => current.filter((_, i) => i !== index));
  }

  // Stable key of the entry being dragged, or null when no drag is active. A key
  // (not a recording id, index, or object reference) identifies the exact entry
  // across duplicates and survives the queue shifting (auto-advance) and being
  // reconciled (fresh objects) mid-drag.
  const dragRef = useRef<string | null>(null);
  // Key of the entry currently hovered during a drag. `dragOverRef` is read
  // synchronously at drop time; `dragOverKey` state just drives the hover styling.
  const dragOverRef = useRef<string | null>(null);
  const [dragOverKey, setDragOverKey] = useState<string | null>(null);
  const queueListRef = useRef<HTMLOListElement>(null);
  // What the Timeline showed at the last commit, so the effect below can tell
  // which entry is new. Keyed on source id rather than the `currentTrack`
  // object, which reconciliation and rating updates replace without the
  // playing song changing.
  const timelineSnapshotRef = useRef<{ currentSourceId: string | null; queueKeys: ReadonlySet<string> }>({
    currentSourceId: null,
    queueKeys: new Set(),
  });

  // Scroll the Timeline to show what just changed: the now-playing entry when
  // the playing song changes (this wins if songs were also enqueued in the same
  // commit), otherwise the last newly enqueued entry. Skipped while the pointer
  // is over the Timeline's list (the user may be reading history; the header's
  // Pomodoro / Auto DJ buttons deliberately don't count) or while an entry
  // that is still queued is being dragged. A drag whose entry left the queue
  // (auto-advance unmounted it, so onDragEnd never ran) doesn't count.
  useEffect(() => {
    const previous = timelineSnapshotRef.current;
    const currentSourceId = currentTrack?.source.id ?? null;
    timelineSnapshotRef.current = { currentSourceId, queueKeys: new Set(queue.map((entry) => entry.key)) };

    const list = queueListRef.current;
    const dragKey = dragRef.current;
    if (
      !list ||
      list.matches(":hover") ||
      (dragKey !== null && queue.some((entry) => entry.key === dragKey))
    ) {
      return;
    }
    const findTarget = (): Element | null => {
      if (currentSourceId !== null && currentSourceId !== previous.currentSourceId) {
        return list.querySelector(".queue-now-playing");
      }
      const addedKey = lastAddedEntryKey(previous.queueKeys, queue);
      return addedKey === null ? null : list.querySelector(`[data-queue-key="${CSS.escape(addedKey)}"]`);
    };
    findTarget()?.scrollIntoView({ block: "nearest", behavior: "smooth" });
  }, [currentTrack, queue]);

  // Reorder the queue by moving the entry with `fromKey` to `overKey`. Resolved
  // inside the functional updater against the latest committed queue (not a
  // render-closure snapshot), so a mid-drag shift can't leave `from` pointing at
  // the wrong element.
  function moveQueueItemByKey(fromKey: string, overKey: string | null, dropKind: DropKind) {
    setQueue((current) => moveEntryByKey(current, fromKey, overKey, dropKind));
  }

  async function handlePauseResume() {
    if (!currentTrack) {
      if (queue.length > 0) {
        const [nextTrack, ...rest] = queue;
        setCurrentTrack(nextTrack.recording);
        setQueue(rest);
      }
      return;
    }

    try {
      if (playerState.status === "playing") {
        setPlayerState((current) => ({ ...current, status: "paused" }));
        await invoke<PlayerState>("pause");
      } else {
        setPlayerState((current) => ({ ...current, status: "loading" }));
        await invoke<PlayerState>("resume");
      }
    } catch (playbackError) {
      setError(playbackError instanceof Error ? playbackError.message : String(playbackError));
    }
  }

  async function handleSkipBack() {
    // If more than 3 s in, just restart the current track
    if (playerState.position_ms >= 3000 || history.length === 0) {
      void handleSeek(0);
      return;
    }
    const [prev, ...restHistory] = history;
    setHistory(restHistory);
    if (currentTrack) {
      const entry = makeQueueEntry(currentTrack);
      setQueue((current) => [entry, ...current]);
    }
    try {
      await invoke<PlayerState>("stop");
    } catch { /* engine may already be stopped */ }
    setCurrentTrack(prev);
  }

  async function handleSkip() {
    const skippedSourceId = currentTrackRef.current?.source.id;
    const skippedPositionMs = playerState.position_ms;
    try {
      await invoke<PlayerState>("stop");
    } catch (stopError) {
      setError(errorMessage(stopError));
    }
    // The track may have ended (and been replaced) during the await; don't skip its successor.
    if (currentTrackRef.current?.source.id !== skippedSourceId) {
      frontendLog("info", "Skip superseded: current track changed while stopping", {
        skipped_source_id: skippedSourceId ?? null,
        current_source_id: currentTrackRef.current?.source.id ?? null,
      });
      return;
    }
    completeCurrentTrack(skippedPositionMs, "skip");
  }

  async function handleSeek(nextPositionMs: number) {
    try {
      setPlayerState((current) => ({
        ...current,
        position_ms: nextPositionMs,
      }));
      await invoke<PlayerState>("seek", {
        request: { position_ms: nextPositionMs },
      });
    } catch (seekError) {
      setError(seekError instanceof Error ? seekError.message : String(seekError));
    }
  }

  async function handleSplitConfirm() {
    if (splitModal.phase !== "ready" || splitModal.selectedSourceIds.size === 0) return;
    const { data, selectedSourceIds, requestId } = splitModal;
    const sourceIdsToMove = Array.from(selectedSourceIds);
    splitDispatch({ type: "submit" });
    try {
      const newId = await invoke<string>("split_recording", {
        recordingId: data.id,
        sourceIdsToMove,
      });
      splitDispatch({ type: "submitOk", requestId });
      await requestLibraryLoad({ force: true });
      dispatchNav({ type: "navigate", nav: { type: "recording", id: newId } });
    } catch (e) {
      splitDispatch({ type: "submitErr", requestId, error: e instanceof Error ? e.message : String(e) });
    }
  }

  async function handleVolumeChange(nextVolume: number) {
    try {
      setPlayerState((current) => ({
        ...current,
        volume: nextVolume,
      }));
      await invoke<PlayerState>("set_volume", {
        request: { volume: nextVolume },
      });
    } catch (volumeError) {
      setError(volumeError instanceof Error ? volumeError.message : String(volumeError));
    }
  }

  async function handleNormalizationToggle() {
    const next = !playerState.normalization_enabled;
    try {
      setPlayerState((current) => ({
        ...current,
        normalization_enabled: next,
      }));
      await invoke<PlayerState>("set_normalization_enabled", { enabled: next });
    } catch (normError) {
      setError(normError instanceof Error ? normError.message : String(normError));
    }
  }

  // Latest displayed state, so the rating callback stays referentially stable
  // (keeping memo(RatingStars) effective) while still seeing fresh values.
  const latestRef = useRef({ recordings, currentTrack, queue, history });
  latestRef.current = { recordings, currentTrack, queue, history };

  const handleRate = useCallback((sourceId: string, stars: number | null) => {
    void updateSourceRating(sourceId, stars);
  // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  /** Love or unlove `track` on Last.fm. Safe to call for any row; see LoveTarget. */
  const toggleLove = useCallback(async (track: LoveTarget, currentlyLoved: boolean) => {
    const { command, nextLoved } = loveToggleAction(currentlyLoved);
    const setPending = (pending: boolean) =>
      setLovePending((prev) => withTrack(prev, track.artist, track.title, pending));
    setPending(true);
    try {
      await invoke(command, { request: { artist: track.artist, track: track.title } });
      // Keyed to the requested track, so it applies even if playback moved on.
      applyLoveEdit(track.artist, track.title, nextLoved);
      // Update the player's heart if the playing track has the same name, even as a different recording.
      const current = currentTrackRef.current;
      if (current && sameTrack(current.artist_credit_name, current.title, track.artist, track.title)) {
        setCurrentTrackLoved(nextLoved);
      }
    } catch (e) {
      console.error(`Last.fm ${command} failed`, { artist: track.artist, title: track.title, command }, e);
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setPending(false);
    }
  }, [applyLoveEdit]);

  /** Love toggle for a queue row; passes primitives only so the memoized heart skips re-renders. */
  const renderQueueHeart = (track: QueueItem, loved = hasTrack(lovedKeys, track.artist_credit_name, track.title)) => (
    <QueueLovedHeart
      artist={track.artist_credit_name}
      title={track.title}
      enabled={lovedKeys !== null}
      loved={loved}
      pending={hasTrack(lovePending, track.artist_credit_name, track.title)}
      onToggle={toggleLove}
    />
  );

  async function handleSaveLastfmCredentials() {
    if (isSavingLastfmCredentials) return;
    setIsSavingLastfmCredentials(true);
    try {
      await invoke("save_lastfm_credentials", {
        apiKey: lastfmApiKeyInput.trim(),
        sharedSecret: lastfmSharedSecretInput.trim(),
      });
      setLastfmStatus((prev) => prev ? { ...prev, configured: true } : { configured: true, logged_in: false, username: null });
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setIsSavingLastfmCredentials(false);
    }
  }

  async function handleLastfmConnect() {
    if (isLastfmConnecting) return;
    setIsLastfmConnecting(true);
    try {
      const { url } = await invoke<{ url: string }>("lastfm_get_auth_url");
      setLastfmAuthUrl(url);
      await openUrl(url);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setIsLastfmConnecting(false);
    }
  }

  async function handleLastfmCompleteAuth() {
    if (isLastfmCompleting) return;
    setIsLastfmCompleting(true);
    try {
      const username = await invoke<string>("lastfm_complete_auth");
      setLastfmStatus({ configured: true, logged_in: true, username });
      setLastfmAuthUrl(null);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setIsLastfmCompleting(false);
    }
  }

  async function handleLastfmDisconnect() {
    try {
      await invoke("lastfm_disconnect");
      setLastfmStatus({ configured: false, logged_in: false, username: null });
      setLastfmAuthUrl(null);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    }
  }

  // The source's current own rating, wherever it is displayed. Used to roll
  // back on error.
  function findSourceRating(sourceId: string): number | null {
    const { recordings, currentTrack, queue, history } = latestRef.current;
    const pinned = [currentTrack, ...queue.map((entry) => entry.recording), ...history]
      .find((item) => item?.source.id === sourceId);
    if (pinned) {
      return pinned.source.rating;
    }
    return recordings.flatMap((r) => r.sources).find((src) => src.id === sourceId)?.rating ?? null;
  }

  async function updateSourceRating(sourceId: string, stars: number | null) {
    const ratingKey = `source:${sourceId}`;
    const previousRating = findSourceRating(sourceId);
    setRatingKeyInFlight(ratingKey);
    // Functional updaters, so unrelated concurrent changes (enqueues,
    // auto-advance) survive both the optimistic update and a rollback.
    const applyEverywhere = (value: number | null) => {
      const row = (recording: RecordingRow) => applySourceRating(recording, sourceId, value);
      const item = (queued: QueueItem) => applySourceRatingToItem(queued, sourceId, value);
      setRecordings((current) => current.map(row));
      setHistory((current) => current.map(item));
      setQueue((current) => mapQueueEntryRecording(current, item));
      setCurrentTrack((current) => (current ? item(current) : current));
      setSmartResult((current) =>
        current ? { ...current, recordings: current.recordings.map(row) } : current,
      );
    };
    applyEverywhere(stars);

    try {
      const updateResult = await invoke<RecordingRatingUpdateResult>("set_source_rating", {
        request: { source_id: sourceId, stars },
      });
      // Reconcile the recording's displayed rating with the server's computed average
      setRecordings((current) => applyAggregateRatings(current, [updateResult.recording]));
      setHistory((current) => applyAggregateRatings(current, [updateResult.recording]));
      setQueue((current) =>
        mapQueueEntryRecording(current, (recording) => applyAggregateRating(recording, updateResult.recording)),
      );
      setCurrentTrack((current) =>
        current ? applyAggregateRating(current, updateResult.recording) : current,
      );
      setArtists((current) => applyAggregateRatings(current, updateResult.artists));
      setReleaseGroups((current) => applyAggregateRatings(current, updateResult.release_groups));
      // Refresh predicted ratings for recordings sharing an artist or album
      // with the rated track (e.g. other tracks on the same album).
      if (updateResult.affected_recordings.length > 0) {
        const predictedById = new Map(
          updateResult.affected_recordings.map((update) => [update.id, update.rating] as const),
        );
        setRecordings((current) => applyPredictedRatings(current, updateResult.affected_recordings));
        setHistory((current) => applyPredictedRatings(current, updateResult.affected_recordings));
        setQueue((current) =>
          mapQueueEntryRecording(current, (recording) => applyPredictedRating(recording, predictedById)),
        );
        setCurrentTrack((current) =>
          current ? applyPredictedRating(current, predictedById) : current,
        );
        setSmartResult((current) =>
          current
            ? {
                ...current,
                recordings: applyPredictedRatings(current.recordings, updateResult.affected_recordings),
              }
            : current,
        );
      }
    } catch (ratingError) {
      applyEverywhere(previousRating);
      setError(ratingError instanceof Error ? ratingError.message : String(ratingError));
    } finally {
      setRatingKeyInFlight((current) => (current === ratingKey ? null : current));
    }
  }

  async function deleteBackup(backupPath: string) {
    setDeletingBackups((prev) => new Set(prev).add(backupPath));
    try {
      await runIssueMutation(`delete backup file ${backupPath}`, async () => {
        await invoke("delete_backup_file", { backupPath });
        removeFileIssues((fi) => fi.backup_path === backupPath);
      });
    } finally {
      setDeletingBackups((prev) => { const n = new Set(prev); n.delete(backupPath); return n; });
    }
  }

  function playIssueFile(issue: FileIssue) {
    playSourceFromStart(issue.source_id, issue.file_path, "Play from File Issues panel");
  }

  /** Start one specific library source from the beginning, identified by id and/or file path. */
  function playSourceFromStart(sourceId: string | undefined, filePath: string, context: string) {
    // Match by id first; fall back to the path only when there is no id or it isn't found.
    const byId = sourceId === undefined ? undefined : recordings.find((r) => r.sources.some((src) => src.id === sourceId));
    const owner = byId ?? recordings.find((r) => r.source_paths.includes(filePath));
    const ownerSourceId = owner?.sources.find(
      (src) => (byId ? src.id === sourceId : src.file_path === filePath)
    )?.id ?? null;
    const targetTrack = owner ? pinSource(owner, ownerSourceId) : null;
    if (!targetTrack) {
      setError(`"${filePath}" is not in the library.`);
      return;
    }

    if (currentTrack) {
      setHistory((prev) => [currentTrack, ...prev].slice(0, queueHistoryLimit));
    }
    frontendLog("info", context, {
      file_path: filePath,
      source_id: targetTrack.source.id,
      previous_source_id: currentTrack?.source.id ?? null,
    });
    setCurrentTrack(targetTrack);
    // The currentTrack?.source.id effect issues the play. It won't re-fire for
    // the same source, so restart that one explicitly.
    if (currentTrack?.source.id === targetTrack.source.id) {
      startPlayback(targetTrack.source.id);
    }
  }

  // The player position re-renders App about 4x a second, so FileIssueList is
  // memoized and gets one stable actions object whose methods delegate to the
  // latest handlers through this ref.
  const latestIssueActions: FileIssueListActions = {
    onContextMenu: (e, filePath) => openEntitySourceContextMenu(
      e,
      filePath,
      recordings.find((r) => r.source_paths.includes(filePath))?.id ?? null,
    ),
    onClearManual: (filePath) => { void handleClearFileIssue(filePath); },
    onRelinkMissing: openRelink,
    onRemoveMissing: openRemoveMissing,
    onReplaceCorrupt: openReplaceCorrupt,
    onOpenMerge: openMerge,
    onPlayFile: playIssueFile,
    onDeleteBackup: (backupPath) => { void deleteBackup(backupPath); },
  };
  const issueActionsRef = useRef(latestIssueActions);
  issueActionsRef.current = latestIssueActions;
  const issueActions = useMemo<FileIssueListActions>(() => ({
    onContextMenu: (e, filePath) => issueActionsRef.current.onContextMenu(e, filePath),
    onClearManual: (filePath) => issueActionsRef.current.onClearManual(filePath),
    onRelinkMissing: (issue) => issueActionsRef.current.onRelinkMissing(issue),
    onRemoveMissing: (issue) => issueActionsRef.current.onRemoveMissing(issue),
    onReplaceCorrupt: (issue) => issueActionsRef.current.onReplaceCorrupt(issue),
    onOpenMerge: (filePath) => issueActionsRef.current.onOpenMerge(filePath),
    onPlayFile: (issue) => issueActionsRef.current.onPlayFile(issue),
    onDeleteBackup: (backupPath) => issueActionsRef.current.onDeleteBackup(backupPath),
  }), []);

  const contextMenuRef = useRef<HTMLUListElement>(null);
  // Measure before paint and nudge the menu back inside the viewport.
  useLayoutEffect(() => {
    const el = contextMenuRef.current;
    if (!contextMenu || !el) return;
    const rect = el.getBoundingClientRect();
    const { left, top } = clampMenuPosition({
      x: contextMenu.x,
      y: contextMenu.y,
      menuWidth: rect.width,
      menuHeight: rect.height,
      viewportWidth: window.innerWidth,
      viewportHeight: window.innerHeight,
    });
    el.style.left = `${left}px`;
    el.style.top = `${top}px`;
  }, [contextMenu]);

  if (isBootstrapping) {
    return <main className="loading-screen">Loading thmp5…</main>;
  }

  if (bootstrap?.needs_setup) {
    return (
      <main className="wizard-shell">
        <section className="wizard-card">
          <p className="eyebrow">First-time setup</p>
          <h1>Point thmp5 at your music library</h1>
          <p className="wizard-copy">
            Enter the root folder of your library. Once you submit it, the app
            switches straight to the main UI and starts scanning that folder in
            the background.
          </p>

          {error ? <div className="error-banner">{error}</div> : null}

          <form className="wizard-form" onSubmit={handleWizardSubmit}>
            <label className="input-label" htmlFor="music-root">
              Music library root
            </label>
            <input
              id="music-root"
              className="path-input"
              onChange={(event) => setWizardPath(event.currentTarget.value)}
              placeholder="/home/user/Music"
              value={wizardPath}
            />

            <button className="primary-button" disabled={isSubmittingWizard} type="submit">
              {isSubmittingWizard ? "Starting scan..." : "Start importing"}
            </button>
          </form>
        </section>
      </main>
    );
  }

  const fingerprintCores = Math.min(6, Math.max(2, navigator.hardwareConcurrency ?? 4));
  const contextMenuPath = contextMenu && (contextMenu.kind === "recording" || contextMenu.kind === "source")
    ? contextMenu.path
    : null;

  return (
    <main className="app-shell">
      <section className="topbar">
        {playerCoverArt ? (
          <img alt="Album art" className="topbar-art" src={playerCoverArt} />
        ) : (
          <div className="topbar-art topbar-art-placeholder" />
        )}

        <div className="transport-controls">
          <button
            className="transport-btn"
            disabled={history.length === 0 && playerState.position_ms < 3000}
            onClick={() => { void handleSkipBack(); }}
            title="Previous"
            type="button"
          >⏮</button>
          <button
            className="transport-btn transport-btn-play"
            onClick={handlePauseResume}
            title={isPlaying ? "Pause" : "Play"}
            type="button"
          >
            {playerState.status === "loading" ? "…" : isPlaying ? "⏸" : "▶"}
          </button>
          <button
            className="transport-btn"
            disabled={!currentTrack}
            onClick={() => { void handleSkip(); }}
            title="Skip"
            type="button"
          >⏭</button>
        </div>

        <div className="now-playing-block" ref={waveformContainerRef}>
          <canvas className="waveform-canvas" ref={waveformCanvasRef} />
          <div className="now-playing-meta">
            <div className="now-playing-text">
              <div className="now-playing-title">
                {currentTrack?.title ?? "Nothing playing"}
              </div>
              <div className="now-playing-sub">
                {currentTrack
                  ? [currentTrack.artist_credit_name, currentTrack.releases[0]?.release_group_title ?? null]
                      .filter(Boolean)
                      .join(" · ")
                  : "Queue a track from the library"}
              </div>
            </div>
            <div style={{ flex: 1 }} />
            {currentTrack ? (
              <span className="now-playing-rating">
                <RatingStars
                disabled={ratingKeyInFlight === `source:${currentTrack.source.id}`}
                onRate={handleRate}
                sourceId={currentTrack.source.id}
                value={currentTrack.source.rating !== null ? currentTrack.source.rating : currentTrack.predicted_rating}
                isPredicted={currentTrack.source.rating === null}
              />
              {lastfmStatus?.logged_in ? (
                <button
                  className={"love-btn" + (nowPlayingLoved ? " love-btn-loved" : "")}
                  disabled={!playerLoveTarget || hasTrack(lovePending, currentTrack.artist_credit_name, currentTrack.title)}
                  onClick={() => { if (playerLoveTarget) void toggleLove(playerLoveTarget, nowPlayingLoved); }}
                  title={nowPlayingLoved ? "Unlove on Last.fm" : "Love on Last.fm"}
                  type="button"
                >{nowPlayingLoved ? "♥" : "♡"}</button>
              ) : null}
              </span>
            ) : null}
          </div>
          <div className="topbar-scrubber">
            <span>{formatDuration(playerState.position_ms)}</span>
            <div className="scrubber-waveform-container">
              <input
                className="slider-input"
                disabled={!currentTrack || activeDurationMs <= 0}
                max={activeDurationMs || 0}
                min={0}
                onChange={(event) => { void handleSeek(Number(event.currentTarget.value)); }}
                type="range"
                value={Math.min(playerState.position_ms, activeDurationMs || 0)}
              />
            </div>
            <span>{formatDuration(activeDurationMs)}</span>
          </div>
        </div>

        <div className="topbar-volume">
          <span>🔊</span>
          <input
            className="slider-input"
            max={1.5}
            min={0}
            onChange={(event) => { void handleVolumeChange(Number(event.currentTarget.value)); }}
            step={0.01}
            type="range"
            value={playerState.volume}
          />
          <span>{Math.round(playerState.volume * 100)}%</span>
        </div>

        <div className="topbar-norm" title={playerState.normalization_source ? `Normalization: ${formatNormGain(playerState.normalization_gain)} from ${playerState.normalization_source}` : ""}>
          <label className="toggle-switch">
            <input
              type="checkbox"
              checked={playerState.normalization_enabled}
              onChange={() => { void handleNormalizationToggle(); }}
            />
            <span className="toggle-slider"></span>
          </label>
          {playerState.normalization_enabled ? (
            <span className="norm-info">
              {formatNormGain(playerState.normalization_gain)}
              {playerState.normalization_source ? (
                <span className="norm-source">{playerState.normalization_source}</span>
              ) : null}
            </span>
          ) : null}
        </div>

        <button
          className="settings-btn"
          onClick={() => setIsModalOpen(true)}
          title="Options"
          type="button"
        >⋯</button>
      </section>

      {error ? <section className="error-banner">{error}</section> : null}


      <section className="layout-grid">
        <section className="table-panel">
          {browserLeftTab !== "smartplaylists" ? (
            <div className="table-toolbar browser-toolbar">
              <input
                className="search-input"
                onChange={(event) => setSearch(event.currentTarget.value)}
                placeholder="Filter artists, albums, tracks, genre"
                value={search}
              />
              <span className="panel-meta">
                {filteredRecordings.length} tracks · {releaseGroups.length} albums
              </span>
            </div>
          ) : null}

          <div className="browser-grid">
            <section className="browser-left-panel">
              <div className="tab-bar">
                <button
                  className={`tab-btn ${browserLeftTab === "artists" ? "tab-btn-active" : ""}`}
                  onClick={() => setBrowserLeftTab("artists")}
                  type="button"
                >Artists</button>
                <button
                  className={`tab-btn ${browserLeftTab === "albums" ? "tab-btn-active" : ""}`}
                  onClick={() => setBrowserLeftTab("albums")}
                  type="button"
                >Albums</button>
                <button
                  className={`tab-btn ${browserLeftTab === "smartplaylists" ? "tab-btn-active" : ""}`}
                  onClick={() => setBrowserLeftTab("smartplaylists")}
                  type="button"
                >Smart Playlists</button>
              </div>

              {browserLeftTab === "artists" ? (
                <div className="browser-left-content">
                  <div className="browser-column-header">
                    <div>
                      <p className="panel-label">Artists</p>
                      <strong>{visibleArtists.length}</strong>
                    </div>
                    <button
                      className={`filter-chip ${selectedArtistId ? "" : "filter-chip-active"}`}
                      onClick={() => setSelectedArtistId(null)}
                      type="button"
                    >
                      All
                    </button>
                  </div>
                  <div className="browser-list">
                    {visibleArtists.length === 0 ? (
                      <p className="empty-browser-state">No artists match this filter.</p>
                    ) : (
                      visibleArtists.map((artist) => (
                        <button
                          className={`browser-item ${artist.id === selectedArtistId ? "browser-item-active" : ""}`}
                          key={artist.id}
                          onClick={() =>
                            setSelectedArtistId((current) => (current === artist.id ? null : artist.id))
                          }
                          onContextMenu={(e) => {
                            e.preventDefault();
                            setContextMenu({ kind: "artist", x: e.clientX, y: e.clientY, artist_id: artist.id, artist_name: artist.name });
                          }}
                          type="button"
                        >
                          <strong>{artist.name}</strong>
                          <span>
                            {artist.release_group_count} albums · {artist.recording_count} tracks
                          </span>
                          <span className="rating-summary">{formatAlbumRating(artist.rating)}</span>
                        </button>
                      ))
                    )}
                  </div>
                </div>
              ) : browserLeftTab === "albums" ? (
                <div className="browser-left-content">
                  <div className="browser-column-header">
                    <div>
                      <p className="panel-label">Albums</p>
                      <strong>{selectedArtist?.name ?? "All artists"}</strong>
                    </div>
                    <button
                      className={`filter-chip ${selectedReleaseGroupId ? "" : "filter-chip-active"}`}
                      onClick={() => setSelectedReleaseGroupId(null)}
                      type="button"
                    >
                      All
                    </button>
                  </div>
                  <div className="browser-list">
                    {visibleReleaseGroups.length === 0 ? (
                      <p className="empty-browser-state">No albums available for this view.</p>
                    ) : (
                      visibleReleaseGroups.map((releaseGroup) => (
                        <div
                          className={`browser-item ${releaseGroup.id === selectedReleaseGroupId ? "browser-item-active" : ""}`}
                          key={releaseGroup.id}
                          onClick={() =>
                            setSelectedReleaseGroupId((current) =>
                              current === releaseGroup.id ? null : releaseGroup.id,
                            )
                          }
                          onContextMenu={(e) => {
                            e.preventDefault();
                            setContextMenu({ kind: "release_group", x: e.clientX, y: e.clientY, release_group_id: releaseGroup.id, title: releaseGroup.title });
                          }}
                          onKeyDown={(event) => {
                            if (event.key === "Enter" || event.key === " ") {
                              event.preventDefault();
                              setSelectedReleaseGroupId((current) =>
                                current === releaseGroup.id ? null : releaseGroup.id,
                              );
                            }
                          }}
                          role="button"
                          tabIndex={0}
                        >
                          <strong>{releaseGroup.title}</strong>
                          <span>
                            {releaseGroup.artist_credit_name ?? "Unknown Artist"} ·{" "}
                            {formatYear(releaseGroup.release_date)}
                          </span>
                          <span className="rating-summary">{formatAlbumRating(releaseGroup.rating)}</span>
                        </div>
                      ))
                    )}
                  </div>
                </div>
              ) : (
                <div className="browser-left-content smart-pl-left">
                  <div className="smart-pl-saved-section">
                    <p className="panel-label">Saved playlists</p>
                    {playlists.filter((p) => p.kind === "smart").length === 0 ? (
                      <p className="empty-browser-state">No saved playlists yet.</p>
                    ) : (
                      <ul className="saved-playlist-list">
                        {playlists
                          .filter((p) => p.kind === "smart")
                          .map((pl) => (
                            <li className="saved-playlist-item" key={pl.id}>
                              <button
                                className="saved-playlist-name"
                                onClick={() => {
                                  setSmartQuery(pl.query ?? "");
                                  setSavePlaylistName(pl.name);
                                }}
                                type="button"
                                title={pl.query ?? ""}
                              >{pl.name}</button>
                              <button
                                className="saved-playlist-delete"
                                onClick={() => { void deletePlaylist(pl.id); }}
                                title="Delete"
                                type="button"
                              >✕</button>
                            </li>
                          ))}
                      </ul>
                    )}
                  </div>

                  <div className="smart-pl-editor">
                    <div className="smart-pl-query-area">
                      <textarea
                        className="smart-pl-textarea"
                        onChange={(e) => setSmartQuery(e.currentTarget.value)}
                        onKeyDown={(e) => {
                          if ((e.ctrlKey || e.metaKey) && e.key === "Enter") {
                            e.preventDefault();
                            void runSmartQuery();
                          }
                        }}
                        placeholder={
                          "Rating >= 4 AND LastPlayed NotInLast 8 Months\n" +
                          "HasTag chill AND PlayCount >= 3\n" +
                          "Artist contains \"Radiohead\" LIMIT 30 minutes"
                        }
                        rows={4}
                        spellCheck={false}
                        value={smartQuery}
                      />
                      <div className="smart-pl-actions">
                        <button
                          className="primary-button"
                          disabled={isRunningQuery || !smartQuery.trim()}
                          onClick={() => { void runSmartQuery(); }}
                          type="button"
                        >
                          {isRunningQuery ? "Running…" : "Run (Ctrl+Enter)"}
                        </button>
                        <div className="smart-pl-save-row">
                          <input
                            className="small-input"
                            onChange={(e) => setSavePlaylistName(e.currentTarget.value)}
                            placeholder="Playlist name"
                            value={savePlaylistName}
                          />
                          <button
                            className="secondary-button"
                            disabled={isSavingPlaylist || !savePlaylistName.trim() || !smartQuery.trim()}
                            onClick={() => { void saveSmartPlaylist(); }}
                            type="button"
                          >
                            {isSavingPlaylist ? "Saving…" : "Save"}
                          </button>
                        </div>
                      </div>
                    </div>

                    {smartError ? (
                      <div className="error-banner smart-pl-error">{smartError}</div>
                    ) : null}
                  </div>
                </div>
              )}
            </section>

            <section className="track-column">
              {detailView ? (
                <EntityDetailView
                  nav={detailView}
                  canGoBack={canGoBack}
                  canGoForward={canGoForward}
                  onNavigate={(nav) => dispatchNav({ type: "navigate", nav })}
                  onBack={() => dispatchNav({ type: "back" })}
                  onForward={() => dispatchNav({ type: "forward" })}
                  onClose={() => dispatchNav({ type: "close" })}
                  onSourceContextMenu={openEntitySourceContextMenu}
                  issuesByPath={issuesByPath}
                  onRevealFileIssues={revealFileIssues}
                  onEnqueueSource={(recording, source) => {
                    if (!source.file_path) {
                      setError(`No playable local file is available for "${recording.title}".`);
                      return;
                    }
                    const item = pinLibrarySource(recording.id, source.id, recording.title);
                    if (item) enqueueItem(item);
                  }}
                  onEnqueueTrack={(track) => {
                    const item = pinLibrarySource(track.recording_id, track.primary_source_id, track.recording_title);
                    if (item) enqueueItem(item);
                  }}
                  onRescanRecording={(recordingId) => { void handleRescanRecording(recordingId); }}
                  onRescanReleaseGroup={(releaseGroupId) => { void handleRescanReleaseGroup(releaseGroupId); }}
                  onRefreshLibrary={() => { void requestLibraryLoad({ force: true }); }}
                  onSplitRecording={(recordingId) => openSplit(recordingId)}
                />
              ) : browserLeftTab === "smartplaylists" ? (
                <div className="smart-pl-results-panel">
                  {smartResult ? (
                    <>
                      <div className="browser-column-header">
                        <span className="panel-meta">
                          {smartResult.recordings.length} tracks · {formatDuration(smartResult.total_duration_ms)}
                        </span>
                        <button
                          className="secondary-button"
                          disabled={smartResult.recordings.length === 0}
                          onClick={() => enqueueAll(smartResult.recordings)}
                          type="button"
                        >Queue all</button>
                      </div>
                      <div className="table-wrap">
                        <table className="recordings-table">
                          <thead>
                            <tr>
                              <th>Title</th>
                              <th>Artist</th>
                              <th>Releases</th>
                              <th>Rating</th>
                              <th>Duration</th>
                              <th>Plays</th>
                              <th>Last played</th>
                            </tr>
                          </thead>
                          <tbody>
                            {smartResult.recordings.map((recording) => (
                              <tr
                                className={recording.primary_source_id ? "playable-row" : "muted-row"}
                                key={recording.id}
                                onDoubleClick={() => enqueueRecording(recording)}
                                title={recording.primary_source_id ? "Double click to queue" : "No playable file"}
                              >
                                <td><FileIssueIndicator paths={recording.source_paths} issuesByPath={issuesByPath} onReveal={revealFileIssues} />{recording.title}</td>
                                <td>{recording.artist_credit_name ?? "Unknown Artist"}</td>
                                <td>
                                  {recording.releases.length === 0
                                    ? "—"
                                    : recording.releases.map((rel, i) => (
                                        <div key={i}>{rel.release_group_title}</div>
                                      ))
                                  }
                                </td>
                                <td>
                                  <RatingStars
                                    disabled={ratingKeyInFlight === `source:${recording.primary_source_id}`}
                                    onRate={handleRate}
                                    sourceId={recording.primary_source_id}
                                    value={recording.rating !== null ? recording.rating : recording.predicted_rating}
                                    isPredicted={recording.rating === null}
                                  />
                                </td>
                                <td>{formatDuration(recording.duration_ms)}</td>
                                <td>{recording.play_count}</td>
                                <td>{formatLastPlayed(recording.last_played)}</td>
                              </tr>
                            ))}
                            {smartResult.recordings.length === 0 ? (
                              <tr>
                                <td className="empty-table-state" colSpan={7}>
                                  No tracks match this query.
                                </td>
                              </tr>
                            ) : null}
                          </tbody>
                        </table>
                      </div>
                    </>
                  ) : (
                    <p className="empty-browser-state">Run a query to see results here.</p>
                  )}
                </div>
              ) : (
                <>
                  <div className="browser-column-header">
                    <div>
                      <p className="panel-label">Tracks</p>
                      <strong>{selectedReleaseGroup?.title ?? "Library view"}</strong>
                    </div>
                    <span className="panel-meta">
                      {selectedArtist?.name ?? "All artists"}
                    </span>
                  </div>
                  {selectedTag ? (
                    <div className="active-tag-filter">
                      Filtered by tag: <strong>{selectedTag}</strong>
                      <button onClick={() => setSelectedTag(null)} type="button" className="modal-close-btn">×</button>
                    </div>
                  ) : null}
                  <div className="table-wrap track-table-wrap" ref={trackTableScrollRef}>
                    <table className="recordings-table">
                      <colgroup>
                        {COLUMN_KEYS.map((key) => (
                          <col key={key} style={{ width: colWidths[key] }} />
                        ))}
                      </colgroup>
                      <thead>
                        <tr>
                          {(["title", "artist", "releases", "genre"] as SortColumn[]).map((col) => (
                            <th
                              key={col}
                              className="sortable-th"
                              onClick={() => handleColumnSort(col)}
                            >
                              {col.charAt(0).toUpperCase() + col.slice(1)}
                              {sortColumn === col ? (sortAsc ? " ↑" : " ↓") : ""}
                              <div className="column-resize-handle" onMouseDown={(e) => onColumnResizeStart(e, col)} />
                            </th>
                          ))}
                          {(["rating", "duration"] as SortColumn[]).map((col) => (
                            <th
                              key={col}
                              className="sortable-th"
                              onClick={() => handleColumnSort(col)}
                            >
                              {col.charAt(0).toUpperCase() + col.slice(1)}
                              {sortColumn === col ? (sortAsc ? " ↑" : " ↓") : ""}
                              <div className="column-resize-handle" onMouseDown={(e) => onColumnResizeStart(e, col)} />
                            </th>
                          ))}
                          <th>
                            Tags
                            <div className="column-resize-handle" onMouseDown={(e) => onColumnResizeStart(e, "tags")} />
                          </th>
                          {(["plays", "last_played"] as SortColumn[]).map((col) => (
                            <th
                              key={col}
                              className="sortable-th"
                              onClick={() => handleColumnSort(col)}
                            >
                              {col === "last_played" ? "Last played" : col.charAt(0).toUpperCase() + col.slice(1)}
                              {sortColumn === col ? (sortAsc ? " ↑" : " ↓") : ""}
                              <div className="column-resize-handle" onMouseDown={(e) => onColumnResizeStart(e, col)} />
                            </th>
                          ))}
                          <th>
                            Sources
                            <div className="column-resize-handle" onMouseDown={(e) => onColumnResizeStart(e, "sources")} />
                          </th>
                        </tr>
                      </thead>
                      <tbody>
                        {filteredRecordings.length === 0 ? (
                          <tr>
                            <td className="empty-table-state" colSpan={10}>
                              No tracks match the current artist, album, and search filters.
                            </td>
                          </tr>
                        ) : (
                          <>
                            {rowVirtualizer.getVirtualItems()[0]?.start > 0 && (
                              <tr style={{ height: rowVirtualizer.getVirtualItems()[0].start }}>
                                <td colSpan={10} />
                              </tr>
                            )}
                            {rowVirtualizer.getVirtualItems().map((virtualRow) => {
                              const recording = filteredRecordings[virtualRow.index];
                              return (
                                <tr
                                  className={recording.primary_source_id ? "playable-row" : "muted-row"}
                                  key={recording.id}
                                  data-index={virtualRow.index}
                                  ref={rowVirtualizer.measureElement}
                                  onDoubleClick={() => enqueueRecording(recording)}
                                  onContextMenu={(e) => openRecordingContextMenu(e, recording)}
                                  title={
                                    recording.primary_source_id
                                      ? "Double click to play or queue"
                                      : "No playable local file"
                                  }
                                >
                                  <td><FileIssueIndicator paths={recording.source_paths} issuesByPath={issuesByPath} onReveal={revealFileIssues} />{recording.title}</td>
                                  <td>{recording.artist_credit_name ?? "Unknown Artist"}</td>
                                  <td className="releases-cell">
                                    {recording.releases.length === 0
                                      ? "—"
                                      : recording.releases.map((rel, i) => {
                                          const pos = rel.disc_total && rel.disc_total > 1 && rel.disc_position
                                            ? `${rel.disc_position}.${rel.track_position ?? "—"}`
                                            : rel.track_position != null
                                              ? String(rel.track_position)
                                              : null;
                                          return (
                                            <div key={i} className="release-entry">
                                              {rel.release_group_title}{pos !== null ? ` (#${pos})` : ""}
                                            </div>
                                          );
                                        })
                                    }
                                  </td>
                                  <td>{recording.genre ?? "—"}</td>
                                  <td>
                                    <RatingStars
                                      disabled={ratingKeyInFlight === `source:${recording.primary_source_id}`}
                                      onRate={handleRate}
                                      sourceId={recording.primary_source_id}
                                      value={recording.rating !== null ? recording.rating : recording.predicted_rating}
                                      isPredicted={recording.rating === null}
                                    />
                                  </td>
                                  <td>{formatDuration(recording.duration_ms)}</td>
                                  <td
                                    onClick={(e) => e.stopPropagation()}
                                    onDoubleClick={(e) => e.stopPropagation()}
                                  >
                                    <div className="tag-chips">
                                      {recording.tags.map((tag) => (
                                        <span
                                          className="tag-chip"
                                          key={tag}
                                          onClick={(e) => {
                                            e.stopPropagation();
                                            setSelectedTag(tag);
                                          }}
                                          title={`Filter by tag "${tag}"`}
                                        >
                                          {tag}
                                        </span>
                                      ))}
                                    </div>
                                  </td>
                                  <td>{recording.play_count}</td>
                                  <td>{formatLastPlayed(recording.last_played)}</td>
                                  <td className="source-paths-cell">
                                    {recording.source_paths.map((p) => (
                                      <div
                                        key={p}
                                        title={p}
                                        className="source-path"
                                        onContextMenu={(e) => {
                                          e.stopPropagation();
                                          openEntitySourceContextMenu(e, p, recording.id);
                                        }}
                                      >
                                        <FileIssueIndicator paths={[p]} issuesByPath={issuesByPath} onReveal={revealFileIssues} />
                                        {p}
                                      </div>
                                    ))}
                                  </td>
                                </tr>
                              );
                            })}
                            {(() => {
                              const items = rowVirtualizer.getVirtualItems();
                              const last = items[items.length - 1];
                              const remaining = last
                                ? rowVirtualizer.getTotalSize() - last.end
                                : 0;
                              return remaining > 0 ? (
                                <tr style={{ height: remaining }}>
                                  <td colSpan={10} />
                                </tr>
                              ) : null;
                            })()}
                          </>
                        )}
                      </tbody>
                    </table>
                  </div>
                </>
              )}
            </section>
          </div>
        </section>

        <aside className="queue-panel">
          <section className="queue-list-panel">
            <div className="queue-header">
              <div>
                <p className="panel-label">
                  Timeline |
                  {history.length > 0 || totalCount > 0
                    ? `${history.length} Played - ${totalCount} Queued` +
                      (totalRemainingMs > 0
                        ? ` (${formatDurationCompact(totalRemainingMs)} ETA ${formatEtaTime(new Date(Date.now() + totalRemainingMs))})`
                        : "")
                    : "Nothing playing"}
                </p>
                {lovedList.status === "failed" ? (
                  <p className="queue-lastfm-note" title={lovedList.message}>Last.fm hearts unavailable</p>
                ) : null}
              </div>
              <div className="queue-header-actions">
                {POMODORO_PRESETS.map((preset) => {
                  const label = formatPomodoroDuration(preset.durationMs);
                  return (
                    <button
                      key={preset.durationMs}
                      className="pomodoro-btn"
                      onClick={() => handlePomodoroFill(preset.durationMs)}
                      onContextMenu={openPomodoroPrompt}
                      title={`Queue ~${label} of music. Right-click for a custom duration.`}
                      type="button"
                    >
                      {label} 🍅
                    </button>
                  );
                })}
                <button
                  className={`auto-dj-btn ${autoDj ? "auto-dj-btn-on" : ""}`}
                  onClick={() => setAutoDj((v) => !v)}
                  title={autoDj ? "Auto DJ on — click to disable" : "Auto DJ off — click to enable"}
                  type="button"
                >
                  Auto DJ
                </button>
              </div>
            </div>
            <ol
              className="queue-list"
              ref={queueListRef}
              onDragOver={(e) => {
                e.preventDefault();
                e.dataTransfer.dropEffect = "move";
              }}
              onDrop={() => {
                // Drop landed on a grid gap — insert after the last-hovered entry,
                // or at the end if nothing was hovered yet. Resolved against the
                // latest committed queue by entry key (not a stale render-closure
                // index), which also treats a drop in the gap after the dragged
                // entry's own row as a no-op.
                const fromKey = dragRef.current;
                if (fromKey === null) return;
                moveQueueItemByKey(fromKey, dragOverRef.current, "gap");
              }}
            >
              {history.length === 0 && !currentTrack && queue.length === 0 ? (
                <li className="empty-item">Double-click a track to start playing.</li>
              ) : (
                <>
                  {[...history].reverse().map((item, i) => (
                    <li
                      className="queue-history-item"
                      key={`history-${i}-${item.id}`}
                      onContextMenu={(e) => openQueueSourceContextMenu(e, item)}
                    >
                      <div className="queue-row">
                        <strong><FileIssueIndicator paths={item.source.file_path ? [item.source.file_path] : item.source_paths} issuesByPath={issuesByPath} onReveal={revealFileIssues} />{item.title}</strong>
                        <span className="queue-duration">{formatDuration(item.duration_ms)}</span>
                      </div>
                      <div className="queue-row">
                        <span>{item.artist_credit_name ?? "Unknown Artist"}</span>
                        <RatingStars
                          disabled={ratingKeyInFlight === `source:${item.source.id}`}
                          onRate={handleRate}
                          sourceId={item.source.id}
                          value={item.source.rating !== null ? item.source.rating : item.predicted_rating}
                          isPredicted={item.source.rating === null}
                        />
                        {renderQueueHeart(item)}
                      </div>
                      <div className="queue-last-played">{describeLastPlayed(item.last_played, new Date())}</div>
                    </li>
                  ))}
                  {currentTrack ? (
                    <li className="queue-now-playing" onContextMenu={(e) => openQueueSourceContextMenu(e, currentTrack)}>
                      <div className="queue-row">
                        <strong><FileIssueIndicator paths={currentTrack.source.file_path ? [currentTrack.source.file_path] : currentTrack.source_paths} issuesByPath={issuesByPath} onReveal={revealFileIssues} />{currentTrack.title}</strong>
                        <span className="queue-duration">{formatDuration(currentTrack.duration_ms)}</span>
                      </div>
                      <div className="queue-row">
                        <span>{currentTrack.artist_credit_name ?? "Unknown Artist"}</span>
                        <RatingStars
                          disabled={ratingKeyInFlight === `source:${currentTrack.source.id}`}
                          onRate={handleRate}
                          sourceId={currentTrack.source.id}
                          value={currentTrack.source.rating !== null ? currentTrack.source.rating : currentTrack.predicted_rating}
                          isPredicted={currentTrack.source.rating === null}
                        />
                        {renderQueueHeart(currentTrack, nowPlayingLoved)}
                      </div>
                      <div className="queue-last-played">{describeLastPlayed(currentTrack.last_played, new Date())}</div>
                    </li>
                  ) : null}
                  {queue.map(({ key, recording: item }, index) => (
                    <li
                      className={`queue-upcoming-item${dragOverKey === key ? " drag-over" : ""}`}
                      key={key}
                      data-queue-key={key}
                      draggable
                      onDragStart={(e) => {
                        dragRef.current = key;
                        // Start each drag with a clean hover state: if a previous drag
                        // was aborted by the dragged node unmounting (auto-advance), its
                        // onDragEnd never ran, so reset the hover here too.
                        dragOverRef.current = null;
                        setDragOverKey(null);
                        queueListRef.current?.classList.add("is-dragging");
                        // WebKitGTK requires setData for the drag to be a valid drop source.
                        e.dataTransfer.effectAllowed = "move";
                        e.dataTransfer.setData("text/plain", key);
                      }}
                      onDragEnter={(e) => e.preventDefault()}
                      onDragOver={(e) => {
                        e.preventDefault();
                        e.dataTransfer.dropEffect = "move";
                        if (dragOverRef.current !== key) {
                          dragOverRef.current = key;
                          setDragOverKey(key);
                        }
                      }}
                      onDragEnd={() => {
                        dragRef.current = null;
                        dragOverRef.current = null;
                        setDragOverKey(null);
                        queueListRef.current?.classList.remove("is-dragging");
                      }}
                      onDrop={(e) => {
                        e.preventDefault();
                        e.stopPropagation();
                        const fromKey = dragRef.current;
                        if (fromKey !== null) {
                          moveQueueItemByKey(fromKey, key, "item");
                        }
                      }}
                      onContextMenu={(e) => openQueueSourceContextMenu(e, item)}
                    >
                      <div className="queue-row">
                        <strong><FileIssueIndicator paths={item.source.file_path ? [item.source.file_path] : item.source_paths} issuesByPath={issuesByPath} onReveal={revealFileIssues} />{item.title}</strong>
                        <span className="queue-duration">{formatDuration(item.duration_ms)}</span>
                        <button
                          className="queue-remove-btn"
                          onClick={() => removeFromQueue(index)}
                          title="Remove from queue"
                          type="button"
                          aria-label="Remove from queue"
                        >
                          ×
                        </button>
                      </div>
                      <div className="queue-row">
                        <span>{item.artist_credit_name ?? "Unknown Artist"}</span>
                        <RatingStars
                          disabled={ratingKeyInFlight === `source:${item.source.id}`}
                          onRate={handleRate}
                          sourceId={item.source.id}
                          value={item.source.rating !== null ? item.source.rating : item.predicted_rating}
                          isPredicted={item.source.rating === null}
                        />
                        {renderQueueHeart(item)}
                      </div>
                      <div className="queue-last-played">{describeLastPlayed(item.last_played, new Date())}</div>
                    </li>
                  ))}
                </>
              )}
            </ol>
          </section>
        </aside>
      </section>

      {isModalOpen ? (
        <div
          className="modal-overlay"
          onClick={() => setIsModalOpen(false)}
          role="dialog"
          aria-modal="true"
        >
          <div className="modal-card" onClick={(e) => e.stopPropagation()}>
            <div className="modal-header">
              <h2>Options</h2>
              <button
                className="modal-close-btn"
                onClick={() => setIsModalOpen(false)}
                type="button"
              >✕</button>
            </div>

            <div className="modal-section">
              <p className="modal-section-label">Library</p>
              <div className="settings-row">
                <div>
                  <label className="input-label" htmlFor="modal-music-root">
                    Music root
                  </label>
                  <input
                    id="modal-music-root"
                    className="small-input music-root-input"
                    type="text"
                    onChange={(event) => setMusicRootInput(event.currentTarget.value)}
                    value={musicRootInput}
                    placeholder="/home/user/Music"
                  />
                </div>
                <button
                  className="secondary-button"
                  disabled={isSavingMusicRoot}
                  onClick={() => { void saveMusicRoot(); }}
                  type="button"
                >
                  {isSavingMusicRoot ? "Saving…" : "Save"}
                </button>
              </div>
              <div className="modal-actions">
                <button
                  className="secondary-button"
                  onClick={handleRescan}
                  type="button"
                >
                  Scan for new files
                </button>
                <button
                  className="secondary-button"
                  onClick={handleRescanAll}
                  type="button"
                >
                  Rescan all files
                </button>
                <button
                  className="secondary-button"
                  disabled={!bootstrap?.config.music_root}
                  onClick={() => { void handleRescanFolder(); }}
                  type="button"
                >
                  Rescan folder…
                </button>
              </div>
            </div>

            <div className="modal-section">
              <p className="modal-section-label">Queue</p>
              <div className="settings-row">
                <div>
                  <label className="input-label" htmlFor="modal-queue-history-limit">
                    History limit
                  </label>
                  <input
                    id="modal-queue-history-limit"
                    className="small-input"
                    inputMode="numeric"
                    onChange={(event) => setQueueHistoryLimitInput(event.currentTarget.value)}
                    value={queueHistoryLimitInput}
                  />
                </div>
                <button
                  className="secondary-button"
                  disabled={isSavingQueueSettings}
                  onClick={() => { void saveQueueSettings(); }}
                  type="button"
                >
                  {isSavingQueueSettings ? "Saving…" : "Save"}
                </button>
              </div>
            </div>

            <div className="modal-section">
              <p className="modal-section-label">Last.fm</p>
              {!lastfmStatus?.configured ? (
                <>
                  <p className="lastfm-hint">Enter your Last.fm API credentials (get them at <span className="lastfm-link" onClick={() => { void openUrl("https://www.last.fm/api"); }} role="link" tabIndex={0}>last.fm/api</span>).</p>
                  <div className="settings-row">
                    <div>
                      <label className="input-label" htmlFor="lastfm-api-key">API Key</label>
                      <input
                        id="lastfm-api-key"
                        className="small-input"
                        type="text"
                        value={lastfmApiKeyInput}
                        onChange={(e) => setLastfmApiKeyInput(e.currentTarget.value)}
                        placeholder="your_api_key"
                      />
                    </div>
                  </div>
                  <div className="settings-row">
                    <div>
                      <label className="input-label" htmlFor="lastfm-shared-secret">Shared Secret</label>
                      <input
                        id="lastfm-shared-secret"
                        className="small-input"
                        type="text"
                        value={lastfmSharedSecretInput}
                        onChange={(e) => setLastfmSharedSecretInput(e.currentTarget.value)}
                        placeholder="your_shared_secret"
                      />
                    </div>
                  </div>
                  <div className="settings-row">
                    <button
                      className="secondary-button"
                      disabled={isSavingLastfmCredentials || !lastfmApiKeyInput.trim() || !lastfmSharedSecretInput.trim()}
                      onClick={() => { void handleSaveLastfmCredentials(); }}
                      type="button"
                    >
                      {isSavingLastfmCredentials ? "Saving…" : "Save Credentials"}
                    </button>
                  </div>
                </>
              ) : lastfmStatus.logged_in ? (
                <div className="settings-row">
                  <span className="lastfm-connected">Connected as <strong>{lastfmStatus.username}</strong></span>
                  <button className="secondary-button" onClick={() => { void handleLastfmDisconnect(); }} type="button">Disconnect</button>
                </div>
              ) : (
                <div className="settings-row">
                  <button className="secondary-button" disabled={isLastfmConnecting} onClick={() => { void handleLastfmConnect(); }} type="button">
                    {isLastfmConnecting ? "Connecting…" : "Connect to Last.fm"}
                  </button>
                  {lastfmAuthUrl ? (
                    <button className="secondary-button" disabled={isLastfmCompleting} onClick={() => { void handleLastfmCompleteAuth(); }} type="button">
                      {isLastfmCompleting ? "Completing…" : "Complete Login"}
                    </button>
                  ) : null}
                </div>
              )}
            </div>

            <div className="modal-section">
              <p className="modal-section-label">External Commands</p>
              <p className="ext-cmd-hint">Use <code>%%</code> as a placeholder for the file path.</p>
              {externalCommands.map((cmd, i) => (
                <div key={i} className="settings-row ext-cmd-row">
                  <span className="ext-cmd-name">{cmd.name}</span>
                  <span className="ext-cmd-template">{cmd.template}</span>
                  <button
                    className="secondary-button"
                    type="button"
                    onClick={() => {
                      const updated = externalCommands.filter((_, j) => j !== i);
                      void saveExternalCommands(updated);
                    }}
                  >
                    Remove
                  </button>
                </div>
              ))}
              <div className="settings-row ext-cmd-row">
                <input
                  className="small-input ext-cmd-name-input"
                  type="text"
                  placeholder="Name"
                  value={newCmdName}
                  onChange={(e) => setNewCmdName(e.currentTarget.value)}
                />
                <input
                  className="small-input ext-cmd-template-input"
                  type="text"
                  placeholder="Command (e.g. picard %%)"
                  value={newCmdTemplate}
                  onChange={(e) => setNewCmdTemplate(e.currentTarget.value)}
                />
                <button
                  className="secondary-button"
                  type="button"
                  disabled={!newCmdName.trim() || !newCmdTemplate.trim()}
                  onClick={() => {
                    const updated = [...externalCommands, { name: newCmdName.trim(), template: newCmdTemplate.trim() }];
                    void saveExternalCommands(updated);
                    setNewCmdName("");
                    setNewCmdTemplate("");
                  }}
                >
                  Add
                </button>
              </div>
            </div>
          </div>
        </div>
      ) : null}


      {splitModal.phase === "loadError" && (
        <div className="modal-overlay" onClick={closeSplit}>
          <div className="modal-card" onClick={(e) => e.stopPropagation()} style={{ maxWidth: 560 }}>
            <div className="modal-header">
              <h2>Split Recording</h2>
              <button className="modal-close-btn" onClick={closeSplit} type="button">×</button>
            </div>
            <div className="modal-section">
              <div className="error-banner">{splitModal.error}</div>
            </div>
            <div className="comparison-modal-footer">
              <button className="comparison-cancel-btn" onClick={closeSplit} type="button">Close</button>
            </div>
          </div>
        </div>
      )}

      {(splitModal.phase === "ready" || splitModal.phase === "submitting") && (() => {
        const { data, selectedSourceIds } = splitModal;
        const isSubmitting = splitModal.phase === "submitting";
        const error = splitModal.phase === "ready" ? splitModal.error : null;
        return (
          <div className="modal-overlay" onClick={closeSplit}>
            <div className="modal-card" onClick={(e) => e.stopPropagation()} style={{ maxWidth: 560 }}>
              <div className="modal-header">
                <h2>Split Recording</h2>
                <button className="modal-close-btn" onClick={closeSplit} type="button">×</button>
              </div>
              <div className="modal-section">
                <p className="subtle-text">
                  Splitting: <strong>{data.title}</strong>
                </p>
                <p className="subtle-text">Select sources to move to a new recording.</p>

                {(() => {
                  const abbrevPaths = abbreviatePaths(data.sources);
                  return (
                    <div className="split-source-list">
                      {data.sources.map((source) => (
                        <label
                          key={source.id}
                          className={`split-source-item${selectedSourceIds.has(source.id) ? " split-source-item-selected" : ""}`}
                        >
                          <input
                            type="checkbox"
                            checked={selectedSourceIds.has(source.id)}
                            onChange={() => toggleSplitSource(source.id)}
                          />
                          <span className="entity-detail-badge">{source.source_type}</span>
                          <span className="split-source-path" title={source.file_path ?? undefined}>{abbrevPaths.get(source.id) ?? source.file_path ?? "(no file path)"}</span>
                          {source.duration_ms != null && (
                            <span className="subtle-text">{formatDuration(source.duration_ms)}</span>
                          )}
                        </label>
                      ))}
                    </div>
                  );
                })()}

                {/* Metadata preview */}
                <div className="split-preview-section">
                  <h3 className="entity-detail-section-title">Metadata preview</h3>
                  {(() => {
                    const selectedSources = data.sources.filter((s) => selectedSourceIds.has(s.id));
                    const derivedTitle = firstTag(selectedSources, "TIT2");
                    const derivedArtists = allUniqueTags(selectedSources, "TPE1");
                    const derivedTags = allUniqueTags(selectedSources, "TCON");

                    const releaseStrs: string[] = [];
                    const releaseKeys = new Set<string>();
                    for (const src of selectedSources) {
                      const album = firstTag([src], "TALB");
                      if (!album) continue;
                      const discNum = src.tags.find((t) => t.frame_id === "TPOS" && t.field_name === "disc_number")?.value;
                      const discTot = src.tags.find((t) => t.frame_id === "TPOS" && t.field_name === "disc_total")?.value;
                      const trackNum = src.tags.find((t) => t.frame_id === "TRCK" && t.field_name === "track_number")?.value;
                      const trackTot = src.tags.find((t) => t.frame_id === "TRCK" && t.field_name === "track_total")?.value;
                      let r = album;
                      const parts: string[] = [];
                      if (discNum) parts.push(discTot ? `Disc ${discNum}/${discTot}` : `Disc ${discNum}`);
                      if (trackNum) parts.push(trackTot ? `Track ${trackNum}/${trackTot}` : `Track ${trackNum}`);
                      if (parts.length) r += ` (${parts.join(", ")})`;
                      if (!releaseKeys.has(r)) {
                        releaseKeys.add(r);
                        releaseStrs.push(r);
                      }
                    }

                    return (
                      <table className="entity-detail-meta-table">
                        <tbody>
                          <tr>
                            <td className="split-preview-label">Title</td>
                            <td className="split-preview-value">{derivedTitle || "—"}</td>
                          </tr>
                          <tr>
                            <td className="split-preview-label">Artist(s)</td>
                            <td className="split-preview-value">{derivedArtists.length ? derivedArtists.join(", ") : "—"}</td>
                          </tr>
                          <tr>
                            <td className="split-preview-label">Release(s)</td>
                            <td className="split-preview-value">{releaseStrs.length ? releaseStrs.join("; ") : "—"}</td>
                          </tr>
                          <tr>
                            <td className="split-preview-label">Tag(s)</td>
                            <td className="split-preview-value">{derivedTags.length ? derivedTags.join(", ") : "—"}</td>
                          </tr>
                        </tbody>
                      </table>
                    );
                  })()}
                </div>

                <p className="split-summary">
                  {data.sources.length - selectedSourceIds.size} source(s) remain on original,
                  {" "}{selectedSourceIds.size} moved to new recording.
                </p>

                {error && <div className="error-banner">{error}</div>}
              </div>
              <div className="comparison-modal-footer">
                <button className="comparison-cancel-btn" onClick={closeSplit} type="button">Cancel</button>
                <button
                  className="comparison-confirm-btn"
                  disabled={
                    isSubmitting ||
                    selectedSourceIds.size === 0 ||
                    selectedSourceIds.size === data.sources.length
                  }
                  onClick={() => { void handleSplitConfirm(); }}
                  type="button"
                >
                  {isSubmitting ? "Splitting..." : "Split Recording"}
                </button>
              </div>
            </div>
          </div>
        );
      })()}

      {mergeFilePath && (
        <div
          className="modal-overlay"
          onClick={closeMerge}
        >
          <div className="modal-card" onClick={(e) => e.stopPropagation()} style={{ maxWidth: 560 }}>
            <div className="modal-header">
              <h2>Resolve Duplicate Tags</h2>
              <button
                className="modal-close-btn"
                onClick={closeMerge}
                type="button"
              >
                ×
              </button>
            </div>
            <div className="modal-section">
              <p className="subtle-text">
                The tags in <strong title={mergeFilePath}>{mergeFilePath}</strong> conflict across
                multiple ID3v2 tags. Pick the value to keep for each field below; all other frames
                are merged automatically.
              </p>

              {mergeIsLoading ? (
                <p className="issue-empty">Reading tags…</p>
              ) : mergeConflicts.length === 0 ? (
                mergeError ? null : (
                  <p className="issue-empty">No conflicting values found — the tags can be merged without any choices.</p>
                )
              ) : (
                <div className="merge-conflict-list">
                  {mergeConflicts.map((c) => (
                    <fieldset key={c.frame_id} className="merge-conflict">
                      <legend>{c.field_name} <span className="subtle-text">({c.frame_id})</span></legend>
                      {c.values.map((v) => {
                        const segments = v.split("\0").filter((s) => s.length > 0);
                        return (
                          <label key={v} className="merge-choice">
                            <input
                              type="radio"
                              name={`merge-${c.frame_id}`}
                              value={v}
                              checked={(mergeChoices[c.frame_id] ?? c.values[0]) === v}
                              onChange={() => chooseMergeValue(c.frame_id, v)}
                            />
                            {segments.length > 1 ? (
                              <span className="merge-choice-items">
                                {segments.map((seg, i) => (
                                  <span key={i} className="merge-choice-item">{seg}</span>
                                ))}
                              </span>
                            ) : (
                              <span>{v}</span>
                            )}
                          </label>
                        );
                      })}
                    </fieldset>
                  ))}
                </div>
              )}

              {mergeError && <div className="error-banner">{mergeError}</div>}
            </div>
            <div className="comparison-modal-footer">
              <button
                className="comparison-cancel-btn"
                onClick={closeMerge}
                type="button"
              >
                Cancel
              </button>
              <button
                className="comparison-confirm-btn"
                disabled={
                  mergeIsSubmitting ||
                  mergeIsLoading ||
                  (mergeModal.phase === "ready" && mergeModal.error !== null)
                }
                onClick={applyMerge}
                type="button"
              >
                {mergeIsSubmitting ? "Applying…" : "Apply merge"}
              </button>
            </div>
          </div>
        </div>
      )}

      {relinkModal.phase === "open" && (
        <RelinkModal
          state={relinkModal}
          dispatch={relinkDispatch}
          recordings={recordings}
          currentSourceId={currentTrack?.source.id ?? null}
          playerSourceId={playerState.source_id}
          playerStatus={playerState.status}
          onConfirm={applyRelink}
          onPlay={(sourceId, filePath) => playSourceFromStart(sourceId, filePath, "Play from relink modal")}
        />
      )}

      {removeMissing.phase === "open" && (
        <div className="modal-overlay" onClick={closeRemoveMissing} role="dialog" aria-modal="true">
          <div className="modal-card" onClick={(e) => e.stopPropagation()} style={{ maxWidth: 480 }}>
            <div className="modal-header">
              <h2>Remove Missing File</h2>
              <button className="modal-close-btn" onClick={closeRemoveMissing} type="button">×</button>
            </div>
            <div className="modal-section">
              <p className="subtle-text">
                <strong title={removeMissing.subject.filePath}>{removeMissing.subject.filePath}</strong>
              </p>
              <p>
                {removeMissing.subject.message}. Removing it permanently deletes this source together
                with its play history, rating, playlist entries and file-issue note.
              </p>
              {removeMissing.error !== null && <div className="error-banner">{removeMissing.error}</div>}
            </div>
            <div className="comparison-modal-footer">
              <button className="comparison-cancel-btn" onClick={closeRemoveMissing} type="button">Cancel</button>
              <button
                className="comparison-confirm-btn"
                disabled={removeMissing.status === "removing"}
                onClick={applyRemoveMissing}
                type="button"
              >
                {removeMissing.status === "removing" ? "Removing…" : "Remove"}
              </button>
            </div>
          </div>
        </div>
      )}

      {artistFix.phase !== "closed" && (() => {
        const { artistName } = artistFix;
        const checking = artistFix.phase === "checking";
        const result = artistFix.phase === "done" && artistFix.outcome.kind === "ok" ? artistFix.outcome.result : null;
        const error = artistFix.phase === "done" && artistFix.outcome.kind === "err" ? artistFix.outcome.error : null;
        return (
          <div
            className="modal-overlay"
            onClick={closeArtistFix}
            role="dialog"
            aria-modal="true"
          >
            <div className="modal-card" onClick={(e) => e.stopPropagation()}>
              <div className="modal-header">
                <h2>Fix Issues: {artistName}</h2>
                <button className="modal-close-btn" onClick={closeArtistFix} type="button">×</button>
              </div>
              <div className="modal-section">
                {/* Error */}
                {error && (
                  <p className="check-error">Error: {error}</p>
                )}

                {/* Initial state — no checks run yet */}
                {!checking && !result && !error && (
                  <>
                    <p className="check-empty">
                      Run checks to identify potential issues with this artist.
                    </p>
                    <div className="check-actions">
                      <button className="check-run-btn" type="button" onClick={runArtistFixChecks}>
                        Run Checks
                      </button>
                    </div>
                  </>
                )}

                {/* Checking in progress */}
                {checking && (
                  <p className="check-running">Running checks…</p>
                )}

                {/* Check complete: not compound */}
                {result && !result.is_compound && (
                  <div className="check-status check-pass-banner">
                    ✓ All checks passed — no issues found
                  </div>
                )}

                {/* Check complete: compound artist detected */}
                {result && result.is_compound && (
                  <>
                    <div className="check-status check-fail-banner">
                      ✗ Artist appears to be a collaboration
                    </div>
                    <p className="check-meta">
                      Checked {result.total_sources_checked} source file{result.total_sources_checked !== 1 ? "s" : ""}.
                      Found evidence in {result.evidence_count} file{result.evidence_count !== 1 ? "s" : ""}.
                    </p>
                    <div className="check-section">
                      <span className="modal-section-label">Individual artists detected</span>
                      <ul className="check-detail-list">
                        {result.individual_artist_names.map((name) => (
                          <li key={name} className="check-detail-item">{name}</li>
                        ))}
                      </ul>
                    </div>
                  </>
                )}
              </div>
            </div>
          </div>
        );
      })()}

      {contextMenu && (
        <>
          <div
            className="ctx-menu-backdrop"
            onClick={() => setContextMenu(null)}
            onContextMenu={(e) => { e.preventDefault(); setContextMenu(null); }}
          />
          <ul
            ref={contextMenuRef}
            className="ctx-menu"
            style={{ left: contextMenu.x, top: contextMenu.y }}
          >
            {contextMenu.kind === "recording" && (
              <>
                {recordingDetailsMenuItems(contextMenu.recording.id)}
                {contextMenu.recording.source_paths.length === 1 ? (
                  <li>
                    <button
                      className="ctx-menu-item"
                      type="button"
                      onClick={() => {
                        void handleRescanSources(contextMenu.recording.source_paths);
                        setContextMenu(null);
                      }}
                    >
                      Rescan source
                    </button>
                  </li>
                ) : contextMenu.recording.source_paths.length > 1 ? (
                  <li>
                    <button
                      className="ctx-menu-item"
                      type="button"
                      onClick={() => {
                        void handleRescanSources(contextMenu.recording.source_paths);
                        setContextMenu(null);
                      }}
                    >
                      Rescan all sources
                    </button>
                  </li>
                ) : null}
                {contextMenu.recording.source_paths.length === 1 && (
                  <>
                    <li>
                      <button className="ctx-menu-item" type="button" onClick={() => {
                        void handleFileIssue(contextMenu.recording.source_paths[0], manualFileIssue(contextMenu.recording.source_paths[0]));
                        setContextMenu(null);
                      }}>
                        {manualFileIssue(contextMenu.recording.source_paths[0]) === null ? "Record file issue…" : "Edit file issue…"}
                      </button>
                    </li>
                    {manualFileIssue(contextMenu.recording.source_paths[0]) !== null && <li>
                      <button className="ctx-menu-item" type="button" onClick={() => {
                        void handleClearFileIssue(contextMenu.recording.source_paths[0]);
                        setContextMenu(null);
                      }}>Clear file issue</button>
                    </li>}
                  </>
                )}
                {contextMenu.recording.source_paths.length > 1 && (
                  <li>
                    <button
                      className="ctx-menu-item"
                      type="button"
                      onClick={() => {
                        openSplit(contextMenu.recording.id);
                        setContextMenu(null);
                      }}
                    >
                      Split recording...
                    </button>
                  </li>
                )}
              </>
            )}
            {contextMenu.kind === "source" && (
              <>
                {contextMenu.recording_id !== null && recordingDetailsMenuItems(contextMenu.recording_id)}
                <li>
                  <button
                    className="ctx-menu-item"
                    type="button"
                    onClick={() => {
                      void handleRescanSource(contextMenu.path);
                      setContextMenu(null);
                    }}
                  >
                    Rescan source
                  </button>
                </li>
                <li>
                  <button className="ctx-menu-item" type="button" onClick={() => {
                    void handleFileIssue(contextMenu.path, manualFileIssue(contextMenu.path));
                    setContextMenu(null);
                  }}>
                    {manualFileIssue(contextMenu.path) === null ? "Record file issue…" : "Edit file issue…"}
                  </button>
                </li>
                {manualFileIssue(contextMenu.path) !== null && <li>
                  <button className="ctx-menu-item" type="button" onClick={() => {
                    void handleClearFileIssue(contextMenu.path);
                    setContextMenu(null);
                  }}>Clear file issue</button>
                </li>}
                {(() => {
                  const missing = missingFileIssue(contextMenu.path);
                  return missing === undefined ? null : (
                    <>
                      <li>
                        <button className="ctx-menu-item" type="button" onClick={() => {
                          openRelink(missing);
                          setContextMenu(null);
                        }}>Relink missing file…</button>
                      </li>
                      <li>
                        <button className="ctx-menu-item" type="button" onClick={() => {
                          openRemoveMissing(missing);
                          setContextMenu(null);
                        }}>Remove missing file…</button>
                      </li>
                    </>
                  );
                })()}
              </>
            )}
            {contextMenu.kind === "artist" && (
              <>
                <li>
                  <button
                    className="ctx-menu-item"
                    type="button"
                    onClick={() => {
                      dispatchNav({ type: "navigate", nav: { type: "artist", id: contextMenu.artist_id } });
                      setContextMenu(null);
                    }}
                  >
                    View details
                  </button>
                </li>
                <li>
                  <button
                    className="ctx-menu-item"
                    type="button"
                    onClick={() => {
                      openArtistFix(contextMenu.artist_id, contextMenu.artist_name);
                      setContextMenu(null);
                    }}
                  >
                    Fix issues with artist…
                  </button>
                </li>
                <li>
                  <button
                    className="ctx-menu-item"
                    type="button"
                    onClick={() => {
                      void handleRescanArtist(contextMenu.artist_id);
                      setContextMenu(null);
                    }}
                  >
                    Rescan sources
                  </button>
                </li>
              </>
            )}
            {contextMenu.kind === "release_group" && (
              <>
                <li>
                  <button
                    className="ctx-menu-item"
                    type="button"
                    onClick={() => {
                      dispatchNav({ type: "navigate", nav: { type: "release_group", id: contextMenu.release_group_id } });
                      setContextMenu(null);
                    }}
                  >
                    View details
                  </button>
                </li>
                <li>
                  <button
                    className="ctx-menu-item"
                    type="button"
                    onClick={() => {
                      void handleRescanReleaseGroup(contextMenu.release_group_id);
                      setContextMenu(null);
                    }}
                  >
                    Rescan sources
                  </button>
                </li>
              </>
            )}
            {externalCommands.length > 0 && contextMenuPath && (
              <li className="ctx-menu-divider" />
            )}
            {externalCommands.map((cmd) => (
              contextMenuPath ? (
                <li key={cmd.name}>
                  <button
                    className="ctx-menu-item"
                    type="button"
                    onClick={() => {
                      void handleSpawnExternalCommand(cmd.template, contextMenuPath);
                      setContextMenu(null);
                    }}
                  >
                    {cmd.name}
                  </button>
                </li>
              ) : null
            ))}
          </ul>
        </>
      )}

      {pomodoroPrompt && (
        <>
          <div
            className="ctx-menu-backdrop"
            onClick={() => setPomodoroPrompt(null)}
            onContextMenu={(e) => { e.preventDefault(); setPomodoroPrompt(null); }}
          />
          <div
            className="pomodoro-prompt"
            style={{ left: pomodoroPrompt.x, top: pomodoroPrompt.y }}
          >
            <input
              autoFocus
              className="pomodoro-duration-input"
              type="text"
              value={pomodoroPrompt.value}
              onChange={(e) => setPomodoroPrompt({ ...pomodoroPrompt, value: e.target.value })}
              onFocus={(e) => e.target.select()}
              onKeyDown={(e) => {
                if (e.key === "Enter") {
                  submitPomodoroPrompt();
                } else if (e.key === "Escape") {
                  setPomodoroPrompt(null);
                }
              }}
              placeholder="e.g. 55m"
              aria-label="Custom Pomodoro duration"
              title="Pomodoro duration (e.g., 25m, 1h, 1h30m)"
            />
          </div>
        </>
      )}

      {isIssuesPanelOpen ? (
        <section
          className="table-panel issues-panel"
          aria-label="File Issues"
          onMouseEnter={() => { isPointerOverIssuesPanelRef.current = true; }}
          onMouseLeave={() => {
            isPointerOverIssuesPanelRef.current = false;
            flushPendingFileIssues();
          }}
        >
          <div className="modal-header issues-panel-header">
            <h2>File Issues</h2>
            {fileIssues.length > 0 && (
              <span className="issues-panel-count">{fileIssues.length}</span>
            )}
            {pendingFileIssues !== null && (
              <span className="pending-updates-badge">
                Updates pending (will apply when the pointer leaves this panel)
              </span>
            )}
            <button
              className="modal-close-btn"
              onClick={closeIssuesPanel}
              type="button"
              aria-label="Close File Issues"
            >✕</button>
          </div>
          {issuesRefreshError !== null && (
            <p className="issue-refresh-error" role="alert">
              Couldn't refresh file issues: {issuesRefreshError}
            </p>
          )}
          <div className="issues-panel-body">
            {fileIssues.length === 0 && issuesRefreshError === null && (
              <p className="issue-empty">No file issues recorded.</p>
            )}
            {/* Mounted even when empty, so a pending reveal is always resolved (scroll or give up). */}
            <FileIssueList
              issues={fileIssues}
              firstDupIndexByFile={firstDupIndexByFile}
              deletingBackups={deletingBackups}
              actions={issueActions}
              revealPaths={hasFetchedSinceOpen ? revealPaths : null}
              onRevealHandled={clearRevealPaths}
            />
          </div>
        </section>
      ) : null}

      <footer className="status-bar">
        <span className={`status-bar-indicator ${bootstrap?.import_progress.is_running || pendingJobs > 0 || integrityProgress ? "status-bar-indicator-active" : ""}`} />
        <span>Scanned {bootstrap?.import_progress.scanned ?? 0}</span>
        <span className="status-bar-sep">·</span>
        <span>Imported {bootstrap?.import_progress.imported ?? 0}</span>
        <span className="status-bar-sep">·</span>
        <span className={bootstrap?.import_progress.errors ? "status-bar-errors" : ""}>
          Errors {bootstrap?.import_progress.errors ?? 0}
        </span>
        {bootstrap?.import_progress.current_path ? (
          <>
            <span className="status-bar-sep">·</span>
            <span className="status-bar-path" title={bootstrap.import_progress.current_path}>
              {bootstrap.import_progress.current_path}
            </span>
          </>
        ) : null}
        {(bootstrap?.import_progress.fingerprinting_count ?? 0) > 0 ? (
          <>
            <span className="status-bar-sep">·</span>
            <span>
              Fingerprinting {bootstrap!.import_progress.fingerprinting_count} song{bootstrap!.import_progress.fingerprinting_count !== 1 ? "s" : ""} using {fingerprintCores} CPU core{fingerprintCores !== 1 ? "s" : ""}
            </span>
          </>
        ) : null}
        {pendingJobs > 0 ? (
          <>
            <span className="status-bar-sep">·</span>
            <span>{currentJobType === "delete" ? "Deleting" : "Processing"} {pendingJobs} job{pendingJobs !== 1 ? "s" : ""}</span>
          </>
        ) : null}
        {integrityProgress ? (
          <>
            <span className="status-bar-sep">·</span>
            <span>Checking audio integrity {integrityProgress.done}/{integrityProgress.total}</span>
          </>
        ) : null}
        <span className="status-bar-sep">·</span>
        <button
          className={`status-bar-warning${fileIssues.length === 0 ? " status-bar-warning-none" : ""}${isIssuesPanelOpen ? " status-bar-warning-active" : ""}`}
          onClick={() => { if (isIssuesPanelOpen) closeIssuesPanel(); else setIsIssuesPanelOpen(true); }}
          type="button"
          aria-expanded={isIssuesPanelOpen}
          title={`${fileIssues.length} file issue${fileIssues.length !== 1 ? "s" : ""} (click to ${isIssuesPanelOpen ? "hide" : "show"} the File Issues panel)`}
        >
          ⚠ {fileIssues.length}
        </button>
      </footer>
    </main>
  );
}

export default App;
