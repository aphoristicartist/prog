use std::{
    fs::{self, OpenOptions},
    ops::{Deref, DerefMut},
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard},
    thread,
    time::Duration,
};

use chrono::{DateTime, SecondsFormat, Utc};
use redb::{Database, DatabaseError, ReadableDatabase, ReadableTable, TableDefinition};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::{
    ACTION_INTENT_SCHEMA, ActionIntent, CacheEntryMeta, CallProvenance, CaptureCompleteness,
    CoreError, CursorRecord, EvidenceAvailability, OBSERVATION_SCHEMA, ObservationLineage,
    ObservationRecord, OpenFailures, PersistedPayload, READBACK_VERIFICATION_SCHEMA,
    ReadbackVerificationReceipt, RedactedPayload, RedactionPolicy, Result, SESSION_SCHEMA,
    SessionEvent, SessionTrail, SourceProfile, StorageBudget, VERIFICATION_SCHEMA, ValidatedCursor,
    VerificationObligation, canonical_json, validate_source_profile,
};

const PAYLOADS: TableDefinition<&str, &[u8]> = TableDefinition::new("payloads");
const ENTRIES: TableDefinition<&str, &[u8]> = TableDefinition::new("entries");
const CURSORS: TableDefinition<&str, &[u8]> = TableDefinition::new("cursors");
const SESSIONS: TableDefinition<&str, &[u8]> = TableDefinition::new("sessions");
const OBSERVATIONS: TableDefinition<&str, &[u8]> = TableDefinition::new("observations");
const OBSERVATION_LINEAGE: TableDefinition<&str, &[u8]> =
    TableDefinition::new("observation_lineage");
const OBLIGATIONS: TableDefinition<&str, &[u8]> = TableDefinition::new("obligations");
const ACTION_INTENTS: TableDefinition<&str, &[u8]> = TableDefinition::new("action_intents");
const READBACK_RECEIPTS: TableDefinition<&str, &[u8]> = TableDefinition::new("readback_receipts");
const STATE: TableDefinition<&str, &[u8]> = TableDefinition::new("state");
const CURRENT_SESSION_KEY: &str = "current_session";
const STORE_SCHEMA_KEY: &str = "store_schema";
const LATEST_OBSERVATION_KEY: &str = "latest_observation";
const STORAGE_BUDGET_KEY: &str = "storage_budget";
const NEXT_SWEEP_KEY: &str = "next_sweep_at";
/// Set in the transaction that removes payloads and cleared once their text is
/// erased, so an interrupted purge is finished by the next sweep.
const UNERASED_KEY: &str = "unerased_pages";
/// Expired entries are no longer served, but deltas and receipts can still
/// need their payload as a baseline. After this many more days they go.
const EXPIRED_GRACE_DAYS: i64 = 7;
const SWEEP_INTERVAL_HOURS: i64 = 1;
/// Erasing holds the database for a few seconds per 100 MB. Above this size a
/// capture does not pay for it; an explicit purge still does.
const AUTOMATIC_ERASE_MAX_FILE_BYTES: u64 = 256 * 1024 * 1024;
/// Holds nothing but overwrites of freed pages, and only during a scrub.
const SCRUB: TableDefinition<u64, &[u8]> = TableDefinition::new("scrub");
const STORE_OPEN_ATTEMPTS: usize = 200;
/// Reopening after [`Store::release`] waits longer, about 20 seconds: an
/// operation has already run, and giving up loses its result.
const STORE_REOPEN_ATTEMPTS: usize = 800;
const STORE_RETRY_INITIAL_DELAY: Duration = Duration::from_millis(2);
const STORE_RETRY_MAX_DELAY: Duration = Duration::from_millis(25);
// Pre-release storage is intentionally reset, rather than migrated, whenever
// an immutable-record invariant changes. This is a contract identity, not a
// compatibility version.
const STORE_SCHEMA: &str = "prog.store.coding_completion_evidence";

/// Longest accepted TTL and retention age: 100 years. Longer values are a
/// mistake, and far enough out they no longer name a representable date.
pub const MAX_LIFETIME_SECONDS: u64 = 3_155_760_000;

#[derive(Debug)]
pub struct Store {
    dir: PathBuf,
    db: Mutex<Option<Database>>,
    reopen_attempts: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub struct CacheList {
    pub entries: Vec<CacheEntryMeta>,
    /// Stored items, including those not listed here.
    #[serde(default)]
    pub total: usize,
    /// Offset of the next page. Absent when nothing older is left.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_offset: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub struct ObservationList {
    pub observations: Vec<ObservationRecord>,
    /// Stored items, including those not listed here.
    #[serde(default)]
    pub total: usize,
    /// Offset of the next page. Absent when nothing older is left.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_offset: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub struct ObligationList {
    pub obligations: Vec<VerificationObligation>,
}

#[derive(Debug, Clone, Default)]
pub struct NewObservation {
    pub payload_hash: String,
    pub availability: EvidenceAvailability,
    pub invocation_fingerprint: String,
    pub source_id: String,
    pub operation: String,
    pub comparison_family: Option<String>,
    pub selection: crate::SelectionCoverage,
    pub captured_at: Option<String>,
    pub duration_ms: Option<u64>,
    pub status: Option<String>,
    pub capture: CaptureCompleteness,
    pub redacted: bool,
    pub provider: Option<String>,
    pub parser: Option<String>,
    pub lens: Option<String>,
    pub workspace_state: Option<crate::WorkspaceState>,
    pub source_state: Option<crate::SourceStateToken>,
    pub source_validity: crate::SourceValidity,
    pub lineage: ObservationLineage,
    pub provenance: Option<CallProvenance>,
    pub cache_key: Option<String>,
    pub extra: serde_json::Map<String, Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub struct PurgeSummary {
    pub purged_entries: usize,
    pub purged_payloads: usize,
    pub purged_cursors: usize,
    #[serde(default)]
    pub purged_sessions: usize,
    #[serde(default)]
    pub purged_observations: usize,
    /// Bytes the database file shrank by. Removed text is erased from the
    /// file, not only unlinked.
    #[serde(default)]
    pub reclaimed_bytes: u64,
}

/// Result of enforcing a maximum retained size over redacted payload blobs.
/// Payloads are deduplicated by content hash, so byte accounting is per blob,
/// while eviction removes every cache entry that points at a selected blob.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub struct StorageQuotaSummary {
    pub max_payload_bytes: u64,
    pub payload_bytes_before: u64,
    pub payload_bytes_retained: u64,
    pub evicted_entries: usize,
    pub evicted_payloads: usize,
    pub evicted_cursors: usize,
    pub metadata_only_observations: usize,
}

/// The actual result of applying the store's durable retention policy. Age and
/// byte limits are independent: an absent summary means that dimension was
/// unbounded rather than silently borrowing another budget.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub struct StorageBudgetSummary {
    pub budget: StorageBudget,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub age_purge: Option<PurgeSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota: Option<StorageQuotaSummary>,
}

#[derive(Debug, Clone, Default)]
pub struct NewSessionEvent {
    pub kind: String,
    pub cursor: Option<String>,
    pub path: Option<String>,
    pub evidence_ref: Option<String>,
    pub summary: Option<String>,
    pub extra: serde_json::Map<String, serde_json::Value>,
}

impl Store {
    pub fn open(dir: impl AsRef<Path>) -> Result<Self> {
        Self::open_inner(dir.as_ref(), true)
    }

    /// Open without writing the pre-release reset notice to stderr. For
    /// callers whose stderr must stay byte-identical to a wrapped tool's
    /// output, such as PATH shims.
    pub fn open_silently(dir: impl AsRef<Path>) -> Result<Self> {
        Self::open_inner(dir.as_ref(), false)
    }

    fn open_inner(dir: &Path, announce_reset: bool) -> Result<Self> {
        let dir = dir.to_path_buf();
        let profiles = dir.join("profiles");
        let cache = dir.join("cache");
        let logs = dir.join("logs");
        // A directory that already exists may be the user's own (`--dir .`), so
        // its permissions stay. Everything below it that holds data is private.
        for path in [&profiles, &cache, &logs] {
            refuse_link(path)?;
        }
        for path in [&dir, &profiles, &cache, &logs] {
            create_private_dir(path)?;
        }

        let db_path = cache.join("data.redb");
        let store_existed = db_path.exists();
        let db = open_database_with_retry(&db_path)?;
        set_file_permissions(&db_path)?;

        let write = db.begin_write().map_err(CoreError::storage)?;
        {
            write.open_table(PAYLOADS).map_err(CoreError::storage)?;
            write.open_table(ENTRIES).map_err(CoreError::storage)?;
            write.open_table(CURSORS).map_err(CoreError::storage)?;
            write.open_table(SESSIONS).map_err(CoreError::storage)?;
            write.open_table(OBSERVATIONS).map_err(CoreError::storage)?;
            write
                .open_table(OBSERVATION_LINEAGE)
                .map_err(CoreError::storage)?;
            write.open_table(OBLIGATIONS).map_err(CoreError::storage)?;
            write
                .open_table(ACTION_INTENTS)
                .map_err(CoreError::storage)?;
            write
                .open_table(READBACK_RECEIPTS)
                .map_err(CoreError::storage)?;
            write.open_table(STATE).map_err(CoreError::storage)?;
        }
        write.commit().map_err(CoreError::storage)?;

        let read = db.begin_read().map_err(CoreError::storage)?;
        let state = read.open_table(STATE).map_err(CoreError::storage)?;
        let store_schema = state
            .get(STORE_SCHEMA_KEY)
            .map_err(CoreError::storage)?
            .map(|value| String::from_utf8_lossy(value.value()).into_owned());
        drop(state);
        drop(read);
        if store_schema.as_deref() != Some(STORE_SCHEMA) {
            let write = db.begin_write().map_err(CoreError::storage)?;
            let dropped;
            {
                let mut entries = write.open_table(ENTRIES).map_err(CoreError::storage)?;
                let mut payloads = write.open_table(PAYLOADS).map_err(CoreError::storage)?;
                let mut cursors = write.open_table(CURSORS).map_err(CoreError::storage)?;
                let mut sessions = write.open_table(SESSIONS).map_err(CoreError::storage)?;
                let mut observations =
                    write.open_table(OBSERVATIONS).map_err(CoreError::storage)?;
                let mut observation_lineage = write
                    .open_table(OBSERVATION_LINEAGE)
                    .map_err(CoreError::storage)?;
                let mut obligations = write.open_table(OBLIGATIONS).map_err(CoreError::storage)?;
                let mut action_intents = write
                    .open_table(ACTION_INTENTS)
                    .map_err(CoreError::storage)?;
                let mut readback_receipts = write
                    .open_table(READBACK_RECEIPTS)
                    .map_err(CoreError::storage)?;
                let mut state = write.open_table(STATE).map_err(CoreError::storage)?;
                // The retention policy is the user's setting, not cached data.
                let retention = state
                    .get(STORAGE_BUDGET_KEY)
                    .map_err(CoreError::storage)?
                    .map(|value| value.value().to_vec())
                    .filter(|value| serde_json::from_slice::<StorageBudget>(value).is_ok());
                dropped = if store_existed {
                    retain_none(&mut entries)?
                        + retain_none(&mut payloads)?
                        + retain_none(&mut cursors)?
                        + retain_none(&mut sessions)?
                        + retain_none(&mut observations)?
                        + retain_none(&mut observation_lineage)?
                        + retain_none(&mut obligations)?
                        + retain_none(&mut action_intents)?
                        + retain_none(&mut readback_receipts)?
                        + retain_none(&mut state)?
                } else {
                    0
                };
                state
                    .insert(STORE_SCHEMA_KEY, STORE_SCHEMA.as_bytes())
                    .map_err(CoreError::storage)?;
                if let Some(retention) = retention {
                    state
                        .insert(STORAGE_BUDGET_KEY, retention.as_slice())
                        .map_err(CoreError::storage)?;
                }
            }
            write.commit().map_err(CoreError::storage)?;
            if store_existed && announce_reset {
                eprintln!("{}", store_reset_notice(&dir, dropped));
            }
        }

        Ok(Self {
            dir,
            db: Mutex::new(Some(db)),
            reopen_attempts: STORE_REOPEN_ATTEMPTS,
        })
    }

