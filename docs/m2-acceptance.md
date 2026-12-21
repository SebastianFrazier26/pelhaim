# M2 acceptance run (owner checklist)

This is the first live run of launch mode with the real `claude`, `codex` and `gh`: spec §13's "done when" for M2, step by step. Write your results in the hand-off report, not in this repo.

**Read this first.**

- **No real `claude`, `codex` or `gh` has been run by this build's tests.** Every launch test drives a scripted fake (`pelhaim-fakes`), a temp git repository and a bare local `origin`. The only real runs were the Task 1 spike on 2026-11-24 (`claude` 2.1.332, `codex` 0.158.0, in a throwaway repo). This checklist is where the real tools meet the code for the first time. The list of what has never been checked is at the end.
- **Use a throwaway repository, not a real project.** Agents will commit to branches in it, and approving a pull request pushes those branches and opens pull requests on GitHub. Create a new scratch repository on GitHub for this run.
- **The first run of this build migrates the database to schema 3.** After that, an older pelhaim (schema 2), such as the app you installed earlier, refuses to open it with "the store has schema version 3, newer than this pelhaim (2)". Step 0 keeps the trial in its own data directory so your real database is untouched.
- **Launch mode is on by default.** With this build, a bare `pelhaim` opens the board **and starts the orchestrator** (so it can run planners and agents). `pelhaim observe` never starts it, whatever the config says. The installed app opens `pelhaim observe`.
- **Accepted risk.** Launched Claude agents run in auto mode, which does not ask before network reads or writes outside their worktree. `network = "ask"` and `outside_worktree = "ask"` are not enforced for Claude (owner decision 2026-11-24, spec §10.1 R17). `git push` and `gh pr …` stay hard-denied to the agents.

## 0. Before

Quit any running pelhaim you started from this build. The installed app (`pelhaim observe`) can keep running: the trial uses its own data directory and config.

```sh
export PATH="$HOME/.cargo/bin:$PATH"
cd ~/Developer/pelhaim-m2
cargo build --release -p pelhaim
export PELHAIM_DATA_DIR=~/pelhaim-trial-data      # a new, empty directory: the real database stays at schema 2
export PELHAIM_CONFIG=~/pelhaim-trial-data/config.toml
mkdir -p "$PELHAIM_DATA_DIR"
```

Keep both variables set in every terminal you use for this run. If you ever run this build without them, it migrates your real `~/.local/share/pelhaim/pelhaim.db`; back it up first (`pelhaim.db`, `pelhaim.db-wal` and `pelhaim.db-shm`, with pelhaim closed) if you want to be able to go back.

Create the scratch repository on GitHub with a README on `main`, clone it, and give it something to check. For example a tiny Python package with `python3 -m unittest` as its check, or any project whose test command runs in a few seconds. Then write the trial config:

```toml
# $PELHAIM_CONFIG
mode = ["observe", "launch"]

[[project]]
slug = "trial"
name = "Trial"
path = "~/pelhaim-trial"            # your clone
base_branch = "main"
check = ["python3", "-m", "unittest"]   # your project's quick test command

[decision_log]
path = "~/pelhaim-trial-data/DECISION-LOG.md"
```

Create that decision log. In launch mode pelhaim writes every decision it records (plan approval, answered question, sign-off, pull-request approval) into it at once, without a click (see open question 21), which is why the trial uses its own:

```sh
printf '# Decision log\n\n## Trial\n\n### Decided\n\n---\n\n## Standing rules\n' > ~/pelhaim-trial-data/DECISION-LOG.md
```

Record what the repository looks like before the run:

```sh
git -C ~/pelhaim-trial rev-parse main origin/main     # note both hashes
git -C ~/pelhaim-trial ls-remote origin               # only main (and HEAD)
```

## 1. Doctor

```sh
./target/release/pelhaim doctor
```

Look for:

