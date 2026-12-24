use std::{fs, sync::Arc, thread};

use chrono::{Duration, SecondsFormat, Utc};
use prog_core::{
    BudgetSource, CacheEntryMeta, CachePolicy, CaptureCompleteness, CursorRecord, EffectSet,
    EvidenceAvailability, ExpansionScope, NewObservation, NewSessionEvent, ObservationLineage,
    OperationProfile, PreviewPolicy, RawPayload, RedactedPayload, RedactionPolicy, ScopedSlice,
    SliceRequest, SourceKind, SourceProfile, StorageBudget, Store, TrustSettings, expand,
    new_cache_entry, store_reset_notice,
};

#[test]
fn session_trail_is_persistent_bounded_and_purged_with_cache() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    let started = store
        .start_session(Some("debug failing tests".to_string()))
        .unwrap();
    let event = store
        .record_session_event(NewSessionEvent {
            kind: "inspect".to_string(),
            cursor: Some("pc1_demo".to_string()),
            path: Some("/failure_sections/0".to_string()),
            summary: Some(format!(
                "Bearer abcdefghijklmnopqrstuvwxyz {}",
                "x".repeat(400)
            )),
            extra: serde_json::Map::from_iter([(
                "api_token".to_string(),
                json!("plain-session-secret"),
            )]),
            ..NewSessionEvent::default()
        })
        .unwrap();
    assert_eq!(event.sequence, 1);
    assert!(event.summary.unwrap().len() <= 240);
    drop(store);

    let reopened = Store::open(dir.path()).unwrap();
    let trail = reopened
        .get_session(Some(&started.session_id))
        .unwrap()
        .unwrap();
    assert_eq!(trail.goal.as_deref(), Some("debug failing tests"));
    assert_eq!(trail.events.len(), 1);
    assert!(
        !serde_json::to_string(&trail)
            .unwrap()
            .contains("plain-session-secret")
    );
    let purged = reopened.purge_all().unwrap();
    assert_eq!(purged.purged_sessions, 1);
    assert!(reopened.get_session(None).unwrap().is_none());
}
use proptest::prelude::*;
use serde_json::{Value, json};

#[test]
fn payloads_survive_across_store_process_boundaries() {
    let dir = tempfile::tempdir().unwrap();
    let payload = json!({"items": [{"id": 1, "body": "large"}]});
    let hash = {
        let store = Store::open(dir.path()).unwrap();
        store.put_payload(&redacted(payload.clone())).unwrap()
    };

    let reopened = Store::open(dir.path()).unwrap();
    assert_eq!(
        reopened.get_payload(&hash).unwrap().unwrap().as_value(),
        &payload
    );
}

#[test]
fn existing_or_pre_capture_lifecycle_store_is_reset() {
    for schema in [
        "prog.store.capture_lifecycle",
        "prog.store.redacted_obligation_metadata",
        "prog.store.adapter_text_redaction",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("cache");
        fs::create_dir_all(&cache).unwrap();
        let db = redb::Database::create(cache.join("data.redb")).unwrap();
        let write = db.begin_write().unwrap();
        {
            const PAYLOADS: redb::TableDefinition<&str, &[u8]> =
                redb::TableDefinition::new("payloads");
            const STATE: redb::TableDefinition<&str, &[u8]> = redb::TableDefinition::new("state");
            let mut payloads = write.open_table(PAYLOADS).unwrap();
            let mut state = write.open_table(STATE).unwrap();
            let legacy_payload = br#"{"legacy":true}"#.to_vec();
            payloads
                .insert("sha256:legacy", legacy_payload.as_slice())
                .unwrap();
            state.insert("store_schema", schema.as_bytes()).unwrap();
        }
        write.commit().unwrap();
        drop(db);

        let store = Store::open(dir.path()).unwrap();
        assert!(store.get_payload("sha256:legacy").unwrap().is_none());

        // The reset emits an actionable notice naming the store dir and dropped
        // record count (pure helper, not stderr): "reset" + "rerun" + the count.
        let notice = store_reset_notice(dir.path(), 2);
        assert!(notice.contains("reset"), "notice: {notice}");
        assert!(notice.contains("rerun"), "notice: {notice}");
        assert!(notice.contains("2 records dropped"), "notice: {notice}");
        assert!(
            notice.contains(dir.path().to_str().unwrap()),
            "notice should name the store dir: {notice}"
        );
        // The dropped count flows through verbatim.
        assert!(!store_reset_notice(dir.path(), 0).contains("2 records dropped"));
    }
}

#[test]
fn reset_is_idempotent_after_the_current_contract_is_initialized() {
    let dir = tempfile::tempdir().unwrap();
    let cache = dir.path().join("cache");
    fs::create_dir_all(&cache).unwrap();
    let db = redb::Database::create(cache.join("data.redb")).unwrap();
    let write = db.begin_write().unwrap();
    {
        const STATE: redb::TableDefinition<&str, &[u8]> = redb::TableDefinition::new("state");
        let mut state = write.open_table(STATE).unwrap();
        state
            .insert("store_schema", b"prog.store.delta_contract".as_slice())
            .unwrap();
    }
    write.commit().unwrap();
    drop(db);

    let store = Store::open(dir.path()).unwrap();
    let payload = redacted(json!({"current": true}));
    let hash = store.put_payload(&payload).unwrap();
    drop(store);

    let reopened = Store::open(dir.path()).unwrap();
    assert_eq!(
        reopened.get_payload(&hash).unwrap().unwrap().as_value(),
        payload.as_value()
    );
}

