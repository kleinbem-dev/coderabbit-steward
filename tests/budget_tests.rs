use coderabbit_steward::budget::{BudgetLedger, Confidence};
use coderabbit_steward::parse::check_run::{CheckRunOutcome, parse_check_run};
use coderabbit_steward::parse::comment::BotMessage;
use jiff::{SignedDuration, Timestamp};

fn ts(s: &str) -> Timestamp {
    s.parse().expect("valid timestamp")
}

#[test]
fn spend_and_refill_with_fake_clock() {
    let mut ledger = BudgetLedger::default();
    let t0 = ts("2026-11-22T10:00:00Z");

    assert!(ledger.snapshot(t0).free);
    assert_eq!(ledger.snapshot(t0).remaining, 1);

    // Spend at t0
    ledger.apply_check_run(
        &CheckRunOutcome::Reviewed {
            started_at: t0,
            completed_at: Some(t0 + SignedDuration::from_mins(2)),
        },
        Some(1),
        Some(100),
        "kleinbem",
        "pr_opened_labelled",
    );

    let t_mid = t0 + SignedDuration::from_mins(30);
    let snap_mid = ledger.snapshot(t_mid);
    assert!(!snap_mid.free);
    assert_eq!(snap_mid.remaining, 0);
    assert_eq!(
        snap_mid.next_free_at,
        Some(t0 + SignedDuration::from_mins(60))
    );

    let t_refilled = t0 + SignedDuration::from_mins(61);
    let snap_after = ledger.snapshot(t_refilled);
    assert!(snap_after.free);
    assert_eq!(snap_after.remaining, 1);
}

#[test]
fn limit_learned_from_footer_and_slower_refill() {
    let mut ledger = BudgetLedger::default();
    let t0 = ts("2026-11-22T10:00:00Z");

    ledger.apply_check_run(
        &CheckRunOutcome::Reviewed {
            started_at: t0,
            completed_at: None,
        },
        Some(1),
        Some(1),
        "kleinbem",
        "pr",
    );
    // Footer reports limit 2, 1 remaining
    ledger.apply_bot_message(&BotMessage::ReviewSummary {
        at: t0 + SignedDuration::from_mins(2),
        actionable_comments: Some(1),
        files_processed: Some(1),
        limit: Some(2),
        remaining_after: Some(1),
        no_actionable: false,
    });
    let snap = ledger.snapshot(t0 + SignedDuration::from_mins(3));
    assert_eq!(snap.limit, 2);
    assert_eq!(snap.remaining, 1);
    assert!(snap.free);

    // Fair use slows refill: rate limit at +10m says available in 80m -> 90m total refill
    ledger.apply_bot_message(&BotMessage::RateLimited {
        at: t0 + SignedDuration::from_mins(10),
        minutes_until_free: 80,
    });
    let snap2 = ledger.snapshot(t0 + SignedDuration::from_mins(11));
    assert_eq!(snap2.refill_minutes, 90);
    assert!(!snap2.free);
}

#[test]
fn cross_repo_cooldown_when_rate_limited_without_local_spend() {
    let mut ledger = BudgetLedger::default();
    let t0 = ts("2026-11-22T10:00:00Z");

    ledger.apply_bot_message(&BotMessage::RateLimited {
        at: t0,
        minutes_until_free: 40,
    });
    let snap = ledger.snapshot(t0 + SignedDuration::from_mins(1));
    assert!(!snap.free);
    assert_eq!(
        snap.fleet_cooldown_until,
        Some(t0 + SignedDuration::from_mins(40))
    );
}

#[test]
fn provisional_spend_expires_if_never_confirmed() {
    let mut ledger = BudgetLedger::default();
    let t0 = ts("2026-11-22T10:00:00Z");

    ledger.apply_check_run(
        &CheckRunOutcome::InProgress { started_at: t0 },
        Some(1),
        Some(55),
        "kleinbem",
        "pr",
    );
    assert!(!ledger.snapshot(t0 + SignedDuration::from_mins(5)).free);
    // After 16 minutes without confirmation, provisional spend drops
    assert!(ledger.snapshot(t0 + SignedDuration::from_mins(16)).free);
}

