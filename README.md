# coderabbit-steward (`cr-steward`)

Budget tracker, scheduler, coverage map, and findings steward for CodeRabbit OSS across `kleinbem` and `kleinbem-dev`.

CodeRabbit's free plan reviews about one PR per hour per repo. The steward watches what CodeRabbit does, keeps a per-repo budget, and spends the free hours well:

- **Budget**: reads CodeRabbit's check runs, comments and reviews (webhooks, plus polling as a fallback) and works out when each repo is free again.
- **Queue**: a PR that was rate-limited is queued and gets its `cr-review` label re-applied once the budget is free.
- **Coverage**: tracks, per file, which blob CodeRabbit has reviewed and what changed since.
- **Proactive reviews**: on a quiet repo it opens a review-only draft PR for unreviewed files, collects the findings and closes the PR again.
- **Findings**: findings are deduplicated, triaged (`new`, `real`, `false`, `fixed`, `needs-martin`) and mirrored into one `CodeRabbit findings` issue per repo.

## Run it

```bash
nix build            # ./result/bin/cr-steward, dashboard included
nix develop          # or: cargo, node and just for working on it

./result/bin/cr-steward daemon --listen 127.0.0.1:8484 --database-url 'sqlite://steward.db?mode=rwc'
```

Then, in a second terminal:

```bash
./result/bin/cr-steward free kleinbem/nix-config   # exit 0 = free, 1 = rate-limited, 2 = error
```

Without GitHub credentials the daemon serves the API and dashboard but polls nothing. Give it a GitHub App (`GITHUB_APP_ID` + `GITHUB_APP_PRIVATE_KEY_FILE`) or a token (`GITHUB_TOKEN`) to fill the budget and coverage. Until a GitHub observation is recorded, `free` reports the default budget with `confidence: inferred`.

### Modes

| Mode | What it does on GitHub |
|---|---|
| `observe` (default) | Starts nothing. It still records observations, budget and coverage, and finishes review PRs it opened in another mode. |
| `on-demand` | Re-applies `cr-review` on queued PRs, and runs explicitly requested full-repo reviews. |
| `full` | Also opens proactive review PRs on quiet repos. |

`CR_STEWARD_MODE` sets the mode at start; the dashboard's settings page can change it while running.

### Daemon settings

Every setting is a flag and an environment variable (`cr-steward daemon --help`). Secrets belong in the environment or in files, not on the command line.

| Variable | Purpose |
|---|---|
| `CR_STEWARD_LISTEN`, `DATABASE_URL`, `CR_STEWARD_WEB_DIR` | Listen address, SQLite URL, dashboard directory. |
| `CR_STEWARD_OWNERS` | Accounts whose public repos are tracked (comma-separated). |
| `GITHUB_APP_ID`, `GITHUB_APP_PRIVATE_KEY_FILE` | GitHub App used to read repos and to write check runs, branches and issues. |
| `CR_STEWARD_USER_TOKEN` | A person's token for labels and review PRs: CodeRabbit ignores label events from Apps. |
| `GITHUB_WEBHOOK_SECRET` | Enables `POST /webhook` (HMAC-SHA256 verified). Without it the daemon only polls. |
| `CR_STEWARD_API_TOKEN` or `CR_STEWARD_API_TOKEN_FILE` | Bearer token required on `/api`. Unset means the API is open: only for loopback. |
| `CR_STEWARD_TRUST_AUTHENTIK_HEADER` | Also accept `X-Authentik-Username` from a forward-auth proxy. Only when nothing else can reach the port. |
| `CR_STEWARD_NTFY_URL`, `CR_STEWARD_NTFY_TOKEN` | ntfy topic for alerts (critical findings, stuck triggers, unrecognised CodeRabbit messages). |
| `CR_STEWARD_REVUE_URL`, `CR_STEWARD_REVUE_TOKEN` | [revue](https://github.com/kleinbem-dev/revue) instance asked for an advisory review when a PR waits long or merges unreviewed. |

## CLI

The other subcommands talk to a running daemon. `CR_STEWARD_URL` names it and `CR_STEWARD_API_TOKEN_FILE` (or `CR_STEWARD_API_TOKEN`) holds the token.

```bash
cr-steward free <owner/repo>                       # is there budget right now?
cr-steward request <owner/repo> <pr>               # queue a PR for review
cr-steward request <owner/repo> --full             # queue a review of the whole repo
cr-steward request <owner/repo> --paths a.rs,b.rs  # queue a review of these files
cr-steward queue [--repo <owner/repo>]
cr-steward coverage <owner/repo>
cr-steward findings [--repo <owner/repo>] [--status real] [--json]
cr-steward triage <id> <status>                    # new, real, false, fixed, needs-martin
cr-steward repos [--shepherd] [--proactive] [--with-findings real] [--json]
```

`repos` prints one `owner/name` per line, for scripts: `--shepherd` and `--proactive` keep the repos with that toggle on, `--with-findings <status>` those with at least one such finding.

## API

`/health`, `/metrics` and `/webhook` are open (the webhook checks its signature). Everything under `/api/v1` needs `Authorization: Bearer <token>` when a token is set.

| Endpoint | |
|---|---|
| `GET /api/v1/budget`, `GET /api/v1/budget/{owner}/{repo}` | Budget for all repos (with queue, coverage and findings totals) or one. |
| `GET /api/v1/repos` | Tracked repos with their toggles and open-finding counts. Cheap; use it to pick repos. |
| `GET /api/v1/repo/{owner}/{repo}`, `PATCH /api/v1/repo/{owner}/{repo}` | Detail view; `PATCH` sets `proactive_enabled` and `shepherd_enabled`. |
| `POST /api/v1/reviews` | Queue a review: `{"repo", "pr"}`, `{"repo", "paths"}` or `{"repo", "full": true}`. |
| `GET /api/v1/queue`, `DELETE /api/v1/queue/{id}`, `DELETE /api/v1/repo/{owner}/{repo}/queue` | Read and clear the queue. |
| `GET /api/v1/coverage/{owner}/{repo}`, `POST /api/v1/coverage/{owner}/{repo}/revue` | Coverage summary; revue reports what it reviewed. |
| `GET /api/v1/findings?repo=&status=`, `PATCH /api/v1/findings/{id}` | List findings; set a status. |
| `GET /api/v1/settings`, `PATCH /api/v1/settings` | Mode, daily caps, quiet minutes. |

## NixOS

The flake has `packages.default`, `overlays.default` and `nixosModules.default` (`services.coderabbit-steward`).

## Development

```bash
cd web && npm ci   # once per fresh checkout, before web-check / web-build
just check         # clippy, Rust tests, svelte-check
just test
just web-build
```