#[test]
fn session_predecessor_requires_matching_comparison_family() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    store.start_session(None).unwrap();
    let payload_hash = store.put_payload(&redacted(json!({"ok": true}))).unwrap();
    let family_a = store
        .record_observation(NewObservation {
            payload_hash: payload_hash.clone(),
            availability: EvidenceAvailability::Recoverable,
            invocation_fingerprint: "sha256:same".to_string(),
            source_id: "source".to_string(),
            operation: "read".to_string(),
            comparison_family: Some("family-a".to_string()),
            capture: CaptureCompleteness::complete(11),
            ..NewObservation::default()
        })
        .unwrap();
    store
        .record_session_event(NewSessionEvent {
            kind: "call".to_string(),
            extra: serde_json::Map::from_iter([(
                "observation_id".to_string(),
                json!(family_a.observation_id),
            )]),
            ..NewSessionEvent::default()
        })
        .unwrap();
    let family_b = store
        .record_observation(NewObservation {
            payload_hash,
            availability: EvidenceAvailability::Recoverable,
            invocation_fingerprint: "sha256:same".to_string(),
            source_id: "source".to_string(),
            operation: "read".to_string(),
            comparison_family: Some("family-b".to_string()),
            capture: CaptureCompleteness::complete(11),
            ..NewObservation::default()
        })
        .unwrap();
    store
        .record_session_event(NewSessionEvent {
            kind: "call".to_string(),
            extra: serde_json::Map::from_iter([(
                "observation_id".to_string(),
                json!(family_b.observation_id),
            )]),
            ..NewSessionEvent::default()
        })
        .unwrap();

    assert!(
        store
            .latest_session_predecessor("sha256:same", Some("family-a"), &family_b.observation_id)
            .unwrap()
            .is_some()
    );
    assert!(
        store
            .latest_session_predecessor("sha256:same", Some("family-c"), &family_b.observation_id)
            .unwrap()
            .is_none()
    );
}

#[test]
fn entries_respect_ttl_and_non_cacheable_sensitive_results_are_not_persisted() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    let payload_hash = store.put_payload(&redacted(json!({"ok": true}))).unwrap();

    let mut entry = entry("fresh", &payload_hash, 60);
    store.put_entry(&entry.key.clone(), &entry).unwrap();
    assert!(store.get_entry(&entry.key).unwrap().is_some());

    entry.key = "expired".to_string();
    entry.expires_at = format_time(Utc::now() - Duration::seconds(1));
    store.put_entry(&entry.key.clone(), &entry).unwrap();
    assert!(store.get_entry(&entry.key).unwrap().is_none());

    entry.key = "sensitive".to_string();
    entry.sensitive = true;
    store.put_entry(&entry.key.clone(), &entry).unwrap();
    assert!(store.read_profile("missing").unwrap().is_none());
    assert!(store.get_entry(&entry.key).unwrap().is_none());

    entry.key = "not-cacheable".to_string();
    entry.sensitive = false;
    entry.cacheable = false;
    store.put_entry(&entry.key.clone(), &entry).unwrap();
    assert!(store.get_entry(&entry.key).unwrap().is_none());
}

#[test]
fn cursors_fail_closed_for_missing_and_expired_records() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    let now = Utc::now();

    let missing = store.get_cursor_at("pc1_missing", now).unwrap_err();
    assert_eq!(missing.kind(), "cursor_not_found");

    let expired = CursorRecord {
        cache_key: "cache".to_string(),
        source_id: "source".to_string(),
        operation: "op".to_string(),
        root_path: "".to_string(),
        created_at: format_time(now - Duration::seconds(10)),
        expires_at: format_time(now - Duration::seconds(1)),
        observation_id: None,
        extra: serde_json::Map::new(),
    };
    store.put_cursor("pc1_expired", &expired).unwrap();
    assert_eq!(
        store.get_cursor_at("pc1_expired", now).unwrap_err().kind(),
        "cursor_expired"
    );

    let mut current = expired;
    current.expires_at = format_time(now + Duration::seconds(60));
    store.put_cursor("pc1_current", &current).unwrap();
    assert!(store.get_cursor_at("pc1_current", now).is_ok());
}

#[test]
fn purge_expired_cascades_to_cursors() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    let payload_hash = store.put_payload(&redacted(json!({"ok": true}))).unwrap();
    let mut entry = entry("expired", &payload_hash, 60);
    entry.expires_at = format_time(Utc::now() - Duration::seconds(1));
    store.put_entry(&entry.key.clone(), &entry).unwrap();

    let cursor = CursorRecord {
        cache_key: entry.key.clone(),
        source_id: entry.source_id.clone(),
        operation: entry.operation.clone(),
        root_path: "".to_string(),
        created_at: format_time(Utc::now()),
        expires_at: format_time(Utc::now() + Duration::seconds(60)),
        observation_id: None,
        extra: serde_json::Map::new(),
    };
    store.put_cursor("pc1_cursor", &cursor).unwrap();

    let summary = store.purge_expired(Utc::now()).unwrap();
    assert_eq!(summary.purged_entries, 1);
    assert_eq!(summary.purged_cursors, 1);
    assert!(store.get_entry(&entry.key).unwrap().is_none());
    assert_eq!(
        store.get_cursor("pc1_cursor").unwrap_err().kind(),
        "cursor_not_found"
    );
}