#[test]
fn observed_confidence_becomes_inferred_after_60_minutes() {
    let mut ledger = BudgetLedger::default();
    let t0 = ts("2026-11-22T10:00:00Z");

    ledger.apply_bot_message(&BotMessage::ProbeAvailableNow { at: t0 });
    assert_eq!(
        ledger
            .snapshot(t0 + SignedDuration::from_mins(10))
            .confidence,
        Confidence::Observed
    );
    assert_eq!(
        ledger
            .snapshot(t0 + SignedDuration::from_mins(61))
            .confidence,
        Confidence::Inferred
    );
}

#[test]
fn rate_limited_run_ignores_later_provisional_spends() {
    let mut ledger = BudgetLedger::default();
    let t0 = ts("2026-11-22T10:00:00Z");
    let t_later = t0 + SignedDuration::from_mins(5);

    ledger.apply_check_run(
        &CheckRunOutcome::InProgress {
            started_at: t_later,
        },
        Some(2),
        Some(200),
        "kleinbem",
        "pr-webhook",
    );
    ledger.apply_check_run(
        &CheckRunOutcome::RateLimited {
            started_at: t0,
            completed_at: Some(t0 + SignedDuration::from_secs(5)),
        },
        Some(1),
        Some(100),
        "kleinbem",
        "pr-webhook",
    );

    assert!(ledger.fleet_cooldown_until.is_some());
    assert!(!ledger.snapshot(t0 + SignedDuration::from_mins(25)).free);
}

#[test]
fn stale_probe_available_cannot_clear_newer_rate_limit() {
    let mut ledger = BudgetLedger::default();
    let t_old = ts("2026-11-22T10:00:00Z");
    let t_new = ts("2026-11-22T10:05:00Z");

    ledger.apply_bot_message(&BotMessage::RateLimited {
        at: t_new,
        minutes_until_free: 30,
    });
    assert!(!ledger.snapshot(t_new + SignedDuration::from_mins(1)).free);

    // Out-of-order older probe must not clear the newer rate limit.
    ledger.apply_bot_message(&BotMessage::ProbeAvailableNow { at: t_old });
    assert!(!ledger.snapshot(t_new + SignedDuration::from_mins(1)).free);

    // A genuinely newer probe clears it.
    ledger.apply_bot_message(&BotMessage::ProbeAvailableNow {
        at: t_new + SignedDuration::from_mins(2),
    });
    assert!(ledger.snapshot(t_new + SignedDuration::from_mins(3)).free);
}

#[test]
fn expired_deadline_is_replaced_by_zero_remaining_footer() {
    let mut ledger = BudgetLedger::default();
    let t0 = ts("2026-11-22T10:00:00Z");
    let t1 = ts("2026-11-22T10:01:00Z");

    ledger.next_free_at = Some(t0);
    ledger.apply_bot_message(&BotMessage::ReviewSummary {
        at: t1,
        limit: Some(1),
        remaining_after: Some(0),
        actionable_comments: Some(0),
        files_processed: Some(1),
        no_actionable: true,
    });

    let snap = ledger.snapshot(t1);
    assert!(!snap.free);
    assert!(snap.next_free_at.is_some_and(|t| t > t1));
}

#[test]
fn provisional_spend_estimates_15_minute_next_free() {
    let mut ledger = BudgetLedger::default();
    let t0 = ts("2026-11-22T10:00:00Z");

    ledger.apply_check_run(
        &CheckRunOutcome::InProgress { started_at: t0 },
        Some(1),
        Some(101),
        "kleinbem",
        "pr-webhook",
    );

    let snap = ledger.snapshot(t0 + SignedDuration::from_mins(1));
    assert!(!snap.free);
    assert_eq!(snap.next_free_at, Some(t0 + SignedDuration::from_mins(15)));
}