- [ ] `claude: <version> (tested 2.1.332)` and `codex: <version> (tested 0.162.1)`.
- [ ] `claude launch flags: ok`, `codex exec launch flags: ok`, `codex exec resume launch flags: ok`. A line `missing flag --x in claude --help (launch will fail)` means your CLI no longer lists a flag pelhaim passes: stop and report it; launches would fail.
- [ ] `codex resume approval keys ok`. This runs `codex doctor --json` with the two `-c` keys a resumed Codex train gets. It makes no model call, but Codex may check for updates over the network.
  - `codex resume approval keys not recognised (…)`: your Codex ignores or rejects a key, so a resumed Codex train would run with `approval_policy=never`. Report it before relying on Codex retries.
  - `could not verify Codex resume keys`: the output was not what the spike recorded. Report the Codex version.
  - `codex resume uses undocumented -c approvals_reviewer (unverified on this Codex)`: your Codex has no `doctor` command (a guess at how an older Codex answers).
- [ ] `gh auth: yes`. If `no`, run `gh auth login` yourself; pelhaim never prints gh's output.
- [ ] `claude auto mode: network and outside-worktree actions are not asked (accepted risk, spec §10.1 R17)`.
- [ ] `project trial: git repo yes, base branch main yes, origin yes`. Any `no` means planning or pushing will fail for that reason: fix the path, the branch or the remote.
- [ ] `config: … ok`, `data dir: … writable`, `decision log: … found`.
- [ ] No key, token or account name anywhere in the output.

## 2. Plan and approve

```sh
./target/release/pelhaim plan --project trial "Add a small text-statistics module with tests"
```

The board opens. The planner (a read-only `claude -p --permission-mode plan`, which ran on Sonnet in the spike at about $0.20–0.30 per plan) gets no train; the DISPATCH strip counts it while it drafts.

1. [ ] Within a few minutes a plan review popup opens on DISPATCH, listing steps with estimates, clocks and flags.
2. [ ] Shape the plan into the done-when scenario with `[E] Edit`. A terminal opens the plan as TOML in `$VISUAL` / `$EDITOR`. Make four steps: `a`; `b` and `c` both depending on `a`; `d` depending on `b` and `c`. Set `c` to `tool = "codex"` and `security = true`; give `d` only a manual check (`{ manual = "Try it by hand" }`); keep an estimate on every step. In `b`'s detail, add: "Before writing code, ask the owner whether the output should be sorted by count or alphabetically." Save. Each valid save updates the popup; an invalid one is reported, with its line number where known.
   - If nothing updates after a save, check the file path the terminal opened is under `$PELHAIM_DATA_DIR/plans/`.
3. [ ] The popup marks `c`'s Security flag, and any flag pelhaim added from keywords as derived.
4. [ ] `[1] Approve & depart`. At once, before any agent starts, the trial line shows four stations with dim `ETA HH:MM` clocks.
   - If stations appear only as agents start, report it.

## 3. Watch the run