#[test]
fn expiry_marks_only_still_recoverable_observations_expired() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    let now = Utc::now();
    let payload_hash = store.put_payload(&redacted(json!({"ok": true}))).unwrap();

    let expired_observation = store
        .record_observation(NewObservation {
            payload_hash: payload_hash.clone(),
            availability: EvidenceAvailability::Recoverable,
            invocation_fingerprint: "sha256:expired".to_string(),
            source_id: "source".to_string(),
            operation: "read".to_string(),
            capture: CaptureCompleteness::complete(11),
            ..NewObservation::default()
        })
        .unwrap();
    let fresh_observation = store
        .record_observation(NewObservation {
            payload_hash: payload_hash.clone(),
            availability: EvidenceAvailability::Recoverable,
            invocation_fingerprint: "sha256:fresh".to_string(),
            source_id: "source".to_string(),
            operation: "read".to_string(),
            capture: CaptureCompleteness::complete(11),
            ..NewObservation::default()
        })
        .unwrap();

    let mut expired_entry = entry("expired-observation", &payload_hash, 60);
    expired_entry.expires_at = format_time(now - Duration::seconds(1));
    expired_entry.observation_id = Some(expired_observation.observation_id.clone());
    store.put_entry(&expired_entry.key, &expired_entry).unwrap();
    let mut fresh_entry = entry("fresh-observation", &payload_hash, 60);
    fresh_entry.observation_id = Some(fresh_observation.observation_id.clone());
    store.put_entry(&fresh_entry.key, &fresh_entry).unwrap();

    assert!(
        store
            .get_entry_at(&expired_entry.key, now)
            .unwrap()
            .is_none()
    );
    assert_eq!(
        store
            .get_observation(&expired_observation.observation_id)
            .unwrap()
            .unwrap()
            .availability,
        EvidenceAvailability::Expired
    );
    assert_eq!(
        store
            .get_observation(&fresh_observation.observation_id)
            .unwrap()
            .unwrap()
            .availability,
        EvidenceAvailability::Recoverable
    );

    // The same state transition occurs when only a cursor discovers expiry.
    let cursor_observation = store
        .record_observation(NewObservation {
            payload_hash: payload_hash.clone(),
            availability: EvidenceAvailability::Recoverable,
            invocation_fingerprint: "sha256:cursor-expired".to_string(),
            source_id: "source".to_string(),
            operation: "read".to_string(),
            capture: CaptureCompleteness::complete(11),
            ..NewObservation::default()
        })
        .unwrap();
    store
        .put_cursor(
            "pc1_expired_observation",
            &CursorRecord {
                cache_key: fresh_entry.key.clone(),
                source_id: "source".to_string(),
                operation: "read".to_string(),
                root_path: "".to_string(),
                created_at: format_time(now - Duration::seconds(2)),
                expires_at: format_time(now - Duration::seconds(1)),
                observation_id: Some(cursor_observation.observation_id.clone()),
                extra: serde_json::Map::new(),
            },
        )
        .unwrap();
    assert_eq!(
        store
            .get_cursor_at("pc1_expired_observation", now)
            .unwrap_err()
            .kind(),
        "cursor_expired"
    );
    assert_eq!(
        store
            .get_observation(&cursor_observation.observation_id)
            .unwrap()
            .unwrap()
            .availability,
        EvidenceAvailability::Expired
    );

    // Purging the stale entry keeps the shared payload and its lifecycle fact.
    let summary = store.purge_expired(now).unwrap();
    assert_eq!(summary.purged_entries, 1);
    assert_eq!(summary.purged_payloads, 0);
    assert!(store.get_payload(&payload_hash).unwrap().is_some());
    assert_eq!(
        store
            .get_observation(&expired_observation.observation_id)
            .unwrap()
            .unwrap()
            .availability,
        EvidenceAvailability::Expired
    );
}

#[test]
fn purge_keeps_payload_blob_shared_with_a_surviving_entry() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    // `put_payload` dedupes by sha256, so two cache entries can share one blob.
    let hash = store.put_payload(&redacted(json!({"items": []}))).unwrap();

    let entry_a = new_cache_entry(
        "key-a".to_string(),
        hash.clone(),
        "a".to_string(),
        "op".to_string(),
        8,
        60,
    );
    let entry_b = new_cache_entry(
        "key-b".to_string(),
        hash.clone(),
        "b".to_string(),
        "op".to_string(),
        8,
        60,
    );
    store.put_entry("key-a", &entry_a).unwrap();
    store.put_entry("key-b", &entry_b).unwrap();

    // Purging source "a" must NOT orphan the blob that "b" still references.
    let summary = store.purge_source("a").unwrap();
    assert_eq!(summary.purged_entries, 1);
    assert_eq!(summary.purged_payloads, 0);
    assert!(store.get_payload(&hash).unwrap().is_some());
    assert!(store.get_entry("key-b").unwrap().is_some());
    assert!(store.get_entry("key-a").unwrap().is_none());

    // Purging the last surviving reference reclaims the blob.
    let summary = store.purge_source("b").unwrap();
    assert_eq!(summary.purged_entries, 1);
    assert_eq!(summary.purged_payloads, 1);
    assert!(store.get_payload(&hash).unwrap().is_none());
}

