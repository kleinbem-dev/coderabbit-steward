# coderabbit-steward

Public repo (`kleinbem-dev/coderabbit-steward`): one Rust binary, `cr-steward`, that is both the
daemon and its CLI client, plus a static SvelteKit dashboard. The README lists what it does, the
settings and the API; update it with every user-visible change.

| Path | What lives here |
|---|---|
| `src/main.rs` | CLI, daemon start-up and the one-minute scheduler tick that acts on GitHub. |
| `src/scheduler.rs`, `src/budget.rs`, `src/coverage.rs`, `src/synthetic.rs`, `src/findings.rs` | Pure decision logic. No I/O, so it is tested with plain values. |
| `src/parse/` | CodeRabbit's check runs, comments and reviews, parsed into outcomes. |
| `src/ingest/` | `webhook.rs` and `poll.rs`: two paths to the same observations. |
| `src/actuator/` | Everything that writes: GitHub, ntfy, revue. |
| `src/api.rs`, `src/client.rs` | HTTP API and the client the CLI subcommands use. |
| `src/db/`, `migrations/` | SQLite through sqlx (`types.rs`, `repos.rs`, `ledger.rs`, `queue.rs`, `findings.rs`). |
| `docs/` | Architecture map, runtime boundaries, and navigation guide (`docs/architecture.md`). |
| `web/` | Dashboard (Svelte 5, `@kleinbem/web-config`), served by the daemon from `share/`. |
| `nix/` | `package.nix` and the NixOS module. The fleet's container is in `nix-presets`. |
| `tests/fixtures/cases/` | Recorded GitHub payloads replayed by `cases_replay.rs`. |

- CodeRabbit's wording changes. A message the parsers don't know must come out as
  `Unrecognised` (budget confidence `unknown`, an ntfy alert), never as a guess. New wording
  gets a fixture case.
- Migrations are numbered in merge order. Before pushing, check that `main` hasn't taken your
  number: two files with one version fail every test with a `_sqlx_migrations` UNIQUE error.
  Never edit a merged migration.
- In `observe` mode the scheduler starts nothing on GitHub; it only finishes review PRs it
  opened earlier. Anything new that acts goes through `scheduler::decide` and respects the mode.
- The dashboard's npm sources come from `web/package-lock.json` through `importNpmLock`, so a
  dependency bump needs no hash. A git dependency must stay a public GitHub repo: `nix/package.nix`
  fetches it over https at evaluation time.
- Before a PR: `just check` and `nix flake check`. CI's `check` job runs both, plus
  `cargo-machete`.
- The nightly workers that use this API (`steward-findings`, `pr-shepherd`) live in nix-config
  under `hosts/nixos-nvme/`; the agent side is the `steward-findings` skill in `kleinbem/skills`.
