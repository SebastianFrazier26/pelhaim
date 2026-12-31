# pelhaim — agent notes

Rust workspace: a subway-style board that observes Claude Code and Codex sessions and, in launch mode, plans and runs them (one agent per plan step, each in its own git worktree). Spec: `docs/superpowers/specs/`. Plans: `docs/superpowers/plans/`.

## PATH

`cargo` is not on PATH in non-interactive shells on this machine. Start every shell with:

```sh
export PATH="$HOME/.cargo/bin:$PATH"
```

## Commands

- Build: `cargo build --workspace`
- Test: `cargo test --workspace`
- Run: `cargo run -p pelhaim -- observe` (also `doctor`, `decisions [--open]`, `--headless --dump-scene out.json`, `plan --project <slug> "goal"`, `launch --project <slug> [--tool codex] [--estimate 2h] "prompt"`; hidden `mcp-step`, which pelhaim spawns for Claude). A bare run, `observe`, `plan` and `launch` open the GPU window and never exit: never run them from a test or a script.
- Gate (must pass before every commit):

  ```sh
  cargo fmt --all --check && cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace
  ```

- GPU goldens (not in the gate's default features): `cargo test -p pelhaim-gpu --features gpu-goldens`
- Licences and advisories: `cargo deny check`
- App icon: `tools/icon/build.sh` (PNGs, iconset and `.icns` under `assets/icon/`); macOS app: `scripts/bundle-macos.sh [--install]` → `target/pelhaim.app`

## Layout

`crates/pelhaim-core` (pure engine, no IO) ← `pelhaim-store`, `pelhaim-adapters`, `pelhaim-board`, `pelhaim-remote`; `pelhaim-board` ← `pelhaim-gpu`; everything ← `crates/pelhaim` (the binary, with logic in `src/lib.rs` and a thin `main.rs`). `pelhaim-fakes` is test-only (a dev-dependency).

- `pelhaim-core`: the reducer (`Engine`), events, commands, snapshot, tag and milestone-marker parsing, the ETA correction factor, train numbers; M2's plans (`plan.rs`: validation, derived flags, layout chains), the orchestrator contract (`orch.rs`: `Job`, `OrchEvent`, `Signal`), and the engine's plan, launched-agent and definition-of-done logic (`engine/{plans,launched,done}.rs`); M3b's `review.rs` (review model, diff/numstat/log parsers, `observed_window`, `is_arrival`) and `engine/review.rs` (capture jobs and the worktree-removal gate); M3c's `redact.rs` (the secret rules, `redact_text`, `redact_review`, `RULES_VERSION`) and `conversation.rs` (the record envelope, `ConvRow` builders per CLI format, file names, the FNV-1a path hash, the retention planner, the checklist, and the train view's `ConvTarget` / `ConvStatus` / `LoadedConversation`). `testkit` (feature) has `plan4()`, `finish_station`, and M3b's `review_board()` and `sample_review()`.
- `pelhaim-store`: SQLite owner events and projections (schema 6: plans, stations, pushed heads, M3b's `station_reviews` with M3c's `masked` column, and M3c's `conversations` index, `conversation_sources` offsets and `conversation_forgotten` tombstones; none of these four is a projection, all survive `rebuild_projections`; migration is forward-only, with a backup first, and `mask_backup` masks the schema 5 backup); the `DECISION-LOG.md` writer and open-decision reader.
- `pelhaim-adapters`: read-only tailer, home watcher, `ObserveClaude` / `ObserveCodex` (with `with_sink`, and the checklist parsing), tested CLI versions; `conv.rs` (M3c's `RawLine` / `ConvSink`: a channel, so the adapters still write nothing); `launch/` builds the exact `claude` / `codex` argv, parses their JSON streams and completion signals, and owns the child processes (`TrainHandle`).
- `pelhaim-board`: palette, pixel font, layout, scene (display list + hits), input handling, a11y tree; M3a: `cmdpal` (command palette entries and pickers), compose mode and the reply log in `input`; M3b: `scene/review.rs` (the review modal, in `Prim::Text`), `scene/arrival.rs` (the arrival card), and the modal's keys, `clamp_review` and `sync_arrivals` in `input`; M3c: `train_view.rs` (the train view's state, keys, clicks and `clamp_train_view`), `scene/train_view.rs` (its panels, in `Prim::Text`), the palette's Saved conversations picker and the view's a11y dialog.
- `pelhaim-gpu`: wgpu renderer, winit app (`run_app`, `UiBackend` with M3b's `request_review` / `review` and M3c's `console_history` / `save_console` / `request_conversation` / `conversation` / `forget` / `saved_conversations`), offscreen render; `text.rs` draws `Prim::Text` with glyphon and the bundled JetBrains Mono (ligatures off).
- `pelhaim-remote`: the `RemoteApi` seam and compact snapshot.
- `crates/pelhaim/src`: `cli` (clap), `config`, `env`, `run` (wiring, `BoardMode`, headless dump, `decisions`), `doctor` (also launch flags, Codex resume keys, `gh auth`, project repos), `backend` (UI → engine), `engine_task` (`EngineHandle`, `JobRunner`), `store_worker`, `keep_awake`, `notify` (M3a: macOS notifications through `/usr/bin/osascript`, `[notify]`); M3b: `review` (the observed-commit lookup) and the backend's review cache (`ReviewSource`, `review_stamp`, 8 entries), `[review] max_diff`; M3c: `conversations/` (`writer`: the one thread that writes conversation files, with redaction, dedupe by saved offsets, the start-up repair, `Retry` catch-up and the live ring in `live`; `perms`: 0700/0600, symlink and agent-home checks, `O_NOFOLLOW` opens; `retention`; `read`: bounded tail reads, the reply log's history; `forget`: the CLI and `Selector`; `window`: the backend's conversation cache and saved list), `[conversations]` config, and the store worker's masking; M2: `orchestrator` (runs the engine's jobs), `policy` (`[approval]` → permission argv), `git` (worktrees, merges, refs, approved push and PR), `checks`, `prompts` (train and planner prompts, `PLAN_SCHEMA`), `plan_file` (plan ⇄ TOML), `terminal` (take-over and editor scripts), `mcp_step` (the `step_complete` / `request_push` MCP server), `train_env` (the push block every train runs under).
- `pelhaim-fakes`: `pelhaim-fake-cli`, a scripted stand-in for `claude`, `codex` and `gh` (`install(dir, names)` writes wrappers; scripts in `<dir>/scripts/`, logs `argv-*.log`, `stdin-*.log`, `events-*.log`; canned `--help` / `--version` / `doctor` replies in `<dir>/scripts/<name>/`). See its `src/main.rs`.

## Fixtures and tests

- Fixtures are synthetic, or scrubbed recordings of throwaway probe sessions (e.g. `crates/pelhaim-adapters/tests/fixtures/launch`, see `docs/spikes/2026-11-24-m2-cli-protocols.md`) — never real work sessions: `crates/pelhaim-adapters/tests/fixtures/{claude,codex}` and `crates/pelhaim/tests/fixtures/config`.
- The conversation store is tested against a tempdir `PELHAIM_DATA_DIR` with fake homes (`crates/pelhaim/tests/{conversations,forget_cli}.rs`); redaction tests use made-up keys of the right shape only, never a real or revoked one.
- Tests never touch the real `~/.claude`, `~/.codex`, `~/.config/pelhaim`, `~/.local/share/pelhaim` or `~/Developer/DECISION-LOG.md`: they copy fixtures into a tempdir and inject paths through an `Env` or a child's env (`HOME`, `CLAUDE_CONFIG_DIR`, `CODEX_HOME`, `PELHAIM_DATA_DIR`, `PELHAIM_CONFIG`, `PATH`).
- Tests never run a real `claude`, `codex`, `gh`, terminal or editor. Launch tests use `pelhaim-fakes`, tempdir repos with a bare `origin` beside them, git through a wrapper that pins `HOME`, `GIT_CONFIG_GLOBAL` and `GIT_CONFIG_NOSYSTEM`, and a recorder for the terminal (`crates/pelhaim/tests/{orchestrator,git_flow,m2_acceptance}.rs`). Put every CLI the code resolves by bare name (`git`, `gh`) into the injected `PATH`, and keep system directories out of it: the orchestrator resolves a bare name on the injected `PATH` only and fails the spawn if it is missing, but a rig that lists a system directory would still reach the real CLI.
- `pelhaim doctor` runs the CLIs it finds (`--version`, `--help`, `codex doctor`, `gh auth status`, read-only git): in tests and by hand, only with `env_clear` and a fake `PATH`.

## Rules

- Never copy anything from `~/Developer/pelhaim-reference` into this repo.
- Observe code never writes: adapters open session files with `File::open` only, and never write, rename, create or delete anything under `~/.claude` or `~/.codex`, or touch another process.
- Transcript text is saved only under `<data_dir>/conversations` (0700/0600), in review records in `pelhaim.db`, and in decision and alert records (`Decision.title` / `why`, the question text of alerts and answers, as design §6.5 allows; decisions are also written to `DECISION-LOG.md`). Conversations, reviews, and new decision, answer and alert text (in `pelhaim.db` and `DECISION-LOG.md`) are masked by `pelhaim_core::redact` unless `[conversations] redact = false`. None of it is logged, put in a notification, or sent off the Mac (not in the remote compact snapshot).
- No `unsafe` (workspace lint `unsafe_code = "deny"`).
- Never pass a dangerous permission flag (`--dangerously-skip-permissions`, `bypassPermissions`, `--dangerously-bypass-approvals-and-sandbox`, `danger-full-access`) and add no config key for one. Permission argv comes only from `policy`; `git push` and `gh pr create` run only from an answered GitApproval (`ApprovedPush`); pelhaim never runs `gh pr merge` and never commits to, merges into or pushes the base branch.
- Owner ruling 2026-12-21: nothing is pushed and no PR is opened unless the owner presses Approve. Every train is spawned with the environment from `train_env::prepare` (dead push URLs, no git credential helpers, invalid gh tokens, empty `GH_CONFIG_DIR`, a refusing `gh` first on `PATH`, no `SSH_AUTH_SOCK`); never launch a train without it. A train asks for a push only through `request_push`. This is a strong hurdle, not a sandbox: see the design doc §7.8.
- Add dependencies with `cargo add`; commit `Cargo.lock`.

## Comments and CHANGELOG

- Comments are load-bearing only: a why, a constraint, or a deliberately odd construct. No narration.
- Every user-visible change adds `- YYYY-MM-DD: …` under `## Unreleased` in `CHANGELOG.md`, in the same commit.