#[test]
fn payload_quota_evicts_whole_shared_groups_and_preserves_metadata_lineage() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    let old_payload = redacted(json!({"items": vec!["old"; 80]}));
    let new_payload = redacted(json!({"items": vec!["new"; 40]}));
    let old_hash = store.put_payload(&old_payload).unwrap();
    let new_hash = store.put_payload(&new_payload).unwrap();
    let new_bytes = serde_json::to_vec(new_payload.as_value()).unwrap().len() as u64;

    let old_observation = store
        .record_observation(NewObservation {
            payload_hash: old_hash.clone(),
            availability: EvidenceAvailability::Recoverable,
            invocation_fingerprint: "sha256:old".to_string(),
            source_id: "source".to_string(),
            operation: "read".to_string(),
            capture: CaptureCompleteness::complete(1),
            ..NewObservation::default()
        })
        .unwrap();
    let mut old_a = entry("old-a", &old_hash, 60);
    let mut old_b = entry("old-b", &old_hash, 60);
    old_a.created_at = "2020-01-01T00:00:00Z".to_string();
    old_b.created_at = "2020-01-01T00:00:00Z".to_string();
    old_a.observation_id = Some(old_observation.observation_id.clone());
    old_b.observation_id = Some(old_observation.observation_id.clone());
    store.put_entry(&old_a.key, &old_a).unwrap();
    store.put_entry(&old_b.key, &old_b).unwrap();
    for (token, cache_key) in [("pc1_old_a", "old-a"), ("pc1_old_b", "old-b")] {
        store
            .put_cursor(
                token,
                &CursorRecord {
                    cache_key: cache_key.to_string(),
                    source_id: "source".to_string(),
                    operation: "read".to_string(),
                    root_path: "".to_string(),
                    created_at: "2020-01-01T00:00:00Z".to_string(),
                    expires_at: "2030-01-01T00:00:00Z".to_string(),
                    observation_id: Some(old_observation.observation_id.clone()),
                    extra: serde_json::Map::new(),
                },
            )
            .unwrap();
    }

    let mut newest = entry("new", &new_hash, 60);
    newest.created_at = "2025-01-01T00:00:00Z".to_string();
    store.put_entry(&newest.key, &newest).unwrap();

    let summary = store.enforce_payload_quota(new_bytes).unwrap();
    assert!(summary.payload_bytes_before > new_bytes);
    assert_eq!(summary.payload_bytes_retained, new_bytes);
    assert_eq!(summary.evicted_entries, 2);
    assert_eq!(summary.evicted_payloads, 1);
    assert_eq!(summary.evicted_cursors, 2);
    assert_eq!(summary.metadata_only_observations, 1);
    assert!(store.get_payload(&old_hash).unwrap().is_none());
    assert!(store.get_entry("old-a").unwrap().is_none());
    assert!(store.get_entry("old-b").unwrap().is_none());
    assert!(store.get_payload(&new_hash).unwrap().is_some());
    assert!(store.get_entry("new").unwrap().is_some());
    assert_eq!(
        store
            .get_observation(&old_observation.observation_id)
            .unwrap()
            .unwrap()
            .availability,
        EvidenceAvailability::MetadataOnly
    );
    assert_eq!(
        store.get_cursor("pc1_old_a").unwrap_err().kind(),
        "cursor_not_found"
    );

    let repeated = store.enforce_payload_quota(new_bytes).unwrap();
    assert_eq!(repeated.evicted_entries, 0);
    assert_eq!(repeated.evicted_payloads, 0);
    assert_eq!(repeated.payload_bytes_retained, new_bytes);
}

