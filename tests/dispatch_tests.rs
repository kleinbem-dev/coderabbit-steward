use coderabbit_steward::db::Db;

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
async fn conditional_queue_timeout_and_atomic_run_consumption() {
    let (_dir, db) = test_db().await;
    let repo = "kleinbem/dispatch";

    let row = db
        .enqueue_pr_if_absent(repo, 12, None)
        .await
        .unwrap()
        .unwrap();
    assert!(db.mark_queue_triggered_if_waiting(row.id).await.unwrap());
    let triggered = db.list_active_queue(repo).await.unwrap().pop().unwrap();

    // Completing the PR changes state to 'done'; stale timeout_queue_if_unchanged must return false.
    db.complete_queue_for_pr(repo, 12, "done").await.unwrap();
    assert!(!db
        .timeout_queue_if_unchanged(triggered.id, &triggered.updated_at)
        .await
        .unwrap());
    assert_eq!(db.list_queue(Some(repo)).await.unwrap()[0].state, "done");

    // Unchanged triggered row times out cleanly once.
    let row2 = db
        .enqueue_pr_if_absent(repo, 13, None)
        .await
        .unwrap()
        .unwrap();
    assert!(db.mark_queue_triggered_if_waiting(row2.id).await.unwrap());
    let t2 = db.list_active_queue(repo).await.unwrap().pop().unwrap();
    assert!(db
        .timeout_queue_if_unchanged(t2.id, &t2.updated_at)
        .await
        .unwrap());
    assert!(!db
        .timeout_queue_if_unchanged(t2.id, &t2.updated_at)
        .await
        .unwrap());

    // Recording a proactive review run consumes its queue row in the same transaction.
    let q_full = db
        .enqueue_review(repo, "full", None, Some(r#"["src/lib.rs"]"#))
        .await
        .unwrap();
    assert!(db.mark_queue_triggered_if_waiting(q_full.id).await.unwrap());
    let run_id = db
        .record_review_run_and_consume_queue(
            repo,
            99,
            "deadbeef",
            "proactive",
            None,
            Some(q_full.id),
        )
        .await
        .unwrap();
    assert!(run_id > 0);
    assert!(db.list_active_queue(repo).await.unwrap().is_empty());
    assert_eq!(db.list_open_proactive_runs(repo).await.unwrap().len(), 1);
}