    /// The store's root directory (the `--dir` it was opened with).
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn open_database(&self) -> Result<StoreDatabaseGuard<'_>> {
        let mut guard = self
            .db
            .lock()
            .map_err(|_| CoreError::storage("store handle mutex was poisoned"))?;
        if guard.is_none() {
            // The handle is only absent after `release`, so an external
            // operation has run and a plain retry could repeat its effects.
            let path = self.dir.join("cache/data.redb");
            refuse_link(&path)?;
            let db = open_store_handle_with_policy(
                || Database::create(&path),
                self.reopen_attempts,
                STORE_RETRY_INITIAL_DELAY,
                STORE_RETRY_MAX_DELAY,
            )
            .map_err(|error| match error {
                CoreError::StorageBusy { attempts, message } => CoreError::CaptureNotSaved {
                    attempts,
                    message,
                    saved_to: None,
                },
                error => error,
            })?;
            *guard = Some(db);
        }
        Ok(StoreDatabaseGuard { guard })
    }

    fn open_read_only_database(&self) -> Result<StoreDatabaseGuard<'_>> {
        self.open_database()
    }

    /// Drop this process's redb handle before waiting on an external source.
    /// The next store operation reopens it through the bounded retry path.
    pub fn release(&self) -> Result<()> {
        self.db
            .lock()
            .map_err(|_| CoreError::storage("store handle mutex was poisoned"))?
            .take();
        Ok(())
    }

    /// Persist a redacted payload. When the store cannot be reopened after the
    /// operation ran, the payload is kept in a private file instead, and the
    /// error names it.
    pub fn put_payload(&self, payload: &RedactedPayload) -> Result<String> {
        let bytes = serde_json::to_vec(payload.as_value())?;
        let digest = hex_sha256(&bytes);
        let hash = format!("sha256:{digest}");
        let db = self.open_database().map_err(|error| match error {
            CoreError::CaptureNotSaved {
                attempts, message, ..
            } => CoreError::CaptureNotSaved {
                attempts,
                message,
                saved_to: self
                    .keep_unsaved(&digest, &bytes)
                    .ok()
                    .map(|path| path.display().to_string()),
            },
            error => error,
        })?;
        let write = db.begin_write().map_err(CoreError::storage)?;
        {
            let mut table = write.open_table(PAYLOADS).map_err(CoreError::storage)?;
            table
                .insert(hash.as_str(), bytes.as_slice())
                .map_err(CoreError::storage)?;
        }
        write.commit().map_err(CoreError::storage)?;
        Ok(hash)
    }

    fn unsaved_dir(&self) -> PathBuf {
        self.dir.join("cache/unsaved")
    }

    fn keep_unsaved(&self, digest: &str, bytes: &[u8]) -> Result<PathBuf> {
        let dir = self.unsaved_dir();
        refuse_link(&dir)?;
        create_private_dir(&dir)?;
        let path = dir.join(format!("{digest}.json"));
        write_private_atomically(&path, bytes)?;
        Ok(path)
    }

    /// Remove results kept outside the database, or only those last written
    /// before `cutoff`.
    fn purge_unsaved(&self, cutoff: Option<DateTime<Utc>>) -> Result<()> {
        for entry in own_files(&self.unsaved_dir())? {
            let is_kept_result = entry.file_name().to_str().is_some_and(|name| {
                name.strip_suffix(".tmp")
                    .unwrap_or(name)
                    .strip_suffix(".json")
                    .is_some_and(|digest| {
                        digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit())
                    })
            });
            if !is_kept_result {
                continue;
            }
            let removed = match cutoff {
                Some(cutoff) => entry
                    .metadata()
                    .and_then(|metadata| metadata.modified())
                    .map(|modified| DateTime::<Utc>::from(modified) <= cutoff),
                None => Ok(true),
            }
            .and_then(|expired| {
                if expired {
                    fs::remove_file(entry.path())
                } else {
                    Ok(())
                }
            });
            match removed {
                // Another purge was faster.
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                other => other?,
            }
        }
        Ok(())
    }

    /// Read the durable retention policy. Stores created before this policy
    /// existed behave explicitly as unbounded defaults.
    pub fn storage_budget(&self) -> Result<StorageBudget> {
        let db = self.open_read_only_database()?;
        let read = db.begin_read().map_err(CoreError::storage)?;
        let state = read.open_table(STATE).map_err(CoreError::storage)?;
        let Some(value) = state.get(STORAGE_BUDGET_KEY).map_err(CoreError::storage)? else {
            return Ok(StorageBudget::default());
        };
        Ok(serde_json::from_slice(value.value())?)
    }

    /// Persist a retention policy. Applying it immediately prevents a policy
    /// update from leaving a store above its declared limits until a later
    /// capture happens.
    ///
    /// An out-of-range age is rejected before anything is written.
    pub fn set_storage_budget(&self, budget: &StorageBudget) -> Result<StorageBudgetSummary> {
        if let Some(max_age_seconds) = budget.max_age_seconds {
            validate_lifetime("cache retention", "max_age_seconds", max_age_seconds)?;
        }
        let bytes = serde_json::to_vec(budget)?;
        let db = self.open_database()?;
        let write = db.begin_write().map_err(CoreError::storage)?;
        {
            let mut state = write.open_table(STATE).map_err(CoreError::storage)?;
            state
                .insert(STORAGE_BUDGET_KEY, bytes.as_slice())
                .map_err(CoreError::storage)?;
        }
        write.commit().map_err(CoreError::storage)?;
        drop(db);
        let summary = self.enforce_storage_budget(Utc::now())?;
        let evicted = summary
            .quota
            .as_ref()
            .map_or(0, |quota| quota.evicted_payloads)
            + summary
                .age_purge
                .as_ref()
                .map_or(0, |purge| purge.purged_payloads);
        if evicted > 0 {
            self.erase_free_pages()?;
        }
        Ok(summary)
    }

    /// Apply the durable retention policy. This is intentionally callable on
    /// every write and after policy changes; each component is idempotent.
    pub fn enforce_storage_budget(&self, now: DateTime<Utc>) -> Result<StorageBudgetSummary> {
        self.enforce_storage_budget_after(now, None)
    }

    fn enforce_storage_budget_after(
        &self,
        now: DateTime<Utc>,
        just_written: Option<&str>,
    ) -> Result<StorageBudgetSummary> {
        let budget = self.storage_budget()?;
        let age_purge = budget
            .max_age_seconds
            .map(|max_age_seconds| self.purge_entries_older_than(now, max_age_seconds))
            .transpose()?;
        let quota = budget
            .max_payload_bytes
            .map(|max_payload_bytes| self.evict_to_payload_quota(max_payload_bytes, just_written))
            .transpose()?;
        Ok(StorageBudgetSummary {
            budget,
            age_purge,
            quota,
        })
    }

    /// Return the digest used for persisted payload identity without storing
    /// bytes. Sensitive and explicitly non-cacheable captures still need an
    /// immutable, redacted payload reference in their metadata record.
    pub fn payload_hash(payload: &RedactedPayload) -> Result<String> {
        let bytes = serde_json::to_vec(payload.as_value())?;
        Ok(format!("sha256:{}", hex_sha256(&bytes)))
    }

    /// Append one immutable capture record. This method intentionally has no
    /// update counterpart: cache reuse records access elsewhere and must not
    /// rewrite the original execution evidence.
    pub fn record_observation(&self, input: NewObservation) -> Result<ObservationRecord> {
        validate_observation_input(&input)?;
        let redaction = RedactionPolicy::default();
        let (redacted_extra, _) = redaction.apply_persistence(&Value::Object(input.extra));
        let mut selection = input.selection;
        for scope in &mut selection.scopes {
            *scope = redaction.redact_text(scope).0;
        }
        let comparison_family = input.comparison_family.map(|family| {
            let (safe, count) = redaction.redact_text(&family);
            if count > 0 {
                // Families that differ only in a secret now look the same.
                selection.exhaustive = false;
                selection
                    .extra
                    .remove(crate::SELECTION_EXCLUDES_SKIPPED_TESTS);
            }
            safe
        });
        let mut record = ObservationRecord {
            schema: OBSERVATION_SCHEMA.to_string(),
            observation_id: format!("obs_{}", Uuid::new_v4().simple()),
            payload_hash: input.payload_hash,
            availability: input.availability,
            invocation_fingerprint: input.invocation_fingerprint,
            source_id: input.source_id,
            operation: input.operation,
            comparison_family,
            selection,
            captured_at: input.captured_at.unwrap_or_else(|| format_time(Utc::now())),
            duration_ms: input.duration_ms,
            status: input.status,
            capture: input.capture,
            redacted: input.redacted,
            provider: input.provider,
            parser: input.parser,
            lens: input.lens,
            workspace_state: input
                .workspace_state
                .or_else(|| std::env::current_dir().ok().map(crate::capture_workspace)),
            source_state: input.source_state,
            source_validity: input.source_validity,
            lineage: input.lineage,
            provenance: input.provenance,
            cache_key: input.cache_key,
            extra: redacted_extra.as_object().cloned().unwrap_or_default(),
        };
        let db = self.open_database()?;
        let write = db.begin_write().map_err(CoreError::storage)?;
        {
            // Link each capture to the previous capture of the same canonical
            // invocation inside the same write transaction, so "the run before
            // this one" is an exact pointer rather than a timestamp guess
            // (`captured_at` has one-second resolution).
            let mut state = write.open_table(STATE).map_err(CoreError::storage)?;
            let latest_key = format!("invocation_latest\0{}", record.invocation_fingerprint);
            let previous = state
                .get(latest_key.as_str())
                .map_err(CoreError::storage)?
                .map(|value| String::from_utf8_lossy(value.value()).into_owned());
            if record.lineage.supersedes_id.is_none() {
                record.lineage.supersedes_id = previous;
            }
            state
                .insert(latest_key.as_str(), record.observation_id.as_bytes())
                .map_err(CoreError::storage)?;
            state
                .insert(LATEST_OBSERVATION_KEY, record.observation_id.as_bytes())
                .map_err(CoreError::storage)?;
        }
        let bytes = serde_json::to_vec(&record)?;
        {
            let mut table = write.open_table(OBSERVATIONS).map_err(CoreError::storage)?;
            let mut lineage = write
                .open_table(OBSERVATION_LINEAGE)
                .map_err(CoreError::storage)?;
            table
                .insert(record.observation_id.as_str(), bytes.as_slice())
                .map_err(CoreError::storage)?;
            for related_id in observation_lineage_ids(&record.lineage) {
                let key = observation_index_key(related_id, &record.observation_id);
                lineage
                    .insert(key.as_str(), b"".as_slice())
                    .map_err(CoreError::storage)?;
            }
        }
        write.commit().map_err(CoreError::storage)?;
        Ok(record)
    }

    /// The most recently recorded observation, by write order rather than
    /// the second-resolution `captured_at` timestamp.
    pub fn latest_observation(&self) -> Result<Option<ObservationRecord>> {
        let latest = {
            let db = self.open_read_only_database()?;
            let read = db.begin_read().map_err(CoreError::storage)?;
            let state = match read.open_table(STATE) {
                Ok(state) => state,
                Err(redb::TableError::TableDoesNotExist(_)) => return Ok(None),
                Err(error) => return Err(CoreError::storage(error)),
            };
            state
                .get(LATEST_OBSERVATION_KEY)
                .map_err(CoreError::storage)?
                .map(|value| String::from_utf8_lossy(value.value()).into_owned())
        };
        match latest {
            Some(id) => self.get_observation(&id),
            None => Ok(None),
        }
    }

    /// Remember what was still open after a run. This is derived from recorded
    /// observations and never replaces one.
    pub fn put_open_failures(&self, observation_id: &str, open: &OpenFailures) -> Result<()> {
        let bytes = serde_json::to_vec(open)?;
        let db = self.open_database()?;
        let write = db.begin_write().map_err(CoreError::storage)?;
        {
            let mut state = write.open_table(STATE).map_err(CoreError::storage)?;
            state
                .insert(open_failures_key(observation_id).as_str(), bytes.as_slice())
                .map_err(CoreError::storage)?;
        }
        write.commit().map_err(CoreError::storage)
    }

    pub fn get_open_failures(&self, observation_id: &str) -> Result<Option<OpenFailures>> {
        let db = self.open_read_only_database()?;
        let read = db.begin_read().map_err(CoreError::storage)?;
        let state = read.open_table(STATE).map_err(CoreError::storage)?;
        let Some(value) = state
            .get(open_failures_key(observation_id).as_str())
            .map_err(CoreError::storage)?
        else {
            return Ok(None);
        };
        Ok(Some(serde_json::from_slice(value.value())?))
    }

    pub fn get_observation(&self, observation_id: &str) -> Result<Option<ObservationRecord>> {
        let db = self.open_read_only_database()?;
        let read = db.begin_read().map_err(CoreError::storage)?;
        let table = read.open_table(OBSERVATIONS).map_err(CoreError::storage)?;
        let Some(value) = table.get(observation_id).map_err(CoreError::storage)? else {
            return Ok(None);
        };
        Ok(Some(serde_json::from_slice(value.value())?))
    }

    /// List retained records in newest-first, deterministic order. Callers may
    /// request at most 100 records to avoid turning metadata into a new large
    /// observation surface.
    /// The newest observations. At most 100 are returned at once.
    pub fn list_observations(&self, limit: usize) -> Result<ObservationList> {
        self.list_observations_page(0, limit)
    }

    pub fn list_observations_page(&self, offset: usize, limit: usize) -> Result<ObservationList> {
        let limit = limit.min(100);
        let db = self.open_read_only_database()?;
        let read = db.begin_read().map_err(CoreError::storage)?;
        let table = read.open_table(OBSERVATIONS).map_err(CoreError::storage)?;
        let mut observations = Vec::new();
        for entry in table.iter().map_err(CoreError::storage)? {
            let (_, value) = entry.map_err(CoreError::storage)?;
            observations.push(serde_json::from_slice::<ObservationRecord>(value.value())?);
        }
        observations.sort_by(|left, right| {
            right
                .captured_at
                .cmp(&left.captured_at)
                .then_with(|| right.observation_id.cmp(&left.observation_id))
        });
        let (observations, total, next_offset) = page_of(observations, offset, limit);
        Ok(ObservationList {
            observations,
            total,
            next_offset,
        })
    }

    pub fn get_payload(&self, hash: &str) -> Result<Option<PersistedPayload>> {
        let db = self.open_read_only_database()?;
        let read = db.begin_read().map_err(CoreError::storage)?;
        let table = read.open_table(PAYLOADS).map_err(CoreError::storage)?;
        let Some(bytes) = table.get(hash).map_err(CoreError::storage)? else {
            return Ok(None);
        };
        Ok(Some(PersistedPayload::from_store(serde_json::from_slice(
            bytes.value(),
        )?)))
    }

    pub fn cache_key(source_id: &str, operation: &str, args: &Value) -> Result<String> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(source_id.as_bytes());
        bytes.push(0);
        bytes.extend_from_slice(operation.as_bytes());
        bytes.push(0);
        bytes.extend_from_slice(&canonical_json(args)?);
        Ok(format!("sha256:{}", hex_sha256(&bytes)))
    }

    /// Persist a cache entry and enforce the durable retention policy before
    /// returning. `false` means the new entry was immediately evicted by that
    /// policy and must not be used to mint a cursor.
    pub fn put_entry(&self, key: &str, meta: &CacheEntryMeta) -> Result<bool> {
        if !meta.cacheable || meta.sensitive {
            return Ok(false);
        }
        let bytes = serde_json::to_vec(meta)?;
        let db = self.open_database()?;
        let write = db.begin_write().map_err(CoreError::storage)?;
        {
            let mut table = write.open_table(ENTRIES).map_err(CoreError::storage)?;
            table
                .insert(key, bytes.as_slice())
                .map_err(CoreError::storage)?;
        }
        write.commit().map_err(CoreError::storage)?;
        drop(db);
        let now = Utc::now();
        self.enforce_storage_budget_after(now, Some(key))?;
        let retained = self.read_entry(key)?.is_some();
        // Housekeeping must not fail a capture that is already saved. A sweep
        // that did not finish stays due.
        if self.sweep_is_due(now).unwrap_or(false) {
            let _ = self.sweep(now);
        }
        Ok(retained)
    }

    /// True once per interval. A new store starts its first interval here, so
    /// no sweep is charged to the first capture.
    fn sweep_is_due(&self, now: DateTime<Utc>) -> Result<bool> {
        let due = {
            let db = self.open_read_only_database()?;
            let read = db.begin_read().map_err(CoreError::storage)?;
            let state = read.open_table(STATE).map_err(CoreError::storage)?;
            state
                .get(NEXT_SWEEP_KEY)
                .map_err(CoreError::storage)?
                .map(|value| String::from_utf8_lossy(value.value()).into_owned())
        };
        match due {
            Some(due) => Ok(is_expired(&due, now)),
            None => {
                // Stores from older versions can hold text they never erased.
                self.update_state(|state| set_flag(state, UNERASED_KEY))?;
                self.schedule_sweep(now)?;
                Ok(false)
            }
        }
    }

    fn schedule_sweep(&self, now: DateTime<Utc>) -> Result<()> {
        let next = format_time(expiry_time(now, SWEEP_INTERVAL_HOURS * 3600));
        self.update_state(|state| {
            state
                .insert(NEXT_SWEEP_KEY, next.as_bytes())
                .map_err(CoreError::storage)?;
            Ok(())
        })
    }

    fn update_state(
        &self,
        update: impl FnOnce(&mut redb::Table<'_, &str, &[u8]>) -> Result<()>,
    ) -> Result<()> {
        let db = self.open_database()?;
        let write = db.begin_write().map_err(CoreError::storage)?;
        {
            let mut state = write.open_table(STATE).map_err(CoreError::storage)?;
            update(&mut state)?;
        }
        write.commit().map_err(CoreError::storage)
    }

    fn has_unerased_pages(&self) -> Result<bool> {
        let db = self.open_read_only_database()?;
        let read = db.begin_read().map_err(CoreError::storage)?;
        let state = read.open_table(STATE).map_err(CoreError::storage)?;
        Ok(state
            .get(UNERASED_KEY)
            .map_err(CoreError::storage)?
            .is_some())
    }

    /// Remove entries that expired more than the grace period ago, and erase
    /// the text of everything evicted since the last sweep.
    fn sweep(&self, now: DateTime<Utc>) -> Result<()> {
        if let Some(cutoff) = now.checked_sub_signed(chrono::TimeDelta::days(EXPIRED_GRACE_DAYS)) {
            self.remove_expired(cutoff)?;
        }
        let file_bytes = fs::metadata(self.dir.join("cache/data.redb"))?.len();
        if file_bytes <= AUTOMATIC_ERASE_MAX_FILE_BYTES && self.has_unerased_pages()? {
            self.erase_free_pages()?;
        }
        self.schedule_sweep(now)
    }

    /// Overwrite every free page of the database, then shrink the file.
    ///
    /// redb only unlinks removed values. Their bytes stay in free pages until
    /// something reuses the page, compaction alone can leave such pages inside
    /// the shrunken file, and a leaf shortened in place keeps the removed bytes
    /// after its last row. Returns the number of bytes the file shrank.
    fn erase_free_pages(&self) -> Result<u64> {
        let path = self.dir.join("cache/data.redb");
        let file_len = || fs::metadata(&path).map(|metadata| metadata.len());
        let before = file_len()?;
        let mut db = self.open_database()?;
        let write = db.begin_write().map_err(CoreError::storage)?;
        let page_size = write.stats().map_err(CoreError::storage)?.page_size();
        for table in [PAYLOADS, ENTRIES, CURSORS] {
            let mut table = write.open_table(table).map_err(CoreError::storage)?;
            rewrite_shared_leaves(&mut table, page_size)?;
        }
        write.commit().map_err(CoreError::storage)?;
        db.compact().map_err(CoreError::storage)?;

        let write = db.begin_write().map_err(CoreError::storage)?;
        let stats = write.stats().map_err(CoreError::storage)?;
        let page_size = u64::try_from(page_size).unwrap_or(4096).max(512);
        let free_pages = (file_len()? / page_size).saturating_sub(stats.allocated_pages());
        // One value per page: two of these do not fit into one.
        let filler = vec![0u8; usize::try_from(page_size - page_size / 8).unwrap_or(3584)];
        {
            let mut scrub = write.open_table(SCRUB).map_err(CoreError::storage)?;
            for page in 0..=free_pages {
                scrub
                    .insert(page, filler.as_slice())
                    .map_err(CoreError::storage)?;
            }
        }
        write.commit().map_err(CoreError::storage)?;
        let write = db.begin_write().map_err(CoreError::storage)?;
        write.delete_table(SCRUB).map_err(CoreError::storage)?;
        {
            let mut state = write.open_table(STATE).map_err(CoreError::storage)?;
            state.remove(UNERASED_KEY).map_err(CoreError::storage)?;
        }
        write.commit().map_err(CoreError::storage)?;
        db.compact().map_err(CoreError::storage)?;
        drop(db);
        Ok(before.saturating_sub(file_len()?))
    }

    pub fn get_entry(&self, key: &str) -> Result<Option<CacheEntryMeta>> {
        self.get_entry_at(key, Utc::now())
    }

    pub fn get_entry_at(&self, key: &str, now: DateTime<Utc>) -> Result<Option<CacheEntryMeta>> {
        let Some(meta) = self.read_entry(key)? else {
            return Ok(None);
        };
        if is_expired(&meta.expires_at, now) {
            self.mark_observations_expired(meta.observation_id.as_deref())?;
            return Ok(None);
        }
        Ok(Some(meta))
    }

    /// The newest cache entries.
    pub fn list_entries(&self, limit: usize) -> Result<CacheList> {
        self.list_entries_page(0, limit)
    }

    pub fn list_entries_page(&self, offset: usize, limit: usize) -> Result<CacheList> {
        let db = self.open_read_only_database()?;
        let read = db.begin_read().map_err(CoreError::storage)?;
        let table = read.open_table(ENTRIES).map_err(CoreError::storage)?;
        let mut entries: Vec<CacheEntryMeta> = Vec::new();
        for entry in table.iter().map_err(CoreError::storage)? {
            let (_, value) = entry.map_err(CoreError::storage)?;
            entries.push(serde_json::from_slice(value.value())?);
        }
        entries.sort_by(|left, right| {
            right
                .created_at
                .cmp(&left.created_at)
                .then_with(|| right.key.cmp(&left.key))
        });
        let (entries, total, next_offset) = page_of(entries, offset, limit);
        Ok(CacheList {
            entries,
            total,
            next_offset,
        })
    }

    pub fn create_cursor(
        &self,
        cache_key: &str,
        source_id: &str,
        operation: &str,
        root_path: &str,
        ttl_seconds: i64,
    ) -> Result<String> {
        self.create_cursor_with_extra(
            cache_key,
            source_id,
            operation,
            root_path,
            ttl_seconds,
            serde_json::Map::new(),
        )
    }

    /// Mint a `pc1_` cursor carrying extra metadata in its `CursorRecord`.
    /// Used by auto-pagination to stamp each page cursor with
    /// `{kind:"page", page:N, args:...}` so the page cursors are observably
    /// distinct from a normal expand cursor while reusing the exact same
    /// fail-closed validation path (I9: stale/foreign/expired).
    #[allow(clippy::too_many_arguments)] // one more than create_cursor's 7-arg limit, for the page metadata map
    pub fn create_cursor_with_extra(
        &self,
        cache_key: &str,
        source_id: &str,
        operation: &str,
        root_path: &str,
        ttl_seconds: i64,
        extra: serde_json::Map<String, serde_json::Value>,
    ) -> Result<String> {
        let token = format!("pc1_{}", Uuid::new_v4().simple());
        let now = Utc::now();
        let observation_id = self
            .get_entry(cache_key)?
            .and_then(|entry| entry.observation_id);
        let record = CursorRecord {
            cache_key: cache_key.to_string(),
            source_id: source_id.to_string(),
            operation: operation.to_string(),
            root_path: root_path.to_string(),
            created_at: format_time(now),
            expires_at: format_time(expiry_time(now, ttl_seconds)),
            observation_id,
            extra,
        };
        self.put_cursor(&token, &record)?;
        Ok(token)
    }

    pub fn put_cursor(&self, token: &str, record: &CursorRecord) -> Result<()> {
        let bytes = serde_json::to_vec(record)?;
        let db = self.open_database()?;
        let write = db.begin_write().map_err(CoreError::storage)?;
        {
            let mut table = write.open_table(CURSORS).map_err(CoreError::storage)?;
            table
                .insert(token, bytes.as_slice())
                .map_err(CoreError::storage)?;
        }
        write.commit().map_err(CoreError::storage)?;
        Ok(())
    }

    pub fn get_cursor(&self, token: &str) -> Result<ValidatedCursor> {
        self.get_cursor_at(token, Utc::now())
    }

    pub fn get_cursor_at(&self, token: &str, now: DateTime<Utc>) -> Result<ValidatedCursor> {
        let db = self.open_read_only_database()?;
        let read = db.begin_read().map_err(CoreError::storage)?;
        let table = read.open_table(CURSORS).map_err(CoreError::storage)?;
        let Some(bytes) = table.get(token).map_err(CoreError::storage)? else {
            return Err(CoreError::CursorNotFound(token.to_string()));
        };
        let record: CursorRecord = serde_json::from_slice(bytes.value())?;
        drop(table);
        drop(read);
        drop(db);
        if is_expired(&record.expires_at, now) {
            self.mark_observations_expired(record.observation_id.as_deref())?;
            return Err(CoreError::CursorExpired(
                token.to_string(),
                record.expires_at.clone(),
            ));
        }
        Ok(ValidatedCursor::new(token.to_string(), record))
    }

    pub fn start_session(&self, goal: Option<String>) -> Result<SessionTrail> {
        let now = format_time(Utc::now());
        let session_id = format!("ps1_{}", Uuid::new_v4().simple());
        let goal = goal.filter(|goal| !goal.trim().is_empty()).map(|goal| {
            let (redacted, _) = RedactionPolicy::default().apply_persistence(&Value::String(goal));
            redacted
                .as_str()
                .unwrap_or("[REDACTED:session_goal]")
                .chars()
                .take(500)
                .collect::<String>()
        });
        let trail = SessionTrail {
            schema: SESSION_SCHEMA.to_string(),
            session_id: session_id.clone(),
            goal,
            created_at: now.clone(),
            updated_at: now,
            events: Vec::new(),
            warnings: Vec::new(),
            extra: serde_json::Map::new(),
        };
        let bytes = serde_json::to_vec(&trail)?;
        let db = self.open_database()?;
        let write = db.begin_write().map_err(CoreError::storage)?;
        {
            let mut sessions = write.open_table(SESSIONS).map_err(CoreError::storage)?;
            let mut state = write.open_table(STATE).map_err(CoreError::storage)?;
            sessions
                .insert(session_id.as_str(), bytes.as_slice())
                .map_err(CoreError::storage)?;
            state
                .insert(CURRENT_SESSION_KEY, session_id.as_bytes())
                .map_err(CoreError::storage)?;
        }
        write.commit().map_err(CoreError::storage)?;
        Ok(trail)
    }

    pub fn current_session_id(&self) -> Result<Option<String>> {
        let db = self.open_read_only_database()?;
        let read = db.begin_read().map_err(CoreError::storage)?;
        let state = read.open_table(STATE).map_err(CoreError::storage)?;
        Ok(state
            .get(CURRENT_SESSION_KEY)
            .map_err(CoreError::storage)?
            .map(|value| String::from_utf8_lossy(value.value()).into_owned()))
    }

    pub fn get_session(&self, session_id: Option<&str>) -> Result<Option<SessionTrail>> {
        let owned;
        let session_id = match session_id {
            Some(session_id) => session_id,
            None => {
                owned = self.current_session_id()?;
                let Some(session_id) = owned.as_deref() else {
                    return Ok(None);
                };
                session_id
            }
        };
        let db = self.open_read_only_database()?;
        let read = db.begin_read().map_err(CoreError::storage)?;
        let sessions = read.open_table(SESSIONS).map_err(CoreError::storage)?;
        let Some(value) = sessions.get(session_id).map_err(CoreError::storage)? else {
            return Ok(None);
        };
        Ok(Some(serde_json::from_slice(value.value())?))
    }

    /// Find the newest earlier capture in the active session with exactly the
    /// same canonical invocation identity. Session events are only an index;
    /// the immutable observation record remains the source of truth.
    pub fn latest_session_predecessor(
        &self,
        invocation_fingerprint: &str,
        comparison_family: Option<&str>,
        exclude_observation_id: &str,
    ) -> Result<Option<ObservationRecord>> {
        let Some(trail) = self.get_session(None)? else {
            return Ok(None);
        };
        for event in trail.events.iter().rev() {
            let Some(observation_id) = event.extra.get("observation_id").and_then(Value::as_str)
            else {
                continue;
            };
            if observation_id == exclude_observation_id {
                continue;
            }
            let Some(observation) = self.get_observation(observation_id)? else {
                continue;
            };
            if observation.invocation_fingerprint == invocation_fingerprint
                && observation.comparison_family.as_deref() == comparison_family
            {
                return Ok(Some(observation));
            }
        }
        Ok(None)
    }

    /// Persist an immutable, safe declaration and return exactly what was stored.
    /// Descriptions are redacted; sensitive operation/identity fields are rejected.
    pub fn put_obligation(
        &self,
        obligation: &VerificationObligation,
    ) -> Result<VerificationObligation> {
        if obligation.schema != VERIFICATION_SCHEMA
            || obligation.id.trim().is_empty()
            || obligation.session_id.trim().is_empty()
            || obligation.intended_check.trim().is_empty()
            || obligation.required_scope.trim().is_empty()
        {
            return Err(CoreError::BadArgs {
                operation: "verification obligation".to_string(),
                reason: "schema, id, session_id, intended_check, and required_scope are required"
                    .to_string(),
            });
        }
        if obligation.required && obligation.declared_by != crate::ObligationDeclarer::User {
            return Err(CoreError::BadArgs {
                operation: "verification obligation".to_string(),
                reason: "recipe, normalizer, and harness declarations must remain advisory"
                    .to_string(),
            });
        }
        if let Some(crate::VerificationOperation::Argv(argv)) = &obligation.expected_operation
            && (argv.is_empty() || argv.iter().any(|value| value.is_empty()))
        {
            return Err(CoreError::BadArgs {
                operation: "verification obligation".to_string(),
                reason: "expected argv must contain only non-empty arguments".to_string(),
            });
        }
        let obligation = crate::redaction::redact_obligation(obligation)?;
        let key = obligation_key(&obligation.session_id, &obligation.id)?;
        let bytes = serde_json::to_vec(&obligation)?;
        let db = self.open_database()?;
        let write = db.begin_write().map_err(CoreError::storage)?;
        {
            let mut table = write.open_table(OBLIGATIONS).map_err(CoreError::storage)?;
            if table
                .get(key.as_str())
                .map_err(CoreError::storage)?
                .is_some()
            {
                return Err(CoreError::BadArgs {
                    operation: "verification obligation".to_string(),
                    reason: format!(
                        "obligation '{}' already exists in this session",
                        obligation.id
                    ),
                });
            }
            table
                .insert(key.as_str(), bytes.as_slice())
                .map_err(CoreError::storage)?;
        }
        write.commit().map_err(CoreError::storage)?;
        Ok(obligation)
    }

    pub fn get_obligation(
        &self,
        session_id: &str,
        obligation_id: &str,
    ) -> Result<Option<VerificationObligation>> {
        let key = obligation_key(session_id, obligation_id)?;
        let db = self.open_read_only_database()?;
        let read = db.begin_read().map_err(CoreError::storage)?;
        let table = read.open_table(OBLIGATIONS).map_err(CoreError::storage)?;
        let Some(value) = table.get(key.as_str()).map_err(CoreError::storage)? else {
            return Ok(None);
        };
        Ok(Some(serde_json::from_slice(value.value())?))
    }

    /// Attach immutable read-back evidence to an existing obligation. This is
    /// the only supported obligation update; declaration semantics cannot be
    /// rewritten after creation.
    pub fn attach_readback_receipt(
        &self,
        session_id: &str,
        obligation_id: &str,
        evidence_observation_id: Option<&str>,
        receipt_id: &str,
    ) -> Result<VerificationObligation> {
        let mut obligation = self
            .get_obligation(session_id, obligation_id)?
            .ok_or_else(|| CoreError::BadArgs {
                operation: "read-back verification".to_string(),
                reason: format!("unknown obligation '{obligation_id}'"),
            })?;
        obligation.evidence_observation_id = evidence_observation_id.map(ToOwned::to_owned);
        obligation.extra.insert(
            "readback_receipt_id".to_string(),
            Value::String(receipt_id.to_string()),
        );
        let obligation = crate::redaction::redact_obligation(&obligation)?;
        let key = obligation_key(session_id, obligation_id)?;
        let bytes = serde_json::to_vec(&obligation)?;
        let db = self.open_database()?;
        let write = db.begin_write().map_err(CoreError::storage)?;
        {
            let mut table = write.open_table(OBLIGATIONS).map_err(CoreError::storage)?;
            table
                .insert(key.as_str(), bytes.as_slice())
                .map_err(CoreError::storage)?;
        }
        write.commit().map_err(CoreError::storage)?;
        Ok(obligation)
    }

    pub fn put_action_intent(&self, intent: &ActionIntent) -> Result<()> {
        if intent.schema != ACTION_INTENT_SCHEMA
            || intent.intent_id.trim().is_empty()
            || intent.session_id.trim().is_empty()
            || intent.source_id.trim().is_empty()
            || intent.read_operation.trim().is_empty()
            || intent.obligation_id.trim().is_empty()
        {
            return Err(CoreError::BadArgs {
                operation: "verification begin".to_string(),
                reason: "action intent identifiers and read operation are required".to_string(),
            });
        }
        let bytes = serde_json::to_vec(intent)?;
        let db = self.open_database()?;
        let write = db.begin_write().map_err(CoreError::storage)?;
        {
            let mut table = write
                .open_table(ACTION_INTENTS)
                .map_err(CoreError::storage)?;
            if table
                .get(intent.intent_id.as_str())
                .map_err(CoreError::storage)?
                .is_some()
            {
                return Err(CoreError::BadArgs {
                    operation: "verification begin".to_string(),
                    reason: format!("action intent '{}' already exists", intent.intent_id),
                });
            }
            table
                .insert(intent.intent_id.as_str(), bytes.as_slice())
                .map_err(CoreError::storage)?;
        }
        write.commit().map_err(CoreError::storage)
    }

    pub fn get_action_intent(&self, intent_id: &str) -> Result<Option<ActionIntent>> {
        let db = self.open_read_only_database()?;
        let read = db.begin_read().map_err(CoreError::storage)?;
        let table = read
            .open_table(ACTION_INTENTS)
            .map_err(CoreError::storage)?;
        let Some(value) = table.get(intent_id).map_err(CoreError::storage)? else {
            return Ok(None);
        };
        Ok(Some(serde_json::from_slice(value.value())?))
    }

    pub fn put_readback_receipt(&self, receipt: &ReadbackVerificationReceipt) -> Result<()> {
        if receipt.schema != READBACK_VERIFICATION_SCHEMA
            || receipt.receipt_id.trim().is_empty()
            || receipt.intent_id.trim().is_empty()
            || receipt.obligation_id.trim().is_empty()
        {
            return Err(CoreError::BadArgs {
                operation: "verification readback".to_string(),
                reason: "receipt, intent, and obligation identifiers are required".to_string(),
            });
        }
        let bytes = serde_json::to_vec(receipt)?;
        let db = self.open_database()?;
        let write = db.begin_write().map_err(CoreError::storage)?;
        {
            let mut table = write
                .open_table(READBACK_RECEIPTS)
                .map_err(CoreError::storage)?;
            table
                .insert(receipt.receipt_id.as_str(), bytes.as_slice())
                .map_err(CoreError::storage)?;
        }
        write.commit().map_err(CoreError::storage)
    }

    pub fn get_readback_receipt(
        &self,
        receipt_id: &str,
    ) -> Result<Option<ReadbackVerificationReceipt>> {
        let db = self.open_read_only_database()?;
        let read = db.begin_read().map_err(CoreError::storage)?;
        let table = read
            .open_table(READBACK_RECEIPTS)
            .map_err(CoreError::storage)?;
        let Some(value) = table.get(receipt_id).map_err(CoreError::storage)? else {
            return Ok(None);
        };
        Ok(Some(serde_json::from_slice(value.value())?))
    }

    pub fn list_obligations(&self, session_id: Option<&str>) -> Result<ObligationList> {
        let session_id = match session_id {
            Some(value) => value.to_string(),
            None => self.current_session_id()?.unwrap_or_default(),
        };
        if session_id.is_empty() {
            return Ok(ObligationList {
                obligations: Vec::new(),
            });
        }
        let prefix = format!("{session_id}\0");
        let db = self.open_read_only_database()?;
        let read = db.begin_read().map_err(CoreError::storage)?;
        let table = read.open_table(OBLIGATIONS).map_err(CoreError::storage)?;
        let mut obligations = Vec::new();
        for entry in table.iter().map_err(CoreError::storage)? {
            let (key, value) = entry.map_err(CoreError::storage)?;
            if key.value().starts_with(&prefix) {
                obligations.push(serde_json::from_slice(value.value())?);
            }
        }
        obligations.sort_by(|left: &VerificationObligation, right| left.id.cmp(&right.id));
        Ok(ObligationList { obligations })
    }

    pub fn record_session_event(&self, input: NewSessionEvent) -> Result<SessionEvent> {
        if input.kind.trim().is_empty() {
            return Err(CoreError::BadArgs {
                operation: "session event".to_string(),
                reason: "event kind must not be empty".to_string(),
            });
        }
        let mut trail = match self.get_session(None)? {
            Some(trail) => trail,
            None => self.start_session(None)?,
        };
        let sequence = trail.events.last().map_or(1, |event| event.sequence + 1);
        let timestamp = format_time(Utc::now());
        let redaction = RedactionPolicy::default();
        let summary = input.summary.map(|summary| {
            let (redacted, _) = redaction.apply_persistence(&Value::String(summary));
            let summary = redacted.as_str().unwrap_or("[REDACTED:session_summary]");
            if summary.chars().count() <= 240 {
                return summary.to_string();
            }
            let mut truncated = summary.chars().take(237).collect::<String>();
            truncated.push_str("...");
            truncated
        });
        let (redacted_extra, _) = redaction.apply_persistence(&Value::Object(input.extra));
        let extra = redacted_extra.as_object().cloned().unwrap_or_default();
        let event = SessionEvent {
            id: format!("pe1_{}", Uuid::new_v4().simple()),
            session_id: trail.session_id.clone(),
            sequence,
            timestamp: timestamp.clone(),
            kind: input.kind,
            cursor: input.cursor,
            path: input.path,
            evidence_ref: input.evidence_ref,
            summary,
            extra,
        };
        trail.updated_at = timestamp;
        trail.events.push(event.clone());
        if trail.events.len() > 1_000 {
            let remove = trail.events.len() - 1_000;
            trail.events.drain(..remove);
            // Said once: this branch runs for every event past the cap.
            let warning = "oldest session events were dropped at the 1000-event cap";
            if !trail.warnings.iter().any(|known| known == warning) {
                trail.warnings.push(warning.to_string());
            }
        }
        let bytes = serde_json::to_vec(&trail)?;
        let db = self.open_database()?;
        let write = db.begin_write().map_err(CoreError::storage)?;
        {
            let mut sessions = write.open_table(SESSIONS).map_err(CoreError::storage)?;
            sessions
                .insert(trail.session_id.as_str(), bytes.as_slice())
                .map_err(CoreError::storage)?;
        }
        write.commit().map_err(CoreError::storage)?;
        Ok(event)
    }

    pub fn purge_all(&self) -> Result<PurgeSummary> {
        let db = self.open_database()?;
        let write = db.begin_write().map_err(CoreError::storage)?;
        let summary;
        {
            let mut entries = write.open_table(ENTRIES).map_err(CoreError::storage)?;
            let mut payloads = write.open_table(PAYLOADS).map_err(CoreError::storage)?;
            let mut cursors = write.open_table(CURSORS).map_err(CoreError::storage)?;
            let mut sessions = write.open_table(SESSIONS).map_err(CoreError::storage)?;
            let mut observations = write.open_table(OBSERVATIONS).map_err(CoreError::storage)?;
            let mut observation_lineage = write
                .open_table(OBSERVATION_LINEAGE)
                .map_err(CoreError::storage)?;
            let mut obligations = write.open_table(OBLIGATIONS).map_err(CoreError::storage)?;
            let mut action_intents = write
                .open_table(ACTION_INTENTS)
                .map_err(CoreError::storage)?;
            let mut readback_receipts = write
                .open_table(READBACK_RECEIPTS)
                .map_err(CoreError::storage)?;
            let mut state = write.open_table(STATE).map_err(CoreError::storage)?;
            let storage_budget = state
                .get(STORAGE_BUDGET_KEY)
                .map_err(CoreError::storage)?
                .map(|value| value.value().to_vec());
            summary = PurgeSummary {
                purged_entries: retain_none(&mut entries)?,
                purged_payloads: retain_none(&mut payloads)?,
                purged_cursors: retain_none(&mut cursors)?,
                purged_sessions: retain_none(&mut sessions)?,
                purged_observations: retain_none(&mut observations)?,
                reclaimed_bytes: 0,
            };
            retain_none(&mut observation_lineage)?;
            retain_none(&mut obligations)?;
            retain_none(&mut action_intents)?;
            retain_none(&mut readback_receipts)?;
            retain_none(&mut state)?;
            set_flag(&mut state, UNERASED_KEY)?;
            state
                .insert(STORE_SCHEMA_KEY, STORE_SCHEMA.as_bytes())
                .map_err(CoreError::storage)?;
            if let Some(storage_budget) = storage_budget {
                state
                    .insert(STORAGE_BUDGET_KEY, storage_budget.as_slice())
                    .map_err(CoreError::storage)?;
            }
        }
        write.commit().map_err(CoreError::storage)?;
        drop(db);
        // A file that cannot be removed must not keep the database from being
        // erased, and must not be reported as removed either.
        let unsaved = self.purge_unsaved(None);
        let summary = self.erased(summary)?;
        unsaved.map(|()| summary)
    }

    /// Finish an explicit purge: erase what it removed from the file.
    fn erased(&self, summary: PurgeSummary) -> Result<PurgeSummary> {
        Ok(PurgeSummary {
            reclaimed_bytes: self.erase_free_pages()?,
            ..summary
        })
    }

    pub fn purge_expired(&self, now: DateTime<Utc>) -> Result<PurgeSummary> {
        let unsaved = self.purge_unsaved(now.checked_sub_signed(chrono::TimeDelta::days(1)));
        let summary = self.remove_expired(now)?;
        let summary = self.erased(summary)?;
        unsaved.map(|()| summary)
    }

    fn remove_expired(&self, now: DateTime<Utc>) -> Result<PurgeSummary> {
        let expired = self.expired_entries(now)?;
        let keys = expired
            .iter()
            .map(|entry| entry.key.clone())
            .collect::<Vec<_>>();
        let summary = self.purge_entries_and_cursors(&keys, None)?;
        self.mark_observations_expired(
            expired
                .iter()
                .filter_map(|entry| entry.observation_id.as_deref()),
        )?;
        Ok(summary)
    }

    fn purge_entries_older_than(
        &self,
        now: DateTime<Utc>,
        max_age_seconds: u64,
    ) -> Result<PurgeSummary> {
        // A policy saved before ages were range-checked must not stop every
        // later capture. No entry is older than the earliest date there is.
        let cutoff = i64::try_from(max_age_seconds)
            .ok()
            .and_then(chrono::TimeDelta::try_seconds)
            .and_then(|age| now.checked_sub_signed(age))
            .unwrap_or(DateTime::<Utc>::MIN_UTC);
        let expired = self.entries_created_at_or_before(cutoff)?;
        let keys = expired
            .iter()
            .map(|entry| entry.key.clone())
            .collect::<Vec<_>>();
        let summary = self.purge_entries_and_cursors(&keys, None)?;
        self.mark_observations_expired(
            expired
                .iter()
                .filter_map(|entry| entry.observation_id.as_deref()),
        )?;
        Ok(summary)
    }

    pub fn purge_source(&self, source_id: &str) -> Result<PurgeSummary> {
        let mut keys = Vec::new();
        let db = self.open_read_only_database()?;
        let read = db.begin_read().map_err(CoreError::storage)?;
        let table = read.open_table(ENTRIES).map_err(CoreError::storage)?;
        for entry in table.iter().map_err(CoreError::storage)? {
            let (key, value) = entry.map_err(CoreError::storage)?;
            let meta: CacheEntryMeta = serde_json::from_slice(value.value())?;
            if meta.source_id == source_id {
                keys.push(key.value().to_string());
            }
        }
        drop(table);
        drop(read);
        drop(db);
        let summary = self.purge_entries_and_cursors(&keys, Some(source_id))?;
        self.erased(summary)
    }

    /// Enforce a hard quota over durable, already-redacted payload blobs.
    ///
    /// The eviction unit is a complete payload-reference group, never one
    /// entry from a shared blob. Groups are selected oldest first by their
    /// newest cache entry, then hash, so a live shared payload is never left
    /// behind with a missing expansion target. Immutable observations survive
    /// as metadata-only lineage records.
    pub fn enforce_payload_quota(&self, max_payload_bytes: u64) -> Result<StorageQuotaSummary> {
        let summary = self.evict_to_payload_quota(max_payload_bytes, None)?;
        if summary.evicted_payloads > 0 {
            self.erase_free_pages()?;
        }
        Ok(summary)
    }

    /// Eviction without erasing, for the policy applied on every write. The
    /// next sweep erases what it removed. Creation times have one-second
    /// resolution, so `just_written` breaks ties: it counts as the newest.
    fn evict_to_payload_quota(
        &self,
        max_payload_bytes: u64,
        just_written: Option<&str>,
    ) -> Result<StorageQuotaSummary> {
        let db = self.open_database()?;
        let write = db.begin_write().map_err(CoreError::storage)?;
        let summary;
        {
            let mut entries = write.open_table(ENTRIES).map_err(CoreError::storage)?;
            let mut payloads = write.open_table(PAYLOADS).map_err(CoreError::storage)?;
            let mut cursors = write.open_table(CURSORS).map_err(CoreError::storage)?;
            let mut observations = write.open_table(OBSERVATIONS).map_err(CoreError::storage)?;

            let mut payload_sizes = std::collections::BTreeMap::new();
            for item in payloads.iter().map_err(CoreError::storage)? {
                let (hash, bytes) = item.map_err(CoreError::storage)?;
                payload_sizes.insert(
                    hash.value().to_string(),
                    u64::try_from(bytes.value().len()).unwrap_or(u64::MAX),
                );
            }
            let payload_bytes_before = payload_sizes
                .values()
                .copied()
                .fold(0u64, u64::saturating_add);

            let mut groups: std::collections::BTreeMap<String, Vec<(String, CacheEntryMeta)>> =
                std::collections::BTreeMap::new();
            for item in entries.iter().map_err(CoreError::storage)? {
                let (key, value) = item.map_err(CoreError::storage)?;
                let meta: CacheEntryMeta = serde_json::from_slice(value.value())?;
                groups
                    .entry(meta.payload_hash.clone())
                    .or_default()
                    .push((key.value().to_string(), meta));
            }

            let mut candidates = payload_sizes
                .iter()
                .map(|(hash, size)| {
                    let group = groups.remove(hash).unwrap_or_default();
                    let newest = group
                        .iter()
                        .map(|(_, entry)| entry.created_at.as_str())
                        .max()
                        .unwrap_or("");
                    let current =
                        just_written.is_some_and(|key| group.iter().any(|(other, _)| other == key));
                    ((newest.to_string(), current), hash.clone(), *size, group)
                })
                .collect::<Vec<_>>();
            candidates
                .sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(&right.1)));

            let mut payload_bytes_retained = payload_bytes_before;
            let mut evicted_entries = 0;
            let mut evicted_payloads = 0;
            let mut evicted_cursors = 0;
            let mut metadata_only_observations = 0;
            for (_, hash, size, group) in candidates {
                if payload_bytes_retained <= max_payload_bytes {
                    break;
                }
                let keys = group.into_iter().map(|(key, _)| key).collect::<Vec<_>>();
                let key_set = keys.iter().map(String::as_str).collect();
                evicted_entries += remove_keys(&mut entries, &keys)?;
                if payloads
                    .remove(hash.as_str())
                    .map_err(CoreError::storage)?
                    .is_some()
                {
                    evicted_payloads += 1;
                    payload_bytes_retained = payload_bytes_retained.saturating_sub(size);
                }
                evicted_cursors += retain_cursors(&mut cursors, &key_set, None)?;
                metadata_only_observations +=
                    mark_payloads_metadata_only(&mut observations, std::slice::from_ref(&hash))?;
            }

            if evicted_payloads > 0 {
                let mut state = write.open_table(STATE).map_err(CoreError::storage)?;
                set_flag(&mut state, UNERASED_KEY)?;
            }

            summary = StorageQuotaSummary {
                max_payload_bytes,
                payload_bytes_before,
                payload_bytes_retained,
                evicted_entries,
                evicted_payloads,
                evicted_cursors,
                metadata_only_observations,
            };
        }
        write.commit().map_err(CoreError::storage)?;
        Ok(summary)
    }

    pub fn update_profile<F>(&self, id: &str, mut update: F) -> Result<SourceProfile>
    where
        F: FnMut(Option<SourceProfile>) -> SourceProfile,
    {
        self.try_update_profile(id, |current| Ok(update(current)))
    }

    /// Like [`Store::update_profile`], for an update that may be refused. The
    /// stored profile then stays as it is.
    pub fn try_update_profile<F>(&self, id: &str, update: F) -> Result<SourceProfile>
    where
        F: FnOnce(Option<SourceProfile>) -> Result<SourceProfile>,
    {
        validate_profile_id(id)?;
        let lock_path = self.dir.join("profiles").join(format!("{id}.lock"));
        let _lock = ProfileLock::acquire(&lock_path)?;

        let path = self.profile_path(id)?;
        let current = if path.exists() {
            Some(serde_json::from_slice(&fs::read(&path)?)?)
        } else {
            None
        };
        let current_revision = current
            .as_ref()
            .map_or(0, |profile: &SourceProfile| profile.revision);
        // An already-saved TTL keeps working; only a new one is rejected.
        let known_ttls = current.as_ref().map(profile_ttls).unwrap_or_default();
        let mut next = update(current)?;
        if next.revision <= current_revision {
            next.revision = current_revision.saturating_add(1);
        }
        validate_source_profile(&next)?;
        if let Some(ttl_seconds) = new_out_of_range_ttl(&next, &known_ttls) {
            validate_lifetime(&format!("profile '{id}'"), "ttl_seconds", ttl_seconds)?;
        }
        write_private_atomically(&path, &serde_json::to_vec_pretty(&next)?)?;
        Ok(next)
    }

    pub fn read_profile(&self, id: &str) -> Result<Option<SourceProfile>> {
        let path = self.profile_path(id)?;
        if !path.exists() {
            return Ok(None);
        }
        let profile = serde_json::from_slice(&fs::read(path)?)?;
        validate_source_profile(&profile)?;
        Ok(Some(profile))
    }

    fn profile_path(&self, id: &str) -> Result<PathBuf> {
        validate_profile_id(id)?;
        Ok(self.dir.join("profiles").join(format!("{id}.json")))
    }

    fn read_entry(&self, key: &str) -> Result<Option<CacheEntryMeta>> {
        let db = self.open_read_only_database()?;
        let read = db.begin_read().map_err(CoreError::storage)?;
        let table = read.open_table(ENTRIES).map_err(CoreError::storage)?;
        let Some(bytes) = table.get(key).map_err(CoreError::storage)? else {
            return Ok(None);
        };
        Ok(Some(serde_json::from_slice(bytes.value())?))
    }

    fn expired_entries(&self, now: DateTime<Utc>) -> Result<Vec<CacheEntryMeta>> {
        let db = self.open_read_only_database()?;
        let read = db.begin_read().map_err(CoreError::storage)?;
        let table = read.open_table(ENTRIES).map_err(CoreError::storage)?;
        let mut entries = Vec::new();
        for entry in table.iter().map_err(CoreError::storage)? {
            let (key, value) = entry.map_err(CoreError::storage)?;
            let meta: CacheEntryMeta = serde_json::from_slice(value.value())?;
            if is_expired(&meta.expires_at, now) {
                debug_assert_eq!(key.value(), meta.key);
                entries.push(meta);
            }
        }
        Ok(entries)
    }

    fn entries_created_at_or_before(&self, cutoff: DateTime<Utc>) -> Result<Vec<CacheEntryMeta>> {
        let db = self.open_read_only_database()?;
        let read = db.begin_read().map_err(CoreError::storage)?;
        let table = read.open_table(ENTRIES).map_err(CoreError::storage)?;
        let mut entries = Vec::new();
        for entry in table.iter().map_err(CoreError::storage)? {
            let (_, value) = entry.map_err(CoreError::storage)?;
            let meta: CacheEntryMeta = serde_json::from_slice(value.value())?;
            if is_expired(&meta.created_at, cutoff) {
                entries.push(meta);
            }
        }
        Ok(entries)
    }

    /// Mark observations stale by retention only while their redacted payload
    /// still exists. A later payload eviction is more restrictive and retains
    /// the existing `metadata_only` lifecycle state instead.
    fn mark_observations_expired<'a>(
        &self,
        ids: impl IntoIterator<Item = &'a str>,
    ) -> Result<usize> {
        let ids = ids.into_iter().collect::<std::collections::BTreeSet<_>>();
        if ids.is_empty() {
            return Ok(0);
        }
        let db = self.open_database()?;
        let write = db.begin_write().map_err(CoreError::storage)?;
        let updated;
        {
            let payloads = write.open_table(PAYLOADS).map_err(CoreError::storage)?;
            let mut observations = write.open_table(OBSERVATIONS).map_err(CoreError::storage)?;
            let mut updates = Vec::new();
            for id in &ids {
                let Some(value) = observations.get(*id).map_err(CoreError::storage)? else {
                    continue;
                };
                let mut record: ObservationRecord = serde_json::from_slice(value.value())?;
                if payloads
                    .get(record.payload_hash.as_str())
                    .map_err(CoreError::storage)?
                    .is_some()
                    && matches!(
                        record.availability,
                        EvidenceAvailability::Recoverable
                            | EvidenceAvailability::CaptureTruncated
                            | EvidenceAvailability::Redacted
                    )
                {
                    record.availability = EvidenceAvailability::Expired;
                    updates.push(((*id).to_string(), serde_json::to_vec(&record)?));
                }
            }
            updated = updates.len();
            for (id, bytes) in updates {
                observations
                    .insert(id.as_str(), bytes.as_slice())
                    .map_err(CoreError::storage)?;
            }
        }
        write.commit().map_err(CoreError::storage)?;
        Ok(updated)
    }

    fn purge_entries_and_cursors(
        &self,
        keys: &[String],
        source_id: Option<&str>,
    ) -> Result<PurgeSummary> {
        let key_set: std::collections::BTreeSet<&str> = keys.iter().map(String::as_str).collect();
        // Candidate payload hashes come from the entries being purged.
        let mut candidate_hashes = std::collections::BTreeSet::new();
        for key in keys {
            if let Some(entry) = self.read_entry(key)? {
                candidate_hashes.insert(entry.payload_hash);
            }
        }

        let db = self.open_database()?;
        let write = db.begin_write().map_err(CoreError::storage)?;
        let summary;
        {
            let mut entries = write.open_table(ENTRIES).map_err(CoreError::storage)?;
            let mut payloads = write.open_table(PAYLOADS).map_err(CoreError::storage)?;
            let mut cursors = write.open_table(CURSORS).map_err(CoreError::storage)?;
            let mut observations = write.open_table(OBSERVATIONS).map_err(CoreError::storage)?;

            // Reference-count payload blobs: a candidate hash is only safe to
            // remove when no surviving entry still references it. Without this
            // check, purging one entry orphans the payload for any other entry
            // that shares the same content hash (`put_payload` dedupes by
            // sha256), breaking `expand` for the survivor.
            let mut surviving_hashes = std::collections::BTreeSet::new();
            for entry in entries.iter().map_err(CoreError::storage)? {
                let (key, value) = entry.map_err(CoreError::storage)?;
                if !key_set.contains(key.value()) {
                    let meta: CacheEntryMeta = serde_json::from_slice(value.value())?;
                    surviving_hashes.insert(meta.payload_hash);
                }
            }

            let purged_entries = remove_keys(&mut entries, keys)?;
            let orphaned: Vec<String> = candidate_hashes
                .into_iter()
                .filter(|hash| !surviving_hashes.contains(hash))
                .collect();
            let purged_payloads = remove_keys(&mut payloads, &orphaned)?;
            let purged_cursors = retain_cursors(&mut cursors, &key_set, source_id)?;
            let _ = mark_payloads_metadata_only(&mut observations, &orphaned)?;
            if purged_payloads > 0 {
                let mut state = write.open_table(STATE).map_err(CoreError::storage)?;
                set_flag(&mut state, UNERASED_KEY)?;
            }
            summary = PurgeSummary {
                purged_entries,
                purged_payloads,
                purged_cursors,
                purged_sessions: 0,
                purged_observations: 0,
                reclaimed_bytes: 0,
            };
        }
        write.commit().map_err(CoreError::storage)?;
        Ok(summary)
    }
}