#[test]
fn storage_budget_persists_and_enforces_independent_age_and_byte_limits() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    let old_payload = redacted(json!({"body": "old".repeat(128)}));
    let retained_payload = redacted(json!({"body": "new".repeat(32)}));
    let old_hash = store.put_payload(&old_payload).unwrap();
    let retained_hash = store.put_payload(&retained_payload).unwrap();
    let retained_bytes = serde_json::to_vec(retained_payload.as_value())
        .unwrap()
        .len() as u64;

    let old_observation = store
        .record_observation(NewObservation {
            payload_hash: old_hash.clone(),
            availability: EvidenceAvailability::Recoverable,
            invocation_fingerprint: "sha256:old-retention".to_string(),
            source_id: "source".to_string(),
            operation: "read".to_string(),
            capture: CaptureCompleteness::complete(1),
            ..NewObservation::default()
        })
        .unwrap();
    let mut old_entry = entry("old-retention", &old_hash, 86_400);
    old_entry.created_at = "2020-01-01T00:00:00Z".to_string();
    old_entry.observation_id = Some(old_observation.observation_id.clone());
    store.put_entry(&old_entry.key, &old_entry).unwrap();
    let mut retained_entry = entry("retained", &retained_hash, 86_400);
    retained_entry.created_at = Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true);
    store
        .put_entry(&retained_entry.key, &retained_entry)
        .unwrap();

    let summary = store
        .set_storage_budget(&StorageBudget {
            source: BudgetSource::StorePolicy,
            max_payload_bytes: Some(retained_bytes),
            max_age_seconds: Some(60),
            extra: serde_json::Map::new(),
        })
        .unwrap();
    assert_eq!(summary.budget.source, BudgetSource::StorePolicy);
    assert_eq!(summary.budget.max_payload_bytes, Some(retained_bytes));
    assert_eq!(summary.budget.max_age_seconds, Some(60));
    assert_eq!(summary.age_purge.unwrap().purged_entries, 1);
    assert_eq!(
        summary.quota.unwrap().payload_bytes_retained,
        retained_bytes
    );
    assert!(store.get_entry("old-retention").unwrap().is_none());
    assert!(store.get_payload(&old_hash).unwrap().is_none());
    assert!(store.get_entry("retained").unwrap().is_some());
    assert!(store.get_payload(&retained_hash).unwrap().is_some());
    assert_eq!(
        store
            .get_observation(&old_observation.observation_id)
            .unwrap()
            .unwrap()
            .availability,
        EvidenceAvailability::MetadataOnly
    );

    drop(store);
    let reopened = Store::open(dir.path()).unwrap();
    assert_eq!(
        reopened.storage_budget().unwrap(),
        StorageBudget {
            source: BudgetSource::StorePolicy,
            max_payload_bytes: Some(retained_bytes),
            max_age_seconds: Some(60),
            extra: serde_json::Map::new(),
        }
    );
    let repeated = reopened.enforce_storage_budget(Utc::now()).unwrap();
    assert_eq!(repeated.age_purge.unwrap().purged_entries, 0);
    assert_eq!(repeated.quota.unwrap().evicted_payloads, 0);

    reopened.purge_all().unwrap();
    assert_eq!(
        reopened.storage_budget().unwrap(),
        StorageBudget {
            source: BudgetSource::StorePolicy,
            max_payload_bytes: Some(retained_bytes),
            max_age_seconds: Some(60),
            extra: serde_json::Map::new(),
        }
    );
}

#[test]
fn extreme_ttls_never_panic_and_stay_readable() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    let hash = store.put_payload(&redacted(json!({"kept": true}))).unwrap();
    for (key, ttl) in [
        ("max", i64::MAX),
        ("large", 9_000_000_000_000),
        ("min", i64::MIN),
    ] {
        let entry = entry(key, &hash, ttl);
        // Whatever was asked for, the stored time must parse again.
        chrono::DateTime::parse_from_rfc3339(&entry.expires_at).unwrap();
        store.put_entry(key, &entry).unwrap();
        let cursor = store.create_cursor(key, "s", "o", "", ttl).unwrap();
        assert_eq!(store.get_cursor(&cursor).is_ok(), ttl > 0, "{key}");
        assert_eq!(store.get_entry(key).unwrap().is_some(), ttl > 0, "{key}");
    }
    assert_eq!(store.purge_expired(Utc::now()).unwrap().purged_entries, 1);
}

#[test]
fn unreadable_expiry_counts_as_expired_and_can_be_purged() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    let hash = store.put_payload(&redacted(json!({"old": true}))).unwrap();
    let mut entry = entry("odd", &hash, 60);
    // Written by an earlier version for a very large --ttl-seconds.
    entry.expires_at = "+287396-10-12T08:59:59Z".to_string();
    store.put_entry("odd", &entry).unwrap();
    assert!(store.get_entry("odd").unwrap().is_none());
    assert_eq!(store.purge_expired(Utc::now()).unwrap().purged_entries, 1);
}

#[test]
fn a_saved_out_of_range_retention_age_keeps_everything_and_blocks_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    let budget = |max_age_seconds| StorageBudget {
        source: BudgetSource::StorePolicy,
        max_age_seconds: Some(max_age_seconds),
        ..StorageBudget::default()
    };
    store.set_storage_budget(&budget(3600)).unwrap();
    for age in [
        prog_core::MAX_LIFETIME_SECONDS + 1,
        9_999_999_999_999,
        u64::MAX,
    ] {
        let error = store.set_storage_budget(&budget(age)).unwrap_err();
        assert_eq!(error.kind(), "bad_args");
        assert_eq!(store.storage_budget().unwrap().max_age_seconds, Some(3600));
    }
    // A version without the check could save any value.
    for age in [9_999_999_999_999, u64::MAX] {
        store.release().unwrap();
        write_raw_storage_budget(dir.path(), &budget(age));
        let hash = store.put_payload(&redacted(json!({"n": 1}))).unwrap();
        assert!(store.put_entry("kept", &entry("kept", &hash, 60)).unwrap());
    }
}

/// Write a policy the way a version without range checks would have.
fn write_raw_storage_budget(dir: &std::path::Path, budget: &StorageBudget) {
    let db = redb::Database::create(dir.join("cache/data.redb")).unwrap();
    let write = db.begin_write().unwrap();
    {
        let mut state = write
            .open_table(redb::TableDefinition::<&str, &[u8]>::new("state"))
            .unwrap();
        let bytes = serde_json::to_vec(budget).unwrap();
        state.insert("storage_budget", bytes.as_slice()).unwrap();
    }
    write.commit().unwrap();
}