5. [ ] Step `a` starts: one train on the trial line turns green, and `a`'s station shows `ARR HH:MM`. `git -C ~/pelhaim-trial worktree list` shows `$PELHAIM_DATA_DIR/worktrees/trial/a-<n>` on branch `pelhaim/trial/a-<n>`.
6. [ ] `a` finishes: its checks run (the tag shows `✓` while they do), then its station turns done grey with no sign-off. If its checks fail, the failure goes back to the agent, up to three attempts.
7. [ ] `b` (Claude) and `c` (Codex) start together, each in its own worktree branched from `a`'s branch (`git -C <worktree> log --oneline -3` shows `a`'s commit). The trial line still has **one** train, tagged `×2`; DISPATCH counts 0 (launched agents never count there).
8. [ ] `b` asks its question: a popup opens on the trial line. Answer it on the board. The agent continues with your answer (you can see it in the inset's transcript tail) and later completes; `b` turns done.
   - If the agent ends its turn without asking or completing, a "stopped" popup offers `[1] Mark complete` and `[N] Nudge…`; nudge it once and note it.

## 4. Take over the Codex step

9. [ ] Double-click the train to open the inset, select `c`'s agent row, and press `T` (`Shift-T` if it is mid-turn). A Terminal window opens in `c`'s worktree running `codex resume <thread>`. The board shows `c` as taken over (◀), and **no** "stopped" popup appears.
   - The spike could not see the Terminal screen; check by eye that the window really shows the resumed Codex session.
10. [ ] Finish the step in that terminal: ask Codex to commit its work and end the turn. Within a few seconds of the turn ending, a "stopped" popup for `c` offers only `[1] Mark complete` (pelhaim can no longer type into that session).
    - If no popup comes, observe did not see the turn end in Codex's session file: report it, with the Codex version.
11. [ ] `[1] Mark complete`: `c`'s checks run, pass, and a sign-off popup shows the Security flag, the check results and the diffstat. From the phone it is view-only.
12. [ ] `[1] Sign off`: `c` turns done.

## 5. The last step and the pull requests

13. [ ] `d` starts in a worktree branched from `b`'s branch with `c`'s branch merged in: `git -C <d's worktree> log --oneline --graph -5` shows the merge. It completes, and a sign-off popup lists the manual check. Try it by hand, then `[1] Sign off`.
14. [ ] Before approving anything: `git -C ~/pelhaim-trial ls-remote origin` still shows only `main`, and no pull request exists on GitHub.
15. [ ] A pull-request popup lists three PRs, in order: `a` onto `main`, `b` onto `a`'s branch, `d` onto `b`'s branch, each with commits and a diffstat. There is **no** popup for `c` yet.
16. [ ] `[1] Approve`. The three branches are pushed and three PRs open on GitHub, each based on its predecessor's branch; a result popup lists their URLs. Then a second popup asks for `c` onto `a`'s branch. Approve it.
    - If a push or `gh pr create` fails, a Failure explains the first error line and the approval goes back to the tray; approving again retries. Nothing retries on its own.
17. [ ] On GitHub: four open PRs, none merged. `git -C ~/pelhaim-trial rev-parse main origin/main` gives the same hashes as in step 0 (after `git fetch`): the base branch never moved.

## 6. Decisions, timings, quitting

18. [ ] `./target/release/pelhaim decisions` lists six owner decisions for `trial`: the plan approval, `b`'s question, the sign-offs of `c` and `d`, and the two PR approvals.
19. [ ] `sqlite3 "$PELHAIM_DATA_DIR/pelhaim.db" 'select * from station_timings'` has rows keyed `plan:<id>/a`, `plan:<id>/b` and `plan:<id>/d`, numbers only. `c` (marked complete by you) records none.
20. [ ] Quit the board. `pgrep -fl "$PELHAIM_DATA_DIR"` prints nothing: no launched `claude` or `codex` is left running (they carry the data directory in their arguments). The take-over Terminal window is yours and stays open by design.

## 7. Optional checks

- [ ] **Restart while running.** Start a second short plan, quit while an agent works, and run `./target/release/pelhaim` again (with the trial variables set). No `claude`/`codex` from the first run is left (`pgrep` as above). The station that was running comes back Failed "interrupted by restart" with `[R] Retry station`; Retry resumes it without a second worktree or branch.
- [ ] **One agent, no plan.** `./target/release/pelhaim launch --project trial --estimate 30m "Add a docstring to every public function"` runs one train with an arrival clock.
- [ ] **`@train` and `/plan`.** In the console, `@<train number> <text>` sends text to a launched agent; `/plan trial <goal>` drafts a plan.

## 8. After

Close the PRs on GitHub without merging, delete the remote branches, and delete the scratch repository if you no longer need it (your call; pelhaim never does). Locally:

```sh
git -C ~/pelhaim-trial worktree list      # pelhaim never removes its worktrees
git -C ~/pelhaim-trial worktree remove <path>      # for each pelhaim worktree
unset PELHAIM_DATA_DIR PELHAIM_CONFIG
```

## Not verified by this build

Nothing below has been run against the real tools. Each is an item an earlier task report marked unchecked.

- **Claude**
  - Whether real Claude accepts `PLAN_SCHEMA` (`oneOf` inside `acceptance`, `exclusiveMinimum`), and the real planner's output shape under `--json-schema` (taken from the S8 recording). (Task 14)
  - Whether auto-mode escalations ever reach pelhaim as permission prompts; the spike could not provoke one. (S2/S4)
  - The MCP server's `ping` and error replies beyond the recorded handshake. (Task 11)
  - Whether Claude's stream also reports a turn end inside other events. (Task 6)
- **Codex**
  - `SIGNAL_SCHEMA` against real `codex exec --output-schema` (strict mode, a nullable array with `items`). (Tasks 11, 13)
  - That the TOML-quoted `-c` values pelhaim passes behave like the spike's shell-quoted ones. (Task 13)
  - Codex's exit code and output on SIGINT. (Task 13)
  - Whether a resumed Codex thread keeps its model without `-m`. (Task 13)
  - Doctor's resume-key check: the "no `doctor` command" case (exit 2 with clap's "unrecognized subcommand") is a guess. (Task 17) The JSON shape was checked against codex 0.158.0 on 2026-12-20: `checks` is an object keyed by id (the spike notes had an array), and doctor now reads both.
  - Doctor's flag checks read the real `--help` texts for the first time here; the test help texts are synthetic. (Task 17)
