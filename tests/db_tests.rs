use coderabbit_steward::budget::{BudgetLedger, SpendRecord, SpendState};
use coderabbit_steward::coverage::FileCoverageState;
use coderabbit_steward::db::Db;
use coderabbit_steward::findings::ParsedFinding;
use coderabbit_steward::parse::check_run::CheckRunOutcome;
use coderabbit_steward::parse::comment::BotMessage;
use jiff::{SignedDuration, Timestamp};

fn ts(s: &str) -> Timestamp {
    s.parse().expect("valid timestamp")
}

async fn test_db() -> (tempfile::TempDir, Db) {
    let dir = tempfile::tempdir().unwrap();
    let db_url = format!(
        "sqlite://{}?mode=rwc",
        dir.path().join("db.sqlite").display()
    );
    let db = Db::connect(&db_url).await.unwrap();
    (dir, db)
}

#[tokio::test]
async fn budget_load_includes_more_than_50_active_spends() {
    let (_dir, db) = test_db().await;
    let repo = "kleinbem/high-limit";
    let base = ts("2026-11-22T10:00:00Z");

    let mut ledger = BudgetLedger {
        limit: 60,
        ..Default::default()
    };
    for i in 0..60 {
        ledger.spends.push(SpendRecord {
            at: base + SignedDuration::from_secs(i * 30),
            state: SpendState::Confirmed,
            cause: "observed_pr".to_string(),
            identity: "kleinbem".to_string(),
            pr: Some(i as u64 + 1),
            check_run_id: Some(1000 + i as u64),
        });
    }
    let now = base + SignedDuration::from_mins(35);
    db.save_budget_ledger(repo, &ledger, now).await.unwrap();

    let loaded = db.load_budget_ledger(repo).await.unwrap();
    let snap = loaded.snapshot(now);
    assert_eq!(snap.limit, 60);
    assert_eq!(snap.remaining, 0);
    assert!(!snap.free);
}

#[tokio::test]
async fn refill_samples_survive_save_and_load() {
    let (_dir, db) = test_db().await;
    let repo = "kleinbem/refill-history";
    let t0 = ts("2026-11-22T10:00:00Z");

    // 1. Confirmed spend at t0, then rate-limited at +10m with 110m wait -> 120m refill sample.
    db.update_budget_ledger(repo, t0 + SignedDuration::from_mins(10), |ledger| {
        ledger.apply_check_run(
            &CheckRunOutcome::Reviewed {
                started_at: t0,
                completed_at: None,
            },
            Some(1),
            Some(101),
            "kleinbem",
            "pr",
        );
        ledger.apply_bot_message(&BotMessage::RateLimited {
            at: t0 + SignedDuration::from_mins(10),
            minutes_until_free: 110,
        });
    })
    .await
    .unwrap();

    let after_first = db.load_budget_ledger(repo).await.unwrap();
    assert_eq!(after_first.refill_minutes, 120);
    assert_eq!(after_first.refill_samples.len(), 1);

    // 2. Later within 7 days, a 60-minute sample must preserve the 7-day max of 120 minutes.
    let t1 = t0 + SignedDuration::from_hours(4);
    let after_second = db
        .update_budget_ledger(repo, t1 + SignedDuration::from_mins(10), |ledger| {
            ledger.apply_check_run(
                &CheckRunOutcome::Reviewed {
                    started_at: t1,
                    completed_at: None,
                },
                Some(2),
                Some(102),
                "kleinbem",
                "pr",
            );
            ledger.apply_bot_message(&BotMessage::RateLimited {
                at: t1 + SignedDuration::from_mins(10),
                minutes_until_free: 50,
            });
        })
        .await
        .unwrap();
    assert_eq!(after_second.refill_minutes, 120);

    // 3. A lone 60-minute sample with no prior history still produces 60.
    let fresh_repo = "kleinbem/fresh-refill";
    let fresh = db
        .update_budget_ledger(fresh_repo, t0 + SignedDuration::from_mins(10), |ledger| {
            ledger.apply_check_run(
                &CheckRunOutcome::Reviewed {
                    started_at: t0,
                    completed_at: None,
                },
                Some(1),
                Some(201),
                "kleinbem",
                "pr",
            );
            ledger.apply_bot_message(&BotMessage::RateLimited {
                at: t0 + SignedDuration::from_mins(10),
                minutes_until_free: 50,
            });
        })
        .await
        .unwrap();
    assert_eq!(fresh.refill_minutes, 60);
}