#[test]
fn profiles_reject_new_out_of_range_ttls_but_keep_working_with_a_saved_one() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    let with_ttl = |current: Option<SourceProfile>, ttl| {
        let mut profile = add_operation(current, "op");
        profile.cache.ttl_seconds = Some(ttl);
        profile
    };
    assert_eq!(
        store
            .update_profile("demo", |current| with_ttl(current, u64::MAX))
            .unwrap_err()
            .kind(),
        "bad_args"
    );
    store
        .update_profile("demo", |current| with_ttl(current, 60))
        .unwrap();
    let path = dir.path().join("profiles/demo.json");
    let mut saved: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    saved["cache"]["ttl_seconds"] = json!(u64::MAX);
    fs::write(&path, saved.to_string()).unwrap();
    store
        .update_profile("demo", |current| add_operation(current, "second"))
        .unwrap();
}

#[test]
fn observations_are_immutable_redacted_and_metadata_survive_payload_purge() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    let payload = redacted(json!({"ok": true}));
    let payload_hash = store.put_payload(&payload).unwrap();
    let captured_at = "2026-07-13T12:00:00Z".to_string();
    let first = store
        .record_observation(NewObservation {
            payload_hash: payload_hash.clone(),
            availability: EvidenceAvailability::Recoverable,
            invocation_fingerprint: "sha256:invocation".to_string(),
            source_id: "source".to_string(),
            operation: "read".to_string(),
            captured_at: Some(captured_at.clone()),
            capture: CaptureCompleteness::complete(0),
            lineage: ObservationLineage::default(),
            extra: serde_json::Map::from_iter([(
                "api_token".to_string(),
                json!("plain-observation-secret"),
            )]),
            ..NewObservation::default()
        })
        .unwrap();
    let second = store
        .record_observation(NewObservation {
            payload_hash: payload_hash.clone(),
            availability: EvidenceAvailability::Recoverable,
            invocation_fingerprint: "sha256:invocation".to_string(),
            source_id: "source".to_string(),
            operation: "read".to_string(),
            captured_at: Some(captured_at),
            capture: CaptureCompleteness::complete(0),
            lineage: ObservationLineage {
                parent_id: Some(first.observation_id.clone()),
                ..ObservationLineage::default()
            },
            ..NewObservation::default()
        })
        .unwrap();

    assert_ne!(first.observation_id, second.observation_id);
    assert_eq!(first.invocation_fingerprint, second.invocation_fingerprint);
    assert_eq!(
        second.lineage.parent_id.as_deref(),
        Some(first.observation_id.as_str())
    );
    assert!(
        !serde_json::to_string(&first)
            .unwrap()
            .contains("plain-observation-secret")
    );
    assert_eq!(first.extra["api_token"], "[REDACTED:secret_field]");

    let mut entry = entry("observation-cache", &payload_hash, 60);
    entry.observation_id = Some(first.observation_id.clone());
    store.put_entry(&entry.key.clone(), &entry).unwrap();
    let summary = store.purge_source("source").unwrap();
    assert_eq!(summary.purged_payloads, 1);
    let retained = store
        .get_observation(&first.observation_id)
        .unwrap()
        .unwrap();
    assert_eq!(retained.availability, EvidenceAvailability::MetadataOnly);
    assert_eq!(
        store
            .get_observation(&second.observation_id)
            .unwrap()
            .unwrap()
            .availability,
        EvidenceAvailability::MetadataOnly
    );
}

#[test]
fn observations_have_bounded_stable_listing() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    for (index, captured_at) in ["2026-07-12T12:00:00Z", "2026-07-13T12:00:00Z"]
        .into_iter()
        .enumerate()
    {
        store
            .record_observation(NewObservation {
                payload_hash: format!("sha256:{index}"),
                availability: EvidenceAvailability::MetadataOnly,
                invocation_fingerprint: format!("sha256:invoke-{index}"),
                source_id: "source".to_string(),
                operation: "read".to_string(),
                captured_at: Some(captured_at.to_string()),
                capture: CaptureCompleteness::complete(0),
                ..NewObservation::default()
            })
            .unwrap();
    }
    let listed = store.list_observations(1).unwrap();
    assert_eq!(listed.observations.len(), 1);
    assert_eq!(listed.observations[0].captured_at, "2026-07-13T12:00:00Z");
}

#[test]
fn profile_updates_converge_under_locking() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::open(dir.path()).unwrap());

    let left_store = Arc::clone(&store);
    let left = thread::spawn(move || {
        left_store
            .update_profile("local", |current| add_operation(current, "left"))
            .unwrap();
    });
    let right_store = Arc::clone(&store);
    let right = thread::spawn(move || {
        right_store
            .update_profile("local", |current| add_operation(current, "right"))
            .unwrap();
    });
    left.join().unwrap();
    right.join().unwrap();

    let profile = store.read_profile("local").unwrap().unwrap();
    let mut operations: Vec<&str> = profile
        .operations
        .iter()
        .map(|operation| operation.id.as_str())
        .collect();
    operations.sort();
    assert_eq!(operations, vec!["left", "right"]);
    assert_eq!(profile.revision, 2);
}