pub fn new_cache_entry(
    key: String,
    payload_hash: String,
    source_id: String,
    operation: String,
    payload_bytes: u64,
    ttl_seconds: i64,
) -> CacheEntryMeta {
    let now = Utc::now();
    CacheEntryMeta {
        key,
        payload_hash,
        source_id,
        operation,
        created_at: format_time(now),
        expires_at: format_time(expiry_time(now, ttl_seconds)),
        payload_bytes,
        cacheable: true,
        sensitive: false,
        observation_id: None,
        provenance: Some(CallProvenance {
            source_call_id: format!("call_{}", Uuid::new_v4().simple()),
            cache_key: None,
            captured_at: format_time(now),
            status: None,
            duration_ms: None,
            extra: serde_json::Map::new(),
        }),
        extra: serde_json::Map::new(),
    }
}

/// Take every row that can share a leaf page out of the table and put it back,
/// so that no leaf still holds the bytes of a row removed next to it. Both
/// steps belong to the caller's transaction: a crash changes nothing.
fn rewrite_shared_leaves(table: &mut redb::Table<'_, &str, &[u8]>, page_size: usize) -> Result<()> {
    let mut rows = Vec::new();
    for row in table.iter().map_err(CoreError::storage)? {
        let (key, value) = row.map_err(CoreError::storage)?;
        if value.value().len() < page_size {
            rows.push((key.value().to_string(), value.value().to_vec()));
        }
    }
    for (key, _) in &rows {
        table.remove(key.as_str()).map_err(CoreError::storage)?;
    }
    for (key, value) in &rows {
        table
            .insert(key.as_str(), value.as_slice())
            .map_err(CoreError::storage)?;
    }
    Ok(())
}