#[tokio::test]
async fn save_budget_ledger_deletes_removed_provisional_spends_and_keeps_confirmed() {
    let (_dir, db) = test_db().await;
    let repo = "kleinbem/provisional";
    let t0 = ts("2026-11-22T10:00:00Z");
    let t1 = t0 + SignedDuration::from_mins(5);

    // Seed one confirmed spend and one provisional spend.
    db.update_budget_ledger(repo, t1, |ledger| {
        ledger.limit = 2;
        ledger.apply_check_run(
            &CheckRunOutcome::Reviewed {
                started_at: t0,
                completed_at: None,
            },
            Some(1),
            Some(10),
            "kleinbem",
            "pr",
        );
        ledger.apply_check_run(
            &CheckRunOutcome::InProgress { started_at: t1 },
            Some(2),
            Some(20),
            "kleinbem",
            "pr",
        );
    })
    .await
    .unwrap();

    // Rate-limiting check run 20 drops the provisional spend.
    db.update_budget_ledger(repo, t1 + SignedDuration::from_mins(1), |ledger| {
        ledger.apply_check_run(
            &CheckRunOutcome::RateLimited {
                started_at: t1,
                completed_at: Some(t1 + SignedDuration::from_mins(1)),
            },
            Some(2),
            Some(20),
            "kleinbem",
            "pr",
        );
    })
    .await
    .unwrap();

    // Reload must NOT restore the removed provisional spend, and must keep the confirmed spend.
    let loaded = db.load_budget_ledger(repo).await.unwrap();
    assert_eq!(loaded.spends.len(), 1);
    assert_eq!(loaded.spends[0].state, SpendState::Confirmed);
    assert_eq!(loaded.spends[0].at, t0);
}

#[tokio::test]
async fn stale_revue_coverage_without_blob_preserves_unreviewed_lines() {
    let (_dir, db) = test_db().await;
    let repo = "kleinbem/cov";

    // Existing row: reviewed at commit_new (blob_new), then modified with 15 unreviewed lines.
    db.upsert_file_coverage(
        repo,
        &FileCoverageState {
            path: "src/lib.rs".to_string(),
            reviewed_blob: Some("blob_new".to_string()),
            current_blob: None,
            reviewed_commit: Some("commit_new".to_string()),
            by: Some("coderabbit".to_string()),
            unreviewed_lines: 15,
            unreviewed_since: Some("2026-11-22T10:00:00Z".to_string()),
            excluded: false,
        },
    )
    .await
    .unwrap();

    // Stale report for commit_old without a blob_sha must NOT clear unreviewed_lines.
    let after = db
        .apply_revue_coverage(repo, "commit_old", &[("src/lib.rs".to_string(), None)])
        .await
        .unwrap();
    let row = after.iter().find(|f| f.path == "src/lib.rs").unwrap();
    assert_eq!(row.unreviewed_lines, 15);
    assert_eq!(row.reviewed_commit.as_deref(), Some("commit_new"));

    // Report for the same commit without a blob_sha still clears unreviewed_lines.
    let after_same = db
        .apply_revue_coverage(repo, "commit_new", &[("src/lib.rs".to_string(), None)])
        .await
        .unwrap();
    let row_same = after_same.iter().find(|f| f.path == "src/lib.rs").unwrap();
    assert_eq!(row_same.unreviewed_lines, 0);
    assert_eq!(row_same.by.as_deref(), Some("revue"));

    // File subsequently moves from blob_b1 to blob_b2 while reviewed_commit stays commit_new:
    // a delayed Revue report for commit_new + blob_b1 must preserve current_blob=blob_b2 and unreviewed_lines.
    db.upsert_file_coverage(
        repo,
        &FileCoverageState {
            path: "src/lib.rs".to_string(),
            reviewed_blob: Some("blob_b1".to_string()),
            current_blob: Some("blob_b2".to_string()),
            reviewed_commit: Some("commit_new".to_string()),
            by: Some("coderabbit".to_string()),
            unreviewed_lines: 12,
            unreviewed_since: Some("2026-11-22T11:00:00Z".to_string()),
            excluded: false,
        },
    )
    .await
    .unwrap();

    let after_stale_blob = db
        .apply_revue_coverage(
            repo,
            "commit_new",
            &[("src/lib.rs".to_string(), Some("blob_b1".to_string()))],
        )
        .await
        .unwrap();
    let row_stale = after_stale_blob
        .iter()
        .find(|f| f.path == "src/lib.rs")
        .unwrap();
    assert_eq!(row_stale.unreviewed_lines, 12);
    assert_eq!(row_stale.current_blob.as_deref(), Some("blob_b2"));

    // Never-reviewed file without blob_sha is rejected when scan cursor does not match,
    // and accepted when scan cursor matches commit_sha.
    db.upsert_file_coverage(
        repo,
        &FileCoverageState {
            path: "src/new.rs".to_string(),
            reviewed_blob: None,
            current_blob: Some("blob_cur".to_string()),
            reviewed_commit: None,
            by: None,
            unreviewed_lines: 1,
            unreviewed_since: Some("2026-11-22T11:00:00Z".to_string()),
            excluded: false,
        },
    )
    .await
    .unwrap();
    db.set_scan_cursor(repo, "commit_head").await.unwrap();
    let after_old = db
        .apply_revue_coverage(repo, "commit_older", &[("src/new.rs".to_string(), None)])
        .await
        .unwrap();
    assert_eq!(
        after_old.iter().find(|f| f.path == "src/new.rs").unwrap().unreviewed_lines,
        1
    );
    let after_head = db
        .apply_revue_coverage(repo, "commit_head", &[("src/new.rs".to_string(), None)])
        .await
        .unwrap();
    assert_eq!(
        after_head.iter().find(|f| f.path == "src/new.rs").unwrap().unreviewed_lines,
        0
    );
}

