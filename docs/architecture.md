# Architecture

High-level module map, runtime boundaries, and navigation guide for `coderabbit-steward` (`cr-steward`).

## System Overview

```mermaid
flowchart LR
  GitHub["GitHub Webhooks & REST Poll"] --> Ingest["src/ingest (webhook.rs + poll/)"]
  Ingest --> Parse["src/parse (check_run, comment, review)"]
  Parse --> Db["src/db (SQLite via sqlx + migrations/)"]
  Tick["1-minute Scheduler Tick (src/main.rs)"] --> Decide["src/scheduler.rs + src/budget.rs + src/coverage.rs"]
  Decide --> Db
  Decide --> Actuator["src/actuator (github.rs, revue.rs, ntfy.rs)"]
  UI["web/ (SvelteKit 5 Dashboard)"] --> Api["src/api.rs (HTTP API)"]
  CLI["cr-steward CLI (src/client.rs)"] --> Api
  Api --> Db
```

## Layout & Key Entry Points

| Path | Role | Key Entry Points |
|---|---|---|
| `src/main.rs` | Single binary (`cr-steward`) serving CLI subcommands, HTTP daemon, and 1-minute scheduler loop. | `src/main.rs`, `src/lib.rs`, `src/config.rs` |
| `src/scheduler.rs`, `src/budget.rs`, `src/coverage.rs`, `src/synthetic.rs`, `src/findings.rs` | Pure, I/O-free decision logic: scheduler actions, rolling budget ledger, file coverage planning, synthetic PR batching, and finding fingerprinting. | `src/scheduler.rs`, `src/budget.rs`, `src/coverage.rs`, `src/findings.rs` |
| `src/parse/` | Translates CodeRabbit check runs, comments, and reviews into typed outcomes (`Unrecognised` on unknown wording). | `src/parse/mod.rs`, `src/parse/check_run.rs`, `src/parse/comment.rs`, `src/parse/review.rs` |
| `src/ingest/` | Webhook handler and periodic ETag-backed GitHub poller converging onto the same observations and ledger updates. | `src/ingest/mod.rs`, `src/ingest/webhook.rs`, `src/ingest/poll/mod.rs`, `src/ingest/poll/coverage.rs` |
| `src/actuator/` | All outbound side effects: GitHub labels/comments/synthetic PRs, Revue notifications, and `ntfy` alerts. | `src/actuator/mod.rs`, `src/actuator/github.rs`, `src/actuator/revue.rs`, `src/actuator/ntfy.rs` |
| `src/db/` | SQLite persistence via `sqlx` (`types.rs`, `repos.rs`, `ledger.rs`, `queue.rs`, `findings.rs`) with forward-only `migrations/`. | `src/db/mod.rs`, `src/db/ledger.rs`, `src/db/queue.rs`, `src/db/findings.rs` |
| `src/api.rs`, `src/client.rs` | Bearer-authenticated HTTP API and matching CLI client (`repos`, `findings`, `triage`, `request`). | `src/api.rs`, `src/client.rs` |
| `web/` | Static SvelteKit 5 + `@kleinbem/web-config` dashboard served by the daemon. | `web/src/routes/+page.svelte`, `web/src/routes/findings/+page.svelte`, `web/src/lib/api.ts` |
| `nix/` | NixOS module and package derivation (`importNpmLock` from `web/package-lock.json`). | `nix/package.nix`, `nix/module.nix` |

## Runtime Boundaries & Invariants

1. **Pure decision core:** `src/scheduler.rs`, `src/budget.rs`, `src/coverage.rs`, `src/synthetic.rs`, and `src/findings.rs` perform zero I/O so every scheduling and rate-limit decision is deterministically testable.
2. **Fail-closed parsing:** Unknown CodeRabbit wording always parses as `Unrecognised` (confidence `unknown` + `ntfy` alert) and is added as a replay fixture under `tests/fixtures/cases/`.
3. **Observe-mode safety:** In `observe` mode the scheduler starts nothing new on GitHub; every mutating GitHub action flows through `src/scheduler.rs` and `src/actuator/`.
4. **Serialised ledger & coverage writes:** `Db` in `src/db/` serialises concurrent webhook/poll budget updates (`ledger_lock`), file coverage updates (`coverage_lock`), and per-delivery webhook locks (`acquire_delivery_lock`).
5. **Append-only SQLite migrations:** Files in `migrations/` are numbered in merge order and never edited after merge.

## Where to Look

- **SQLite tables, ledger commits, queue, or coverage persistence:** `src/db/` (`types.rs`, `repos.rs`, `ledger.rs`, `queue.rs`, `findings.rs`) and `migrations/`
- **Rate-limit math or scheduler dispatch decisions:** `src/budget.rs` and `src/scheduler.rs`
- **Webhook vs polling ingestion:** `src/ingest/webhook.rs` and `src/ingest/poll/` (`mod.rs`, `coverage.rs`)
- **CodeRabbit message parsing or replay fixtures:** `src/parse/` and `tests/fixtures/cases/`
- **HTTP endpoints or CLI client commands:** `src/api.rs` and `src/client.rs`
- **Dashboard UI:** `web/src/routes/` and `web/src/lib/api.ts`