/// One page of `items`, the total, and the offset of the next page if any.
fn page_of<T>(items: Vec<T>, offset: usize, limit: usize) -> (Vec<T>, usize, Option<usize>) {
    let total = items.len();
    let page: Vec<T> = items.into_iter().skip(offset).take(limit).collect();
    let end = offset.saturating_add(page.len());
    (page, total, (end < total).then_some(end))
}

fn set_flag(state: &mut redb::Table<'_, &str, &[u8]>, key: &str) -> Result<()> {
    state
        .insert(key, b"1".as_slice())
        .map_err(CoreError::storage)?;
    Ok(())
}

fn retain_none<K: redb::Key + 'static, V: redb::Value + 'static>(
    table: &mut redb::Table<'_, K, V>,
) -> Result<usize> {
    let mut count = 0;
    table
        .retain(|_, _| {
            count += 1;
            false
        })
        .map_err(CoreError::storage)?;
    Ok(count)
}

/// Actionable one-line notice emitted when an unidentified pre-release store is
/// reset. Pure (no I/O): kept separate from the reset site so the exact wording
/// is unit-testable. The caller is responsible for gating this on `store_existed`
/// so first-run creation stays silent.
pub fn store_reset_notice(dir: &Path, dropped: usize) -> String {
    format!(
        "prog: unidentified pre-release store at {} was reset ({} records dropped); rerun your source to repopulate",
        dir.display(),
        dropped
    )
}