- **gh and git**
  - `gh pr create`'s real output (the URL on its last line), `GH_PROMPT_DISABLED` (from `gh help environment` only), and `remote.<name>.push` remapping (from memory of the git docs). (Task 9)
- **Take-over terminal:** the Terminal window's contents were never seen. (S16)
- **Board:** this build's real binary has not been run with launch mode; the new popups and marks were checked only offscreen, in the matte palette (not film or high contrast), and AccessKit only through the existing bridge tests. (Tasks 15, 16)
- **Restart:** station ids restart at 1 each run, so an old dismissed alert with the same id can make a restored alert come back dismissed; how often is unknown. (Task 8)
- **Linux:** not run; process-group signals (`rustix` `kill_process_group`, before 2026-12-21 `/bin/kill -- -<pgid>`) were exercised on macOS only. (Tasks 9, 12, 13)

## Open questions for you (parked, not decided)

These were left as they are, with conservative defaults, for you to decide:

1. Should pelhaim delete its own unpushed train branches after a failed prepare? (Branches accumulate today.)
2. Timeouts on git and gh calls, and on the planner? (A hung `git push`, `gh` or planner blocks that job until pelhaim quits; a hung planner keeps DISPATCH counting.) **Decided 2026-12-20 (owner):** built: `git push` is limited to 10 minutes and every other git call and `gh pr create` to 2; a call that runs over is killed with its process group and fails retryably (the approval goes back to the tray, or the station offers Retry). `[launch].planner_timeout` (default `"10m"`) kills a hung planner, raises a Failure and takes it off DISPATCH.
3. Background processes a check leaves behind after a normal exit are not killed. Acceptable, or always kill the check's process group? **Decided 2026-12-20 (owner):** accepted for M2; the README says so.
4. Persisting a confirmed or overridden parked default (needs a new store event, and a call on how `DECISION-LOG.md` shows a changed row). **Decided 2026-12-20 (owner):** a new store event (`DefaultAnswered`) and a new dated line; the old entry is never rewritten.
5. A taken-over train always shows Detached and does not hold keep-awake. Should the owner's terminal session show its real state? **Decided 2026-12-20 (owner):** keep it Detached, and hold keep-awake while observe sees the session working (a turn left open stops holding after the stall timeout).
6. Sending to a failed train still emits a send job (the orchestrator then reports it failed). Refuse until Retry? **Decided 2026-12-20 (owner):** refused: a send to a train whose station failed raises a Failure saying to retry the station, and Retry clears it.
7. A pull-request approval cannot be declined, only approved or put off (`Not now`). Add a decline that logs a decision? **Decided 2026-12-20 (owner):** `[2] Decline` closes the approval, logs an owner decision, pushes nothing and keeps the branches local; a declined stack is not asked again, also after a restart.
8. A Done agent's process is never told to stop. **Decided 2026-12-20 (owner):** once its station is Done (signed off where needed), the agent goes through the staged shutdown (stdin closed, then SIGINT, then SIGKILL).
9. The ref snapshot includes `refs/remotes/*`, so an approved push between another station's worktree creation and its ref check can raise a false "refs moved" violation. **Decided 2026-12-20 (owner):** remote-tracking refs are left out of the snapshot and the comparison (also for snapshots stored earlier).
10. Draft plans are not persisted: an open draft is lost on restart. **Decided 2026-12-20 (owner):** drafts are saved; an open review comes back after a restart, and a discarded draft does not.
11. Whether the stored ref snapshot may carry anything derived from the root's `git status` (the current code stores a SHA-256 hash of it, not the text).
12. A station taken over in a terminal comes back Failed after a restart, and Retry would resume a session you may still have open. **Decided 2026-12-20 (owner):** it comes back Detached and Active, observe follows its session, and Retry first asks for confirmation (`[1] Retry` / `[N] Not now`).
13. Process signals via `/bin/kill` or `rustix` in the adapters. **Decided 2026-12-20 (owner):** `rustix` (unix only, minimal features); what gets signalled is unchanged.
14. Codex prompt or message text starting with `-` is refused (Codex would read it as a flag). Keep refusing, pass `--` first (unconfirmed for `codex exec`), or prefix the text?
15. A failed Codex turn's reason carries Codex's own error message, sanitised and capped at 160 characters. Keep it, or show a fixed text?
16. `[git].remove_worktrees` parses but nothing acts on it: removing a worktree under a Done agent whose process is never stopped would pull the directory from a live process. **Decided 2026-12-20 (owner):** built: with the option on, a Done station's worktree is removed (`git worktree remove`, never forced) once its process has exited, it was not taken over and no dependant still needs it; the branch is kept, and a failed removal is a Failure that is not retried.
17. A failed "fill pull requests" or "verify refs" job is visible as a Failure but cannot be retried. **Decided 2026-12-20 (owner):** built: the Failure offers `[R] Retry`, which runs the job again (the same pull requests, or the same ref snapshot).
18. The `base_moved` mark is not drawn (no engine state and no `↑` glyph).
19. Board visuals taken as conservative defaults: `×N` and `✓` inside the tag (`×` renders as `x`); dim `ETA` and the skipped `–` at 60% label alpha; the red `!` as the last badge; the inset's `arrives HH:MM` placement; where the tag waits with nothing Active; a train-less planned line drawn dimmed with no tag; `×N` counting launched agents only; J/K not stepping through planned stations; clicking a planned station doing nothing; `branch -> base` (no arrow glyph); the popup keys and labels (`[N] Nudge…`, `[O] Override…`, `[T] Take over`, `[S] Stop`, `[R] Retry`, `[O] Open worktree`, `[R] Retry station`); `Default: <x>`; how a skipped step reads; the derived-flag legend; the factor shown as `×1.0`; plan review width; the goal in the title row; the Detached glyph ◀; the console's `[launch]` flag not lit when launch is on.
20. (Task 17) When the orchestrator looks up `git` or `gh` and does not find it on the PATH it was given, it runs the bare name, which the operating system resolves on pelhaim's own PATH. In normal use those are the same PATH, so nothing changes; in a test with an injected PATH it can reach a real CLI. Should a name not found on the given PATH fail instead?
21. (Task 17) Decisions pelhaim records itself in launch mode are written to `DECISION-LOG.md` as soon as they are recorded (when `[decision_log].write = "on_click"`, the default), not on a click as spec §7.6 and §8.5 say. Making them wait for a click needs a way to tell them apart from clicked-but-unexported rows, which the startup export also writes. Keep writing at once, or wait for a click? **Decided 2026-12-20 (owner):** keep writing at once; spec §7.6 and §8.5 and the README now say so.