#[test]
fn profile_ids_cannot_escape_profiles_directory() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();

    for id in [
        "",
        ".",
        "..",
        "../outside",
        "nested/source",
        "nested\\source",
    ] {
        let update_error = store
            .update_profile(id, |current| add_operation(current, "op"))
            .unwrap_err();
        assert_eq!(update_error.kind(), "bad_args");

        let read_error = store.read_profile(id).unwrap_err();
        assert_eq!(read_error.kind(), "bad_args");
    }

    store
        .update_profile("github.issues-prod_1", |current| {
            add_operation(current, "op")
        })
        .unwrap();
    assert!(
        dir.path()
            .join("profiles")
            .join("github.issues-prod_1.json")
            .exists()
    );
    assert!(!dir.path().join("outside.json").exists());
}

#[cfg(unix)]
#[test]
fn store_uses_private_permissions() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let store_dir = dir.path().join(".prog");
    Store::open(&store_dir).unwrap();

    assert_eq!(
        std::fs::metadata(&store_dir).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        std::fs::metadata(store_dir.join("cache/data.redb"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
}

/// `--dir .` must not lock other users out of a project directory.
#[cfg(unix)]
#[test]
fn an_existing_directory_keeps_its_permissions_and_the_data_stays_private() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("project");
    std::fs::create_dir_all(project.join("logs")).unwrap();
    for path in [&project, &project.join("logs")] {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let store = Store::open(&project).unwrap();
    store
        .put_payload(&redacted(json!({"value": "private"})))
        .unwrap();
    let mode = |path: &str| {
        std::fs::metadata(project.join(path))
            .unwrap()
            .permissions()
            .mode()
            & 0o777
    };
    assert_eq!(mode(""), 0o755);
    assert_eq!(mode("logs"), 0o755);
    assert_eq!(mode("cache"), 0o700);
    assert_eq!(mode("profiles"), 0o700);
    assert_eq!(mode("cache/data.redb"), 0o600);
}

proptest! {
    #[test]
    fn persistence_redaction_is_idempotent_and_removes_secret_values(secret in "[A-Z0-9]{8,32}") {
        let raw_secret = format!("SECRET-{secret}");
        let payload = json!({
            "token": raw_secret,
            "nested": [
                {"password": raw_secret, "safe": "visible"},
                {"deep": {"api_key": raw_secret}}
            ]
        });
        let policy = RedactionPolicy::default();

        let (once, paths) = policy.apply_persistence(&payload);
        let (twice, _) = policy.apply_persistence(&once);

        prop_assert_eq!(once.clone(), twice);
        prop_assert_eq!(paths.len(), 3);
        prop_assert!(!serde_json::to_string(&once).unwrap().contains(&raw_secret));
        prop_assert_eq!(once["nested"][0]["safe"].clone(), json!("visible"));
    }

    #[test]
    fn redacted_payload_stays_redacted_through_store_and_expansion(secret in "[A-Z0-9]{8,32}") {
        let raw_secret = format!("SECRET-{secret}");
        let payload = json!({
            "items": [
                {
                    "id": 1,
                    "token": raw_secret,
                    "nested": {"password": raw_secret},
                    "safe": "visible"
                }
            ]
        });
        let redacted = RawPayload::new(payload).redact(&RedactionPolicy::default()).payload;
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let hash = store.put_payload(&redacted).unwrap();
        let stored = store.get_payload(&hash).unwrap().unwrap();
        let scoped = ScopedSlice::new(
            ExpansionScope::new("/items").unwrap(),
            SliceRequest {
                path: Some("/items/0".to_string()),
                limit: None,
                depth: None,
                fields: Vec::new(),
                omit: Vec::new(),
                extra: serde_json::Map::new(),
            },
        )
        .unwrap();
        let projection = expand(
            &stored,
            &scoped,
            &PreviewPolicy::default(),
        )
        .unwrap();

        prop_assert!(!serde_json::to_string(stored.as_value()).unwrap().contains(&raw_secret));
        prop_assert!(!serde_json::to_string(&projection).unwrap().contains(&raw_secret));
        prop_assert_eq!(projection.preview["safe"].clone(), json!("visible"));
    }
}

fn redacted(value: Value) -> RedactedPayload {
    RawPayload::new(value)
        .redact(&RedactionPolicy::default())
        .payload
}

fn entry(key: &str, payload_hash: &str, ttl_seconds: i64) -> CacheEntryMeta {
    let mut entry = new_cache_entry(
        key.to_string(),
        payload_hash.to_string(),
        "source".to_string(),
        "op".to_string(),
        12,
        ttl_seconds,
    );
    entry.key = key.to_string();
    entry
}

fn format_time(value: chrono::DateTime<Utc>) -> String {
    value.to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn add_operation(current: Option<SourceProfile>, id: &str) -> SourceProfile {
    let mut profile = current.unwrap_or_else(|| SourceProfile {
        schema: "prog.source_profile".to_string(),
        id: "local".to_string(),
        kind: SourceKind::Cli,
        revision: 0,
        description: None,
        operations: Vec::new(),
        auth: Vec::new(),
        cache: CachePolicy::default(),
        trust: TrustSettings::default(),
        effect_defaults: EffectSet::default(),
        redaction: prog_core::RedactionConfig::default(),
        disclosure_budget: None,
        extra: serde_json::Map::new(),
    });
    if !profile
        .operations
        .iter()
        .any(|operation| operation.id == id)
    {
        profile.operations.push(OperationProfile {
            id: id.to_string(),
            description: None,
            input_schema: Value::Null,
            output_shape: None,
            declared_output_schema: None,
            effects: EffectSet::default(),
            cache: CachePolicy::default(),
            pagination: None,
            source_state: None,
            extra: serde_json::Map::new(),
        });
    }
    profile
}

/// A store can come from somewhere else (`./.prog` in a cloned repository), so
/// a link in it must never make prog write or delete outside it.
#[cfg(unix)]
mod links {
    use std::{fs, os::unix::fs::symlink, path::Path};

    use chrono::{TimeDelta, Utc};
    use prog_core::{SourceProfile, Store};

    /// The names prog gives to results it keeps outside the database.
    fn kept_name(digit: char) -> String {
        format!("{}.json", digit.to_string().repeat(64))
    }

    fn victims(dir: &Path) -> Vec<String> {
        let names = vec!["notes.txt".to_string(), kept_name('a')];
        for name in &names {
            fs::write(dir.join(name), "keep me").unwrap();
        }
        names
    }

    #[test]
    fn purge_does_not_follow_a_linked_directory() {
        let outside = tempfile::tempdir().unwrap();
        let names = victims(outside.path());
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        symlink(outside.path(), dir.path().join("cache/unsaved")).unwrap();
        store
            .purge_expired(Utc::now() + TimeDelta::days(30))
            .unwrap();
        store.purge_all().unwrap();
        for name in names {
            assert!(outside.path().join(&name).exists(), "{name} was deleted");
        }
    }

    #[test]
    fn purge_removes_only_results_that_prog_kept() {
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("target"), "keep me").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let unsaved = dir.path().join("cache/unsaved");
        fs::create_dir(&unsaved).unwrap();
        victims(&unsaved);
        fs::write(unsaved.join(format!("{}.tmp", kept_name('b'))), "half").unwrap();
        fs::create_dir(unsaved.join(kept_name('c'))).unwrap();
        symlink(outside.path().join("target"), unsaved.join(kept_name('d'))).unwrap();
        store.purge_all().unwrap();
        assert!(unsaved.join("notes.txt").exists());
        assert!(!unsaved.join(kept_name('a')).exists());
        assert!(!unsaved.join(format!("{}.tmp", kept_name('b'))).exists());
        assert!(unsaved.join(kept_name('c')).is_dir());
        assert_eq!(fs::read(outside.path().join("target")).unwrap(), b"keep me");
    }

    /// An entry that cannot be read must not stop the database from being
    /// erased.
    #[test]
    fn purge_erases_the_database_when_kept_results_cannot_be_listed() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        fs::write(dir.path().join("cache/unsaved"), "not a directory").unwrap();
        store.purge_all().unwrap();
    }

    #[test]
    fn a_linked_database_file_is_refused_and_its_target_untouched() {
        use std::os::unix::fs::PermissionsExt;
        let outside = tempfile::tempdir().unwrap();
        let empty = outside.path().join("empty");
        fs::write(&empty, "").unwrap();
        fs::set_permissions(&empty, fs::Permissions::from_mode(0o644)).unwrap();
        for target in [empty.clone(), outside.path().join("missing")] {
            let dir = tempfile::tempdir().unwrap();
            fs::create_dir(dir.path().join("cache")).unwrap();
            symlink(&target, dir.path().join("cache/data.redb")).unwrap();
            let Err(error) = Store::open(dir.path()) else {
                panic!("a link was followed");
            };
            assert!(error.to_string().contains("symbolic link"), "{error}");
        }
        assert_eq!(fs::read(&empty).unwrap(), b"");
        let mode = fs::metadata(&empty).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o644);
        assert!(!outside.path().join("missing").exists());
    }

    #[test]
    fn a_linked_store_directory_is_used_but_a_linked_part_of_it_is_refused() {
        let outside = tempfile::tempdir().unwrap();
        for part in ["cache", "profiles", "logs"] {
            let dir = tempfile::tempdir().unwrap();
            symlink(outside.path(), dir.path().join(part)).unwrap();
            let Err(error) = Store::open(dir.path()) else {
                panic!("a link was followed");
            };
            assert!(error.to_string().contains("symbolic link"), "{error}");
            assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0, "{part}");
        }
        let dir = tempfile::tempdir().unwrap();
        symlink(outside.path(), dir.path().join("store")).unwrap();
        Store::open(dir.path().join("store")).unwrap();
        assert!(outside.path().join("cache/data.redb").exists());
    }

    #[test]
    fn a_linked_profile_lock_creates_nothing_outside_the_store() {
        let outside = tempfile::tempdir().unwrap();
        let target = outside.path().join("missing");
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        symlink(&target, dir.path().join("profiles/demo.lock")).unwrap();
        let profile: SourceProfile =
            serde_json::from_str(include_str!("fixtures/cli_source_profile.json")).unwrap();
        let result = store.update_profile("demo", |_| profile.clone());
        assert!(result.is_err());
        assert!(!target.exists());
    }
}