fn validate_observation_input(input: &NewObservation) -> Result<()> {
    for (name, value) in [
        ("payload_hash", &input.payload_hash),
        ("invocation_fingerprint", &input.invocation_fingerprint),
        ("source_id", &input.source_id),
        ("operation", &input.operation),
    ] {
        if value.trim().is_empty() {
            return Err(CoreError::BadArgs {
                operation: "observation record".to_string(),
                reason: format!("{name} must not be empty"),
            });
        }
    }
    Ok(())
}

fn open_failures_key(observation_id: &str) -> String {
    format!("open_failures\0{observation_id}")
}

fn observation_index_key(left: &str, right: &str) -> String {
    format!("{left}\0{right}")
}

fn obligation_key(session_id: &str, id: &str) -> Result<String> {
    if id.len() > 128
        || !id.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.')
        })
    {
        return Err(CoreError::BadArgs {
            operation: "verification obligation".to_string(),
            reason: "id must be at most 128 ASCII letters, numbers, '.', '_', or '-'".to_string(),
        });
    }
    Ok(format!("{session_id}\0{id}"))
}

fn observation_lineage_ids(lineage: &ObservationLineage) -> impl Iterator<Item = &str> {
    [
        lineage.parent_id.as_deref(),
        lineage.supersedes_id.as_deref(),
        lineage.derived_from_id.as_deref(),
        lineage.revalidates_id.as_deref(),
    ]
    .into_iter()
    .flatten()
}