#[test]
fn check_run_rate_limit_and_zero_footer_advance_ordering_watermark() {
    let mut ledger = BudgetLedger::default();
    let t_rl = ts("2026-11-22T10:05:00Z");
    let t_stale_probe = ts("2026-11-22T10:02:00Z");

    // Rate-limited check run at 10:05 sets fleet_cooldown_until and advances throttle_observed_at.
    ledger.apply_check_run(
        &CheckRunOutcome::RateLimited {
            started_at: t_rl,
            completed_at: Some(t_rl + SignedDuration::from_secs(5)),
        },
        Some(1),
        Some(100),
        "kleinbem",
        "pr-webhook",
    );
    // Delayed probe stamped 10:02 must not clear the 10:05 check-run cooldown.
    ledger.apply_bot_message(&BotMessage::ProbeAvailableNow { at: t_stale_probe });
    assert!(!ledger.snapshot(t_rl + SignedDuration::from_mins(1)).free);

    // Genuinely newer probe clears it.
    let t_fresh_probe = ts("2026-11-22T10:06:00Z");
    ledger.apply_bot_message(&BotMessage::ProbeAvailableNow { at: t_fresh_probe });
    assert!(ledger.snapshot(t_fresh_probe).free);

    // Rate limit at 10:10 sets 11:10 deadline; zero-remaining footer at 10:25 keeps 11:10
    // AND advances throttle_observed_at so a delayed probe from 10:15 cannot clear it.
    let t_rl2 = ts("2026-11-22T10:10:00Z");
    ledger.apply_bot_message(&BotMessage::RateLimited {
        at: t_rl2,
        minutes_until_free: 60,
    });
    let t_footer = ts("2026-11-22T10:25:00Z");
    ledger.apply_bot_message(&BotMessage::ReviewSummary {
        at: t_footer,
        limit: Some(1),
        remaining_after: Some(0),
        actionable_comments: Some(0),
        files_processed: Some(1),
        no_actionable: true,
    });
    assert_eq!(
        ledger.next_free_at,
        Some(t_rl2 + SignedDuration::from_mins(60))
    );
    ledger.apply_bot_message(&BotMessage::ProbeAvailableNow {
        at: ts("2026-11-22T10:15:00Z"),
    });
    assert!(
        !ledger
            .snapshot(t_footer + SignedDuration::from_mins(1))
            .free
    );
}

#[test]
fn zero_remaining_footer_falls_back_to_footer_timestamp_when_prior_spend_expired() {
    let mut ledger = BudgetLedger::default();
    let t_spend = ts("2026-11-22T09:00:00Z");
    let t_expired = ts("2026-11-22T10:00:00Z");
    let t_footer = ts("2026-11-22T10:01:00Z");

    ledger.apply_check_run(
        &CheckRunOutcome::Reviewed {
            started_at: t_spend,
            completed_at: Some(t_spend + SignedDuration::from_mins(1)),
        },
        Some(1),
        Some(10),
        "kleinbem",
        "pr-webhook",
    );
    ledger.next_free_at = Some(t_expired);

    ledger.apply_bot_message(&BotMessage::ReviewSummary {
        at: t_footer,
        limit: Some(1),
        remaining_after: Some(0),
        actionable_comments: Some(0),
        files_processed: Some(1),
        no_actionable: true,
    });

    let snap = ledger.snapshot(t_footer);
    assert!(!snap.free);
    assert_eq!(
        snap.next_free_at,
        Some(t_footer + SignedDuration::from_mins(60))
    );
}

