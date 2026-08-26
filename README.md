# zusage

Track **usage frequency and time distribution** of the CLI tools on your machines —
the ones installed via cargo, Homebrew and Go, plus anything you add manually —
and aggregate them **across machines**.

- **Zero-config retroactive**: parses your existing zsh / bash / fish histories
  the first time you run it.
- **Alias aware**: `alias` definitions in your rc files are read automatically,
  so `gs` counts toward `git` (and the target tool is tracked even when it is
  not in any bin directory); manual `zusage add name --alias-of target` overrides.
- **Accurate going forward**: optional zero-fork shell hook logs every command,
  and an optional background agent (launchd / systemd / cron) pulls history
  diffs continuously, so data is never lost even if you never open the tool.
- **History-diff snapshots**: zusage keeps cursors into every history file and
  permanently saves the new (diff) events into its own storage — shell history
  rotation no longer destroys your statistics.
- **Multi-machine**: every event carries a host id; copy an `events.log` from
  another machine and `zusage import` merges it. Per-host filtering everywhere.
- **Doctor**: checks your history configuration (timestamps, sizes,
  deduplication, `histappend`…) and can apply fixes.
- **TUI + plain text**: ratatui TUI with tables, sparklines and charts
  (timeline / hour-of-day / day-of-week), or scriptable `list`/`stats` output
  with ASCII charts.

## Installation

```sh
cargo install --path .
```

## Quick start

```sh
zusage           # TUI: tools are discovered automatically + per-tool charts
zusage scan      # same discovery + capture, as a one-shot with a summary
zusage doctor    # check your history configuration
```

For accurate, lossless tracking install the shell hook (recommended) and the
background agent:

```sh
zusage hook install    # per-command real-time capture (zsh: zero forks)
zusage agent install   # pull history diffs every 10 minutes via launchd/systemd/cron
```

## Data sources & correctness

| Source | What it captures | Timestamps |
|---|---|---|
| shell history (`~/.zsh_history`, `~/.bash_history`, fish) | retroactive, backfilled | if the shell stores them |
| hook inbox (`usage.log`) | every command, in real time | always |
| background agent | history diffs even when zusage is not opened | same as history |

Deduplication is watermark-based (per host + tool, highest merged timestamp)
plus an exact multiset of untimestamped commands, so full re-reads, truncation
recovery and repeated `import`s never double count. The agent + hook make the
tool robust to long periods without being opened.

## Storage

```
macOS:   ~/Library/Application Support/zusage/
Linux:   ~/.local/share/zusage/
├── tools.json             tool registry (discovered + manual + aliases)
├── stats.json             per-host aggregates: daily buckets, 24h/7d distributions
├── events.log             captured events (jsonl, host-tagged, auto-compacted)
└── local/                 local-only state (host id, history cursors) — never copied
```

`ZUSAGE_DATA_DIR`, `ZUSAGE_LOG`, `ZUSAGE_HOST_ID`, `ZUSAGE_HOSTNAME`,
`ZUSAGE_CARGO_BIN` / `ZUSAGE_BREW_BIN` / `ZUSAGE_GO_BIN` override locations.

## CLI

```
zusage                          TUI (table + charts)
zusage scan                     discovery + capture, one-shot with a summary
zusage capture [FILE] [--host X]  incremental capture; ingest a foreign history file
zusage list [--sort uses|name|last|source] [--host X] [--source cargo|brew|go|manual]
zusage stats <tool> [--days N] [--host X]
zusage add <name> [--path P] [--alias-of T]    # manual tools & aliases
zusage remove <name>
zusage import <events.log|stats.json>    merge data from another machine (idempotent)
zusage hook install|uninstall [--shell zsh|bash|fish]
zusage agent install|uninstall|status [--interval N]
zusage doctor [--apply]
```

### Cross-machine aggregation

```sh
# machine B (the agent has been capturing continuously)
scp B:~/.local/share/zusage/events.log .

# machine A
zusage import events.log     # now totals include B; filter with m / --host
```

## TUI keybindings

- List: `j/k` move · `Enter` detail · `s` sort · `f` source filter · `m` host filter · `r` rescan · `n` add · `d` remove · `h` help · `q` quit
- Detail: `Tab`/`1-4` tabs · `[`/`]` window · `j/k` scroll · `Esc` back

## %s

Hot paths are covered by two layers:

- `tests/perf.rs` — regression budgets at realistic scale (100k-line histories,
  tens of thousands of events, a TUI frame). Runs in `cargo test`.
- `benches/bench.rs` — precise criterion measurements: `cargo bench`.

Reference numbers (release build, Apple Silicon):

| workload | time |
|---|---|
| parse zsh / bash / fish / hook, 100k lines | 3–8 ms |
| match 100k commands (aliases + pipelines) | ~12 ms |
| aggregate 50k events | ~24 ms |
| idle capture (no changes, zero writes) | ~8 ms |
| TUI frame (120×40) | ~1.6 ms |

The shell hook stays under 50 µs per prompt (zsh: zero subprocess forks).
## Development

```sh
cargo fmt && cargo clippy --all-targets -- -D warnings
cargo test                        # unit + CLI integration tests
./scripts/check-coverage.sh       # enforces the 95% line-coverage gate
```

See `AGENTS.md` for the module map and conventions. CI runs fmt/clippy/tests on
Linux + macOS and gates coverage at ≥ 95%.

### Releasing a version

There is no release robot — releasing is a deliberate action after each commit:

```sh
./scripts/bump-version.sh   # semver bump (feat!→major/0.x-minor, feat→minor,
                            # else patch) + tag vX.Y.Z + push
```

Pushing a `v*` tag builds release binaries and publishes to crates.io.