fn mark_payloads_metadata_only(
    table: &mut redb::Table<'_, &str, &[u8]>,
    hashes: &[String],
) -> Result<usize> {
    if hashes.is_empty() {
        return Ok(0);
    }
    let hashes: std::collections::BTreeSet<&str> = hashes.iter().map(String::as_str).collect();
    let mut updates = Vec::new();
    for entry in table.iter().map_err(CoreError::storage)? {
        let (id, value) = entry.map_err(CoreError::storage)?;
        let mut record: ObservationRecord = serde_json::from_slice(value.value())?;
        if hashes.contains(record.payload_hash.as_str())
            && matches!(
                record.availability,
                EvidenceAvailability::Recoverable
                    | EvidenceAvailability::CaptureTruncated
                    | EvidenceAvailability::Redacted
            )
        {
            record.availability = EvidenceAvailability::MetadataOnly;
            updates.push((id.value().to_string(), serde_json::to_vec(&record)?));
        }
    }
    let updated = updates.len();
    for (id, bytes) in updates {
        table
            .insert(id.as_str(), bytes.as_slice())
            .map_err(CoreError::storage)?;
    }
    Ok(updated)
}

fn remove_keys<V: redb::Value + 'static>(
    table: &mut redb::Table<'_, &str, V>,
    keys: &[String],
) -> Result<usize> {
    let mut count = 0;
    for key in keys {
        if table
            .remove(key.as_str())
            .map_err(CoreError::storage)?
            .is_some()
        {
            count += 1;
        }
    }
    Ok(count)
}