#[tokio::test]
async fn concurrent_finding_status_updates_never_record_stale_from_status() {
    let (_dir, db) = test_db().await;
    let parsed = ParsedFinding {
        path: "src/db.rs".to_string(),
        line: Some(10),
        severity: "minor".to_string(),
        category: "general".to_string(),
        title: "Test finding".to_string(),
        body: "Body".to_string(),
        code_quote: "let x = 1;".to_string(),
    };
    let (id, _) = db
        .upsert_finding("kleinbem/demo", &parsed, Some("sha1"), None)
        .await
        .unwrap();

    let (r1, r2) = tokio::join!(
        db.update_finding_status(id, "real", "a1"),
        db.update_finding_status(id, "false", "a2"),
    );

    // At least one must succeed; any succeeded transitions must form a valid contiguous chain
    // starting from 'new' and ending at the persisted status.
    assert!(r1.is_ok() || r2.is_ok());

    let events: Vec<(String, String)> = sqlx::query_as(
        "SELECT from_status, to_status FROM finding_events WHERE finding_id = ?1 ORDER BY id ASC",
    )
    .bind(id)
    .fetch_all(&db.pool)
    .await
    .unwrap();
    assert!(!events.is_empty());

    let mut expected_from = "new".to_string();
    for (from_s, to_s) in &events {
        assert_eq!(from_s, &expected_from, "stale from_status in {events:?}");
        expected_from = to_s.clone();
    }

    let final_status: String = sqlx::query_scalar("SELECT status FROM findings WHERE id = ?1")
        .bind(id)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(final_status, expected_from);
}

#[tokio::test]
async fn provisional_spend_does_not_persist_explicit_throttle_deadline() {
    use coderabbit_steward::parse::check_run::CheckRunOutcome;

    let (_dir, db) = test_db().await;
    let repo = "kleinbem/prov";
    let t0 = ts("2026-11-22T10:00:00Z");

    db.update_budget_ledger(repo, t0, |ledger| {
        ledger.apply_check_run(
            &CheckRunOutcome::InProgress { started_at: t0 },
            Some(1),
            Some(42),
            "kleinbem",
            "pr-webhook",
        );
    })
    .await
    .unwrap();

    // After 16 minutes the provisional spend expires and must NOT be blocked by a persisted estimate.
    let reloaded = db.load_budget_ledger(repo).await.unwrap();
    assert!(reloaded.next_free_at.is_none());
    assert!(reloaded.snapshot(t0 + SignedDuration::from_mins(16)).free);
}