#[test]
fn check_run_rate_limit_does_not_suppress_accompanying_comment_deadline() {
    let mut ledger = BudgetLedger::default();
    let t_spend = ts("2026-11-22T09:05:00Z");
    let t_rl_start = ts("2026-11-22T10:00:00Z");
    let t_rl_comment = ts("2026-11-22T10:00:01Z");
    let t_rl_done = ts("2026-11-22T10:00:05Z");

    ledger.apply_check_run(
        &CheckRunOutcome::Reviewed {
            started_at: t_spend,
            completed_at: Some(t_spend + SignedDuration::from_mins(1)),
        },
        Some(1),
        Some(10),
        "kleinbem",
        "pr",
    );
    // Polling applies check runs before comments: completed_at (10:00:05) > comment (10:00:01).
    ledger.apply_check_run(
        &CheckRunOutcome::RateLimited {
            started_at: t_rl_start,
            completed_at: Some(t_rl_done),
        },
        Some(2),
        Some(20),
        "kleinbem",
        "pr",
    );
    ledger.apply_bot_message(&BotMessage::RateLimited {
        at: t_rl_comment,
        minutes_until_free: 60,
    });

    // At 10:06 the 09:05 spend has expired, but the explicit retry deadline (11:00:01) remains.
    let snap = ledger.snapshot(ts("2026-11-22T10:06:00Z"));
    assert!(!snap.free);
    assert_eq!(
        snap.next_free_at,
        Some(t_rl_comment + SignedDuration::from_mins(60))
    );
}

#[test]
fn newer_positive_summary_clears_inferred_zero_budget_deadline() {
    let mut ledger = BudgetLedger::default();
    let t_zero = ts("2026-11-22T10:00:00Z");
    let t_pos = ts("2026-11-22T10:30:00Z");

    ledger.apply_bot_message(&BotMessage::ReviewSummary {
        at: t_zero,
        limit: Some(1),
        remaining_after: Some(0),
        actionable_comments: Some(0),
        files_processed: Some(1),
        no_actionable: true,
    });
    assert!(!ledger.snapshot(t_zero + SignedDuration::from_mins(1)).free);

    ledger.apply_bot_message(&BotMessage::ReviewSummary {
        at: t_pos,
        limit: Some(2),
        remaining_after: Some(1),
        actionable_comments: Some(1),
        files_processed: Some(1),
        no_actionable: false,
    });
    let snap = ledger.snapshot(t_pos + SignedDuration::from_mins(1));
    assert!(snap.free);
    assert_eq!(snap.remaining, 2);
}

#[test]
fn expired_provisional_deadline_does_not_hide_later_confirmed_deadline() {
    let mut ledger = BudgetLedger::default();
    let t_prov = ts("2026-11-22T10:00:00Z");
    let t_conf = ts("2026-11-22T10:05:00Z");
    let now = ts("2026-11-22T10:15:00Z");

    ledger.apply_check_run(
        &CheckRunOutcome::InProgress { started_at: t_prov },
        Some(1),
        Some(1),
        "kleinbem",
        "pr",
    );
    ledger.apply_check_run(
        &CheckRunOutcome::Reviewed {
            started_at: t_conf,
            completed_at: None,
        },
        Some(2),
        Some(2),
        "kleinbem",
        "pr",
    );

    let snap = ledger.snapshot(now);
    assert!(!snap.free);
    assert_eq!(snap.next_free_at, Some(t_conf + SignedDuration::from_mins(60)));
}

#[test]
fn check_run_rejects_foreign_app_and_preserves_queued_without_started_at() {
    let spoofed = r#"{
        "name": "CodeRabbit",
        "status": "completed",
        "conclusion": "success",
        "started_at": "2026-11-22T12:00:00Z",
        "output": { "title": "Finished" },
        "app": { "slug": "other-ci-app" }
    }"#;
    assert!(parse_check_run(spoofed).is_none());

    let queued = r#"{
        "name": "CodeRabbit",
        "status": "queued",
        "conclusion": null,
        "started_at": null,
        "output": { "title": "" },
        "app": { "slug": "coderabbitai" }
    }"#;
    assert_eq!(parse_check_run(queued), Some(CheckRunOutcome::Queued));
}