fn retain_cursors(
    table: &mut redb::Table<'_, &str, &[u8]>,
    cache_keys: &std::collections::BTreeSet<&str>,
    source_id: Option<&str>,
) -> Result<usize> {
    let mut count = 0;
    table
        .retain(|_, value| {
            let Ok(record) = serde_json::from_slice::<CursorRecord>(value) else {
                count += 1;
                return false;
            };
            let remove = cache_keys.contains(record.cache_key.as_str())
                || source_id.is_some_and(|source_id| source_id == record.source_id);
            if remove {
                count += 1;
            }
            !remove
        })
        .map_err(CoreError::storage)?;
    Ok(count)
}

fn hex_sha256(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut output = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(output, "{byte:02x}");
    }
    output
}

/// The time `ttl_seconds` from `now`, held inside the range that still parses
/// after being written as RFC 3339.
fn expiry_time(now: DateTime<Utc>, ttl_seconds: i64) -> DateTime<Utc> {
    let latest = DateTime::from_timestamp(253_402_300_799, 0).unwrap_or(DateTime::<Utc>::MAX_UTC);
    let earliest = DateTime::<Utc>::UNIX_EPOCH;
    chrono::TimeDelta::try_seconds(ttl_seconds)
        .and_then(|ttl| now.checked_add_signed(ttl))
        .unwrap_or(if ttl_seconds < 0 { earliest } else { latest })
        .clamp(earliest, latest)
}

/// A time that cannot be read fails closed: the record counts as expired, so
/// it is neither served nor able to block a purge.
fn is_expired(expires_at: &str, now: DateTime<Utc>) -> bool {
    parse_time(expires_at).map_or(true, |expires_at| expires_at <= now)
}

fn validate_lifetime(operation: &str, name: &str, seconds: u64) -> Result<()> {
    if seconds <= MAX_LIFETIME_SECONDS {
        return Ok(());
    }
    Err(CoreError::BadArgs {
        operation: operation.to_string(),
        reason: format!("{name} must be at most {MAX_LIFETIME_SECONDS} (100 years), got {seconds}"),
    })
}

fn profile_ttls(profile: &SourceProfile) -> Vec<u64> {
    std::iter::once(&profile.cache)
        .chain(profile.operations.iter().map(|operation| &operation.cache))
        .flat_map(|cache| [cache.ttl_seconds, cache.refresh_after_seconds])
        .flatten()
        .collect()
}

fn new_out_of_range_ttl(profile: &SourceProfile, known: &[u64]) -> Option<u64> {
    profile_ttls(profile)
        .into_iter()
        .find(|ttl| *ttl > MAX_LIFETIME_SECONDS && !known.contains(ttl))
}

fn parse_time(value: &str) -> Result<DateTime<Utc>> {
    Ok(DateTime::parse_from_rfc3339(value)
        .map_err(CoreError::storage)?
        .with_timezone(&Utc))
}

fn format_time(value: DateTime<Utc>) -> String {
    value.to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn validate_profile_id(id: &str) -> Result<()> {
    let valid_chars = id
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'));
    if id.is_empty() || id == "." || id == ".." || !valid_chars {
        return Err(CoreError::BadArgs {
            operation: "profile".to_string(),
            reason: format!(
                "source id '{id}' must contain only ASCII letters, digits, '.', '_', or '-'"
            ),
        });
    }
    Ok(())
}

/// Create `path` readable by its owner only. An existing directory is left as
/// it is.
fn create_private_dir(path: &Path) -> Result<()> {
    if path.is_dir() {
        return Ok(());
    }
    fs::create_dir_all(path)?;
    set_dir_permissions(path)
}

fn set_dir_permissions(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn set_file_permissions(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

/// Replace `path` with `bytes`, readable only by the owner from the start.
fn write_private_atomically(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write as _;
    let tmp = path.with_extension("json.tmp");
    let _ = fs::remove_file(&tmp);
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&tmp)?;
    file.write_all(bytes)?;
    drop(file);
    fs::rename(&tmp, path)?;
    Ok(())
}

/// The regular files directly inside `dir` that a cleanup may consider. A
/// store can come from somewhere else (`./.prog` in a cloned repository), so
/// a linked directory or file is never followed: it yields nothing. Callers
/// must still check that a name is one prog gives.
pub fn own_files(dir: &Path) -> std::io::Result<Vec<fs::DirEntry>> {
    if !fs::symlink_metadata(dir).is_ok_and(|found| found.is_dir()) {
        return Ok(Vec::new());
    }
    let mut files = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_file() {
            files.push(entry);
        }
    }
    Ok(files)
}

/// Fail when `path` is a symbolic link. Opening it would create or change a
/// file outside the store.
fn refuse_link(path: &Path) -> Result<()> {
    if fs::symlink_metadata(path).is_ok_and(|found| found.is_symlink()) {
        return Err(CoreError::storage(format!(
            "{} is a symbolic link, which prog does not follow; remove it, or point --dir at the real store",
            path.display()
        )));
    }
    Ok(())
}

fn open_database_with_retry(path: &Path) -> Result<Database> {
    refuse_link(path)?;
    open_store_handle_with_retry(|| Database::create(path))
}

struct StoreDatabaseGuard<'a> {
    guard: MutexGuard<'a, Option<Database>>,
}

impl Deref for StoreDatabaseGuard<'_> {
    type Target = Database;

    fn deref(&self) -> &Self::Target {
        self.guard
            .as_ref()
            .expect("store database guard is initialized before construction")
    }
}

fn open_store_handle_with_retry<T>(
    mut open: impl FnMut() -> std::result::Result<T, DatabaseError>,
) -> Result<T> {
    open_store_handle_with_policy(
        &mut open,
        STORE_OPEN_ATTEMPTS,
        STORE_RETRY_INITIAL_DELAY,
        STORE_RETRY_MAX_DELAY,
    )
}

fn open_store_handle_with_policy<T>(
    mut open: impl FnMut() -> std::result::Result<T, DatabaseError>,
    attempts: usize,
    initial_delay: Duration,
    max_delay: Duration,
) -> Result<T> {
    let mut delay = initial_delay;
    for attempt in 1..=attempts {
        match open() {
            Ok(handle) => return Ok(handle),
            Err(DatabaseError::DatabaseAlreadyOpen) if attempt < attempts => {
                thread::sleep(delay);
                delay = delay.saturating_mul(2).min(max_delay);
            }
            Err(DatabaseError::DatabaseAlreadyOpen) => {
                return Err(CoreError::StorageBusy {
                    attempts: attempt,
                    message: DatabaseError::DatabaseAlreadyOpen.to_string(),
                });
            }
            Err(error) => return Err(CoreError::storage(error)),
        }
    }
    unreachable!("the bounded store-open loop either returns a handle or an error")
}

impl DerefMut for StoreDatabaseGuard<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.guard
            .as_mut()
            .expect("store database guard is initialized before construction")
    }
}

/// Exclusive ownership of one profile while it is read, changed and written.
/// The operating system releases the lock when its process ends, so a killed
/// process blocks nobody.
struct ProfileLock {
    path: PathBuf,
    _file: fs::File,
}

impl ProfileLock {
    const ATTEMPTS: usize = 100;

    fn acquire(path: &Path) -> Result<Self> {
        for _ in 0..Self::ATTEMPTS {
            refuse_link(path)?;
            let file = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(false)
                .open(path)?;
            if let Some(lock) = Self::claim(file, path)? {
                return Ok(lock);
            }
        }
        Err(CoreError::StorageBusy {
            attempts: Self::ATTEMPTS,
            message: format!("another process is updating {}", path.display()),
        })
    }

    /// One attempt with an already opened lock file. `None` means try again.
    fn claim(file: fs::File, path: &Path) -> Result<Option<Self>> {
        match file.try_lock() {
            // The previous owner removes the file. A lock on a removed file
            // excludes nobody, so it does not count.
            Ok(()) if is_same_file(&file, path) => Ok(Some(Self {
                path: path.to_path_buf(),
                _file: file,
            })),
            Ok(()) => Ok(None),
            Err(fs::TryLockError::WouldBlock) => {
                thread::sleep(Duration::from_millis(10));
                Ok(None)
            }
            Err(fs::TryLockError::Error(error)) => Err(error.into()),
        }
    }
}

impl Drop for ProfileLock {
    fn drop(&mut self) {
        // Removed while still locked: older versions of prog treat an existing
        // lock file as held.
        let _ = fs::remove_file(&self.path);
    }
}

