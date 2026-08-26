# zusage Agent Guide

zusage tracks usage frequency / time distribution of CLI tools (cargo/brew/go/manual),
captures events from shell histories + an optional real-time shell hook, and
aggregates across machines.

## Essential Commands

- **Build**: `cargo build`
- **Run**: `cargo run` (TUI), or `cargo run -- <subcommand>`
- **Test**: `cargo test` — unit tests live in per-module `#[cfg(test)]` blocks;
  end-to-end CLI tests live in `tests/cli.rs` (assert_cmd against temp homes).
- **Coverage**: `cargo llvm-cov --workspace --lib --bins --tests`; the CI gate is
  `./scripts/check-coverage.sh` (threshold 95%, enforced by `.github/workflows/ci.yml`).
- **Perf**: `tests/perf.rs` holds regression budgets (run with `cargo test`);
  `cargo bench` runs precise criterion benchmarks in `benches/bench.rs`.
- **Releasing**: no release bot — run `scripts/bump-version.sh` manually after
  each commit; it bumps semver, tags `vX.Y.Z` and pushes. Tag pushes build the
  release binaries (`.github/workflows/release.yml`).
- **Lint**: `cargo clippy --workspace --all-targets -- -D warnings`
- **Format**: `cargo fmt` (checked in CI).

## Project Structure

- `src/main.rs` — entry point, CLI dispatch, TUI runner (terminal setup/teardown
  lives here so the rest is testable), plain-text subcommand output.
- `src/cli.rs` — clap definitions.
- `src/store.rs` — data model (`Tool`, `Source`, `Event`, `ToolStats`, `StatsDb`,
  `CaptureState`, `LocalState`) and persistence: atomic JSON writes, events
  jsonl log + compaction, config-dir detection with env overrides.
- `src/tool.rs` — discovery (cargo/brew/go bin dirs), registry merge rules
  (manual tools and aliases are never overwritten), alias discovery from rc
  files (`parse_sh_aliases`/`parse_fish_aliases`/`sync_aliases`/
  `resolve_alias_chains`), `which`.
- `src/history.rs` — pure parsers for zsh (EXTENDED_HISTORY + continuations),
  bash (HISTTIMEFORMAT), fish (YAML-ish), hook inbox; incremental-capture
  planning (`Plan::{Skip,Diff,Full}` from size/mtime cursors).
- `src/capture.rs` — the capture pipeline: reads histories + hook inbox with
  offset cursors (diff-only, partial-line safe), backfills pre-hook history,
  applies events, persists stats/events/cursors; foreign history ingestion and
  cross-machine `import` (events.log jsonl or stats.json max-merge).
- `src/stats.rs` — aggregation: daily/hour/weekday buckets, raw (untimestamped)
  counts + command multiset, watermark dedup with per-batch snapshot, per-host
  merge/series helpers, `merge_max` idempotent snapshot import.
- `src/hook.rs` — zero-fork zsh / bash / fish hook snippets (raw-string
  templates with `{{LOG}}` placeholder), rc-file block install/uninstall.
- `src/agent.rs` — launchd plist / systemd units / cron fallback generation and
  install/uninstall (HOME-redirected for tests).
- `src/doctor.rs` — history-config health checks (zsh/bash/fish), data-source
  status, `--apply` fix appending.
- `src/chart.rs` — ASCII bar chart + sparkline rendering (CLI + TUI shared).
- `src/ui.rs` — ratatui `App`: list view (table + 7-day sparkline), detail view
  (4 tabs: timeline/hourly/weekday/recent), modals; fully tested via
  `TestBackend` (no terminal needed).
- `src/util.rs` — command-line tokenization (runners, flags, env assignments,
  backslash escapes, pipeline segments), tool matching, host-id computation.

## Code Patterns

### Capture pipeline (the core loop)
`capture::capture_local(paths, force)`:
1. Load `tools.json`, `stats.json`, `history_state.json`, `local/state.json`.
2. Read the hook inbox and each history file via `read_by_plan` (Skip/Diff/Full
   from the stored cursor; only complete lines are consumed).
3. History entries are backfilled only when older than `hook_installed_ts`.
4. `stats::apply_events` matches tools (pipeline-aware) and merges into the
   per-host `StatsDb`; watermark/raw_cmds dedup prevents double counting.
5. Appends events to `events.log`, persists state, compacts logs when large.

### Dedup contract
- Timestamped events: skipped when `ts <=` the per-(host, tool) watermark
  **snapshot taken at the start of the batch** (so same-second events within a
  batch all count, while re-importing the same batch is idempotent).
- Untimestamped events: deduped via the per-tool `raw_cmds` multiset.
- Cross-machine: host ids are embedded in every event and stats are keyed by
  host; importing the same file repeatedly adds nothing.

### Testability conventions
- All parsers take `&str`/`&[u8]` and are pure; all IO takes explicit paths.
- `App::new(paths, force)` + `handle_key(KeyEvent)` + `render(Frame)` are
  tested with `TestBackend` (see `render()` helper in ui tests).
- Integration tests redirect `HOME`, `ZUSAGE_DATA_DIR`, `ZUSAGE_HOST_ID`,
  `ZUSAGE_HOSTNAME` and the `ZUSAGE_*_BIN` discovery overrides so no real
  user data is ever touched.
- Env overrides double as test seams: `ZUSAGE_LOG`, `ZUSAGE_CARGO_BIN`,
  `ZUSAGE_BREW_BIN`, `ZUSAGE_GO_BIN`, `ZUSAGE_HOST_ID`, `ZUSAGE_HOSTNAME`.

## Conventions

- Naming: standard Rust conventions; modules are small and single-purpose.
- Errors: `anyhow::Result` with `.with_context` on IO paths (CI runs
  `-D warnings`, so keep clippy clean).
- Chrono: bucket timestamps with `Local`; import `Timelike` for `hour()` and
  `TimeZone` for `timestamp_opt` (both are traits, not inherent methods).
- ratatui 0.29 gotchas: `Block::bordered()` is an associated function (not a
  builder method), `Marker` lives in `ratatui::symbols`, `Dataset` is built via
  `Dataset::default().data(&...)`, `Table::new(rows, widths)`.

## Gotchas

- `tempfile::TempDir` deletes on drop: keep the binding alive in tests
  (`let (_t, paths) = ...`, never `let (_, paths) = ...`).
- `cargo test` sets `CARGO_HOME` and `go env GOPATH` may hit the real `go`
  binary — tests that assert discovery fallbacks must clear/override those
  env vars.
- `cargo clippy --fix` can rewrite `or_insert_with(ToolStats::new)` to
  `or_default()`; `ToolStats` therefore implements `Default` manually to keep
  the 24/7 bucket arrays.
- The hook inbox and history files are appended to with O_APPEND semantics, so
  truncation/compaction by the agent is safe.

## Configuration

No config file: behavior is compiled in; per-tool state lives in
`tools.json`; env vars override paths and host identity. `zusage doctor`
reports and optionally applies shell-history settings.
