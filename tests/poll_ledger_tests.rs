use coderabbit_steward::budget::SpendState;
use coderabbit_steward::db::{Db, PollObservation};
use coderabbit_steward::parse::check_run::CheckRunOutcome;
use jiff::Timestamp;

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
async fn commit_poll_observations_promotes_completion_and_ledger_atomically() {
    let (_dir, db) = test_db().await;
    let repo = "kleinbem/poll-atomic";
    let t0 = ts("2026-11-22T10:00:00Z");
    let t_done = ts("2026-11-22T10:02:00Z");

    let in_prog = CheckRunOutcome::InProgress { started_at: t0 };
    let applied1 = db
        .commit_poll_observations_and_ledger(
            repo,
            t0,
            &[PollObservation::CheckRun {
                github_id: 777,
                pr: 1,
                payload: "{}".into(),
                outcome_json: serde_json::to_string(&in_prog).unwrap(),
                outcome: in_prog,
                is_completed: false,
                author: "kleinbem".into(),
            }],
        )
        .await
        .unwrap();
    assert_eq!(applied1, 1);
    assert_eq!(
        db.load_budget_ledger(repo).await.unwrap().spends[0].state,
        SpendState::Provisional
    );

    let reviewed = CheckRunOutcome::Reviewed {
        started_at: t0,
        completed_at: Some(t_done),
    };
    let item = PollObservation::CheckRun {
        github_id: 777,
        pr: 1,
        payload: "{}".into(),
        outcome_json: serde_json::to_string(&reviewed).unwrap(),
        outcome: reviewed,
        is_completed: true,
        author: "kleinbem".into(),
    };
    let applied2 = db
        .commit_poll_observations_and_ledger(repo, t_done, std::slice::from_ref(&item))
        .await
        .unwrap();
    assert_eq!(applied2, 1);
    assert_eq!(
        db.load_budget_ledger(repo).await.unwrap().spends[0].state,
        SpendState::Confirmed
    );

    // Replaying the same completed observation is a no-op.
    assert_eq!(
        db.commit_poll_observations_and_ledger(repo, t_done, &[item])
            .await
            .unwrap(),
        0
    );
}