fn is_same_file(file: &fs::File, path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let (Ok(open), Ok(current)) = (file.metadata(), fs::metadata(path)) else {
            return false;
        };
        open.dev() == current.dev() && open.ino() == current.ino()
    }
    #[cfg(not(unix))]
    {
        let _ = (file, path);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exhausted_store_retry_is_typed_and_reports_the_bound() {
        let error = open_store_handle_with_policy(
            || Err::<(), _>(DatabaseError::DatabaseAlreadyOpen),
            3,
            Duration::ZERO,
            Duration::ZERO,
        )
        .unwrap_err();
        assert_eq!(error.kind(), "storage_busy");
        let envelope = serde_json::to_value(error.envelope()).unwrap();
        assert_eq!(envelope["error"]["retryable"], true);
        assert_eq!(envelope["error"]["attempts"], 3);
        assert!(
            envelope["error"]["hint"]
                .as_str()
                .unwrap()
                .contains("Retry")
        );
    }

    /// Reopening after `release` means an operation has already run. Its
    /// output must survive, and the error must not suggest repeating it.
    #[test]
    fn a_busy_store_after_the_operation_ran_keeps_its_output() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        store.reopen_attempts = 3;
        store.release().unwrap();
        let holder = Store::open(dir.path()).unwrap();
        let payload = crate::RawPayload::new(serde_json::json!({
            "stdout": "effect-output", "password": "hunter2"
        }))
        .redact(&RedactionPolicy::default())
        .payload;

        let error = store.put_payload(&payload).unwrap_err();
        assert_eq!(error.kind(), "capture_not_saved");
        let body = error.envelope().error;
        assert!(!body.retryable);
        assert_eq!(body.attempts, Some(3));
        let path = PathBuf::from(body.saved_to.expect("the output was kept"));
        assert!(body.hint.contains(path.to_str().unwrap()), "{}", body.hint);
        let saved: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(&saved, payload.as_value());
        assert!(!saved.to_string().contains("hunter2"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&path), 0o600);
            assert_eq!(mode(path.parent().unwrap()), 0o700);
        }

        // Nothing is written through a link that leads out of the store.
        #[cfg(unix)]
        {
            let outside = tempfile::tempdir().unwrap();
            let unsaved = store.unsaved_dir();
            let aside = dir.path().join("aside");
            fs::rename(&unsaved, &aside).unwrap();
            std::os::unix::fs::symlink(outside.path(), &unsaved).unwrap();
            let error = store.put_payload(&payload).unwrap_err();
            assert_eq!(error.envelope().error.saved_to, None);
            assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
            fs::remove_file(&unsaved).unwrap();
            fs::rename(&aside, &unsaved).unwrap();
        }

        // Metadata-only captures have nothing they may write to disk.
        let error = store.latest_observation().unwrap_err();
        assert_eq!(error.kind(), "capture_not_saved");
        assert_eq!(error.envelope().error.saved_to, None);
        assert!(!error.envelope().error.retryable);

        drop(holder);
        store.purge_all().unwrap();
        assert!(!path.exists(), "purge --all removes kept output too");
    }

    /// True when the database file still holds `needle` anywhere, including
    /// in freed pages.
    fn on_disk(store: &Store, needle: &str) -> bool {
        fs::read(store.dir.join("cache/data.redb"))
            .unwrap()
            .windows(needle.len())
            .any(|window| window == needle.as_bytes())
    }

    /// Store a payload whose text names `marker` hundreds of times, with sizes
    /// that need one page as well as many.
    fn put_marked(store: &Store, key: &str, source: &str, marker: &str, copies: usize) {
        let payload = crate::RawPayload::new(serde_json::json!({
            "lines": (0..copies).map(|n| format!("{marker} line {n}")).collect::<Vec<_>>()
        }))
        .redact(&RedactionPolicy::default())
        .payload;
        let hash = store.put_payload(&payload).unwrap();
        let entry = new_cache_entry(
            key.to_string(),
            hash,
            source.to_string(),
            "read".to_string(),
            1,
            60,
        );
        store.put_entry(key, &entry).unwrap();
    }

    fn put_marked_set(store: &Store) {
        for (n, copies) in [3, 400, 20, 9000, 1, 150].into_iter().enumerate() {
            put_marked(store, &format!("gone{n}"), "gone", "REMOVEDTEXT", copies);
            put_marked(store, &format!("kept{n}"), "kept", "KEPTTEXT", copies);
        }
    }

    #[test]
    fn purging_removes_the_text_from_the_file_and_keeps_the_rest_readable() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        put_marked_set(&store);
        assert!(on_disk(&store, "REMOVEDTEXT"));
        let summary = store.purge_source("gone").unwrap();
        assert_eq!(summary.purged_payloads, 6);
        assert!(summary.reclaimed_bytes > 0);
        assert!(!on_disk(&store, "REMOVEDTEXT"));
        for (n, copies) in [3, 400, 20, 9000, 1, 150].into_iter().enumerate() {
            let entry = store.get_entry(&format!("kept{n}")).unwrap().unwrap();
            let payload = store.get_payload(&entry.payload_hash).unwrap().unwrap();
            assert_eq!(
                payload.as_value()["lines"].as_array().unwrap().len(),
                copies
            );
        }

        store
            .purge_expired(Utc::now() + chrono::TimeDelta::seconds(61))
            .unwrap();
        assert!(!on_disk(&store, "KEPTTEXT"));

        put_marked_set(&store);
        store.purge_all().unwrap();
        assert!(!on_disk(&store, "REMOVEDTEXT") && !on_disk(&store, "KEPTTEXT"));

        put_marked_set(&store);
        store.enforce_payload_quota(0).unwrap();
        assert!(!on_disk(&store, "REMOVEDTEXT") && !on_disk(&store, "KEPTTEXT"));
        // The store still works afterwards.
        put_marked(&store, "new", "new", "NEWTEXT", 5);
        assert!(store.get_entry("new").unwrap().is_some());
    }

    /// `old` and `new` are written within the same second, in both hash orders.
    #[test]
    fn a_capture_is_never_evicted_in_favor_of_one_from_the_same_second() {
        for (old, new) in [("AAAA", "BBBB"), ("BBBB", "AAAA"), ("CCCC", "DDDD")] {
            let dir = tempfile::tempdir().unwrap();
            let store = Store::open(dir.path()).unwrap();
            store
                .set_storage_budget(&StorageBudget {
                    max_payload_bytes: Some(3000),
                    ..StorageBudget::default()
                })
                .unwrap();
            put_marked(&store, "old", "s", old, 100);
            put_marked(&store, "new", "s", new, 100);
            assert!(store.read_entry("old").unwrap().is_none());
            assert!(store.read_entry("new").unwrap().is_some());
        }
    }

    #[test]
    fn long_expired_entries_are_swept_automatically() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        put_marked(&store, "old", "s", "REMOVEDTEXT", 300);
        let expired = Utc::now() + chrono::TimeDelta::seconds(61);
        // Expired, but deltas and receipts may still need it as a baseline.
        store.sweep(expired).unwrap();
        assert!(on_disk(&store, "REMOVEDTEXT"));
        let later = expired + chrono::TimeDelta::days(EXPIRED_GRACE_DAYS);
        store.sweep(later).unwrap();
        assert!(!on_disk(&store, "REMOVEDTEXT"));
        assert!(store.read_entry("old").unwrap().is_none());
    }

    #[test]
    fn text_evicted_by_the_retention_policy_is_erased_by_the_next_sweep() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .set_storage_budget(&StorageBudget {
                max_payload_bytes: Some(3000),
                ..StorageBudget::default()
            })
            .unwrap();
        put_marked(&store, "old", "s", "REMOVEDTEXT", 100);
        put_marked(&store, "new", "s", "NEWTEXT", 100);
        assert!(store.read_entry("old").unwrap().is_none());
        assert!(store.has_unerased_pages().unwrap());
        store.sweep(Utc::now()).unwrap();
        assert!(!on_disk(&store, "REMOVEDTEXT"));
        assert!(on_disk(&store, "NEWTEXT"));
        assert!(!store.has_unerased_pages().unwrap());
        // Sweeps are due at most once an hour, and the first one is not
        // charged to the first capture.
        assert!(!store.sweep_is_due(Utc::now()).unwrap());
        assert!(
            store
                .sweep_is_due(Utc::now() + chrono::TimeDelta::hours(1))
                .unwrap()
        );
    }

    /// Random sizes and removal orders: rows removed from a leaf they shared,
    /// single pages, and values spanning many pages.
    #[test]
    fn purging_leaves_no_residue_for_random_layouts() {
        let mut seed = 7u64;
        let mut next = |n: u64| {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (seed >> 33) % n
        };
        for round in 0..8 {
            let dir = tempfile::tempdir().unwrap();
            let store = Store::open(dir.path()).unwrap();
            for n in 0..24 {
                let copies = [1, 5, 60, 200, 700][usize::try_from(next(5)).unwrap()]
                    + usize::try_from(next(9)).unwrap();
                let (source, marker) = if next(2) == 0 {
                    ("gone", "REMOVEDTEXT")
                } else {
                    ("kept", "KEPTTEXT")
                };
                put_marked(&store, &format!("k{n}"), source, marker, copies);
            }
            store.purge_source("gone").unwrap();
            assert!(!on_disk(&store, "REMOVEDTEXT"), "round {round}");
            assert!(on_disk(&store, "KEPTTEXT"), "round {round}");
        }
    }

    #[test]
    fn the_session_cap_warning_is_stored_once() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let mut trail = store.start_session(None).unwrap();
        let event = store
            .record_session_event(NewSessionEvent {
                kind: "note".to_string(),
                ..NewSessionEvent::default()
            })
            .unwrap();
        trail.events = (1..=1_000)
            .map(|sequence| SessionEvent {
                sequence,
                ..event.clone()
            })
            .collect();
        {
            let bytes = serde_json::to_vec(&trail).unwrap();
            let db = store.open_database().unwrap();
            let write = db.begin_write().unwrap();
            write
                .open_table(SESSIONS)
                .unwrap()
                .insert(trail.session_id.as_str(), bytes.as_slice())
                .unwrap();
            write.commit().unwrap();
        }
        for _ in 0..3 {
            store
                .record_session_event(NewSessionEvent {
                    kind: "note".to_string(),
                    ..NewSessionEvent::default()
                })
                .unwrap();
        }
        let trail = store.get_session(None).unwrap().unwrap();
        assert_eq!(trail.events.len(), 1_000);
        assert_eq!(trail.events.last().unwrap().sequence, 1_003);
        assert_eq!(trail.warnings.len(), 1, "{:?}", trail.warnings);
    }

    #[test]
    fn a_schema_reset_keeps_the_retention_policy() {
        let dir = tempfile::tempdir().unwrap();
        let budget = StorageBudget {
            max_payload_bytes: Some(1_000_000),
            max_age_seconds: Some(3_600),
            ..StorageBudget::default()
        };
        for policy in [serde_json::to_vec(&budget).unwrap(), b"not json".to_vec()] {
            {
                let store = Store::open(dir.path()).unwrap();
                put_marked(&store, "old", "s", "REMOVEDTEXT", 100);
                store
                    .update_state(|state| {
                        for (key, value) in [
                            (STORE_SCHEMA_KEY, b"prog.store.older".as_slice()),
                            (STORAGE_BUDGET_KEY, policy.as_slice()),
                        ] {
                            state.insert(key, value).map_err(CoreError::storage)?;
                        }
                        Ok(())
                    })
                    .unwrap();
            }
            let store = Store::open_silently(dir.path()).unwrap();
            assert!(store.read_entry("old").unwrap().is_none());
            let kept = store.storage_budget().unwrap();
            if policy.starts_with(b"{") {
                assert_eq!(kept.max_payload_bytes, Some(1_000_000));
                assert_eq!(kept.max_age_seconds, Some(3_600));
            } else {
                assert_eq!(kept.max_payload_bytes, None);
            }
        }
    }

    #[test]
    fn a_profile_lock_left_by_a_killed_process_does_not_block() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("api.lock");
        fs::write(&path, b"").unwrap();
        let started = std::time::Instant::now();
        drop(ProfileLock::acquire(&path).unwrap());
        assert!(started.elapsed() < Duration::from_millis(500));

        // A live holder still excludes everyone else.
        let held = ProfileLock::acquire(&path).unwrap();
        assert_eq!(
            ProfileLock::acquire(&path).err().unwrap().kind(),
            "storage_busy"
        );
        drop(held);
        ProfileLock::acquire(&path).unwrap();
    }

    /// A waiter can open the lock file just before its owner removes it. The
    /// lock it then gets is on a removed file and must not count.
    #[test]
    fn a_lock_on_a_removed_file_is_not_accepted() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("api.lock");
        let open = || {
            OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(false)
                .open(&path)
                .unwrap()
        };
        let waiter = open();
        fs::remove_file(&path).unwrap();
        assert!(ProfileLock::claim(waiter, &path).unwrap().is_none());

        let waiter = open();
        fs::remove_file(&path).unwrap();
        let _owner = ProfileLock::acquire(&path).unwrap();
        assert!(ProfileLock::claim(waiter, &path).unwrap().is_none());
        assert!(ProfileLock::claim(open(), &path).unwrap().is_none());
    }

    #[test]
    fn profile_locks_exclude_each_other_while_the_file_is_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("api.lock");
        let inside = std::sync::atomic::AtomicUsize::new(0);
        let order = std::sync::atomic::Ordering::SeqCst;
        thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    for _ in 0..400 {
                        let Ok(lock) = ProfileLock::acquire(&path) else {
                            continue;
                        };
                        assert_eq!(inside.fetch_add(1, order), 0);
                        for _ in 0..20 {
                            thread::yield_now();
                        }
                        inside.fetch_sub(1, order);
                        drop(lock);
                    }
                });
            }
        });
    }
}