#[tokio::test]
async fn check_run_observation_transitions_once_from_in_progress_to_completed() {
    let (_dir, db) = test_db().await;
    let repo = "kleinbem/obs";

    let first = db
        .record_check_run_observation(
            repo,
            555,
            Some(10),
            "{}",
            r#"{"in_progress":{"started_at":"2026-11-22T10:00:00Z"}}"#,
            false,
        )
        .await
        .unwrap();
    assert!(first);

    // Delayed queued payload must NOT replace InProgress.
    let delayed_queued = db
        .record_check_run_observation(repo, 555, Some(10), "{}", r#""queued""#, false)
        .await
        .unwrap();
    assert!(!delayed_queued);

    // Poller sees completed outcome: must transition and return true once.
    let second = db
        .record_check_run_observation(
            repo,
            555,
            Some(10),
            "{}",
            r#"{"reviewed":{"started_at":"2026-11-22T10:00:00Z","completed_at":"2026-11-22T10:02:00Z"}}"#,
            true,
        )
        .await
        .unwrap();
    assert!(second);

    // Subsequent poll of the same completed check_run must return false.
    let third = db
        .record_check_run_observation(
            repo,
            555,
            Some(10),
            "{}",
            r#"{"reviewed":{"started_at":"2026-11-22T10:00:00Z","completed_at":"2026-11-22T10:02:00Z"}}"#,
            true,
        )
        .await
        .unwrap();
    assert!(!third);
}
#[tokio::test]
async fn apply_proactive_coverage_rejects_stale_tree_when_cursor_advanced() {
    use coderabbit_steward::coverage::CommitFileChange;
    use std::collections::HashMap;

    let (_dir, db) = test_db().await;
    let repo = "kleinbem/proactive";
    db.set_scan_cursor(repo, "commit_c").await.unwrap();
    db.upsert_file_coverage(
        repo,
        &FileCoverageState {
            path: "src/lib.rs".into(),
            reviewed_blob: Some("blob_a".into()),
            current_blob: Some("blob_c".into()),
            reviewed_commit: Some("commit_a".into()),
            by: Some("pr".into()),
            unreviewed_lines: 20,
            unreviewed_since: Some("2026-11-22T10:00:00Z".into()),
            excluded: false,
        },
    )
    .await
    .unwrap();

    // Tree snapshot fetched at commit_b (before poller advanced to commit_c) must NOT clear blob_c.
    let stale_tree = HashMap::from([("src/lib.rs".to_string(), "blob_b".to_string())]);
    let reviewed = vec![CommitFileChange {
        path: "src/lib.rs".into(),
        blob_sha: Some("blob_b".into()),
        lines_changed: 10,
        removed: false,
    }];
    let applied = db
        .apply_proactive_coverage(repo, &reviewed, "snap_b", &stale_tree, Some("commit_b"))
        .await
        .unwrap();
    assert!(!applied);
    let row = db.list_file_coverage(repo).await.unwrap().pop().unwrap();
    assert_eq!(row.current_blob.as_deref(), Some("blob_c"));
    assert_eq!(row.unreviewed_lines, 20);

    // Matching cursor commits normally.
    let fresh_tree = HashMap::from([("src/lib.rs".to_string(), "blob_c".to_string())]);
    let reviewed_c = vec![CommitFileChange {
        path: "src/lib.rs".into(),
        blob_sha: Some("blob_c".into()),
        lines_changed: 20,
        removed: false,
    }];
    let applied_c = db
        .apply_proactive_coverage(repo, &reviewed_c, "snap_c", &fresh_tree, Some("commit_c"))
        .await
        .unwrap();
    assert!(applied_c);
    let row_c = db.list_file_coverage(repo).await.unwrap().pop().unwrap();
    assert_eq!(row_c.unreviewed_lines, 0);
}

#[tokio::test]
async fn fork_upsert_applies_opt_out_atomically_and_backfill_preserves_reviewed_rows() {
    let (_dir, db) = test_db().await;

    // Newly discovered fork starts opted out immediately and reports fork_parent_missing = true.
    db.upsert_repo_with_fork("kleinbem", "forked", "public", 0, "main", true)
        .await
        .unwrap();
    let repo = &db.list_repos().await.unwrap()[0];
    assert_eq!(repo.is_fork, 1);
    assert_eq!(repo.proactive_enabled, 0);
    assert_eq!(repo.shepherd_enabled, 0);
    assert!(db.fork_parent_missing("kleinbem", "forked").await.unwrap());

    // backfill_current_blobs fills NULL current_blob without overwriting reviewed fields or recreating deleted rows.
    db.upsert_file_coverage(
        "kleinbem/forked",
        &FileCoverageState {
            path: "src/a.rs".into(),
            reviewed_blob: Some("b_new".into()),
            current_blob: Some("b_new".into()),
            reviewed_commit: Some("c_new".into()),
            by: Some("proactive".into()),
            unreviewed_lines: 0,
            unreviewed_since: None,
            excluded: false,
        },
    )
    .await
    .unwrap();
    db.upsert_file_coverage(
        "kleinbem/forked",
        &FileCoverageState {
            path: "src/b.rs".into(),
            reviewed_blob: None,
            current_blob: None,
            reviewed_commit: None,
            by: None,
            unreviewed_lines: 5,
            unreviewed_since: Some("2026-11-22T10:00:00Z".into()),
            excluded: false,
        },
    )
    .await
    .unwrap();

    db.backfill_current_blobs(
        "kleinbem/forked",
        &[
            ("src/a.rs".into(), "b_old".into()),
            ("src/b.rs".into(), "b_filled".into()),
            ("src/deleted.rs".into(), "b_del".into()),
        ],
    )
    .await
    .unwrap();

    let rows = db.list_file_coverage("kleinbem/forked").await.unwrap();
    assert_eq!(rows.len(), 2);
    let a = rows.iter().find(|r| r.path == "src/a.rs").unwrap();
    assert_eq!(a.current_blob.as_deref(), Some("b_new"));
    assert_eq!(a.unreviewed_lines, 0);
    let b = rows.iter().find(|r| r.path == "src/b.rs").unwrap();
    assert_eq!(b.current_blob.as_deref(), Some("b_filled"));
}
