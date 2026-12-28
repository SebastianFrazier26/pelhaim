# pelhaim

pelhaim is a desktop board for running and watching AI coding agents. Each project is a train line, each agent session is a train on it, each milestone the agent reports is a station, and when an agent stops to ask you something, an alert pops up on the board. It runs locally and works with Claude Code and Codex.

The look is inspired by the control-room board in a 2009 film.

Screenshot: to come.

## Modes

pelhaim has three modes. The board looks the same in all of them.

- **Observe** reads the session files Claude Code (`~/.claude/projects`) and Codex (`~/.codex/sessions`) already write, and draws every session on the board. It is strictly read-only: it never writes to those directories and never types into a session. You answer questions in the session's own terminal.
- **Launch** (M2, this build) starts sessions itself: a planner drafts a plan for your goal, you approve it, and pelhaim runs one Claude Code or Codex agent per step in its own git worktree, answering their questions and asking you to sign off and to approve pushes. See [Launch mode](#launch-mode).
- **Direct** (planned, M4) makes pelhaim the agent runtime, calling model APIs directly. It follows the M3 board work (M3a–M3f, `docs/superpowers/specs/2026-12-21-pelhaim-m3.md`), which the owner moved ahead of it on 2026-12-21.

This build ships **Observe and Launch**. Launch is on by default (`mode = ["observe", "launch"]`): a bare `pelhaim` opens the board and starts the orchestrator; `pelhaim observe` never starts it, whatever the config says.

## What the board shows

- **Lines** are projects from your config, in `order`, then lines pelhaim made for repositories and tags it found. **DISPATCH** is always the top row: a one-line strip, `DISPATCH · 6 agents running`, counting the agents your orchestrator has running, plus pelhaim's own planners while they draft. The orchestrator itself draws no train (nor does pelhaim's), but its questions still pop up. **UNSORTED** is the bottom band and holds sessions pelhaim cannot place.
- **Each line has its own colour**, like a subway map, and runs most of the way across the window with 45° turns. No two lines share a colour (until there are more than 12). The colour comes from the project's slug, or from `color` in its `[[project]]` (a palette name: rose, orange, ochre, olive, green, jade, teal, cyan, blue, indigo, violet, magenta; or `#RRGGBB`). The line is full colour behind its train and dimmed ahead of it. State never recolours a line: it shows on the train's tag and the stations.
- **One train per line.** Every session on a project (Claude Code sessions and subagents, Codex rollouts) folds into that line's single train. The tag shows the earliest still-running session's number and the most urgent state among them: waiting on you, then failed, working, stalled, idle, done. The inset and the accessibility name list the agents inside. An orchestrator's subagents join their own project's train.
- **Stations** are milestones the agents report with a marker line (see below), every agent's on the one line, in time order. Prompts never make stations. At most `max_stations` show per line (default 5); older ones fold into `+N earlier`. The train runs to the oldest station still in progress, which shows its arrival clock, `ARR 14:52`, amber when overdue. In launch mode a plan's steps are stations too: they appear when you approve the plan, with a dim `ETA 14:52` until they start, and a step's mark follows its state (a skipped step is a dim `–`, an open merge conflict a red X).

Colour legend (default `matte` palette):

| Colour | Meaning |
|---|---|
| green `#76A96F` | working |
| yellow `#CCC984` | waiting on you: a question, a permission prompt, a stall |
| red `#BF6661` | failed |
| grey `#85889A` | done |
| pale teal `#99B5B7` | idle |

These are the train tag and station colours. Line colours are darker, so a tag always stands out from its line. A station is a small square on the line: filled in the train's state colour while the train stands at it, otherwise a ring, grey once done, amber when overdue.

A red outline on a train's tag means a mis-tag (a slug not in your config, with `auto_projects = false`). A red `!` on a line label means the project's approval rules (`[approval]` or its `[project_overrides]`) allow more than the defaults for `outside_worktree`, `secrets` or `destructive`. A small yellow badge on a line label counts that project's open decisions in `DECISION-LOG.md`; a ⚠ tick means a session was written by a CLI version newer than the tested ones (`pelhaim doctor` lists them).

## Tags: putting work on the right line

A session lands on a line by, in order: your Assign answer, its tag, then the git repository it runs in. Tag a session with the first line of its first prompt, or of a subagent's spawn prompt, set to exactly:

```
pelhaim-project: <slug>
```

`<slug>` is `[a-z0-9-]+`. The reserved slug `dispatch` marks an orchestrator and puts it on DISPATCH (or list its session id under `[dispatch].sessions`).

An untagged session goes to the line of the repository its working directory is in, found by reading `.git` (no git command runs). A linked worktree counts as its main repository, so `~/Developer/SafeAscent-r7v2` lands on `safeascent`. The repository matches a `[[project]]` by `path` or by `slug`; with no match, pelhaim draws a line for it named after the repository, and does the same for a tag whose slug is not configured. So the board works with no config at all.

Only a session with no tag and no repository (say, one running in `~/Developer` itself) goes to UNSORTED, with an Assign alert listing your projects; your answer is stored and survives restarts. Set `[board].auto_projects = false` to place by tags only; then a tag must match a `[[project]].slug`, or it shows as a mis-tag.

## Milestones: stations and arrival times

A station appears when a session's text (assistant output or your prompt) has a line that is exactly:

```
pelhaim-milestone: <name>
pelhaim-milestone: <name> ~<estimate>
```

The marker must be on its own line (leading spaces are fine) and outside code fences. Names are cut to 32 characters; a name already used on the same track is ignored. The estimate is optional: `~45s`, `~20m`, `~1h30m` (units `h`, `m`, `s`, in that order, up to 7 days). A marker closes the previous station and starts the next.

The arrival clock is the marker's time plus the estimate times a learned factor. pelhaim records each finished station's estimate and actual time (numbers only, never the name) and uses the median actual/estimate ratio of the last 20, per project once it has 5, else across all projects, else 1. Tell your agents to emit a marker, with an honest estimate, as they start each step.

## Launch mode

Launch needs a configured `[[project]]` with a `path` to a git repository. A line pelhaim created on its own (no `[[project]]` entry) can't launch or plan; the error says how to add one.

```sh
pelhaim plan --project <slug> "goal"                                      # draft a plan, review it on the board
pelhaim launch --project <slug> [--tool codex] [--estimate 2h] "prompt"   # one agent, no plan
```

Both open the board. `--estimate` uses the marker syntax (`45m`, `2h30m`); without it the station has no clock and records no timing.

**Plans.** A read-only Claude planner (`claude -p --permission-mode plan`) drafts steps, each with a title, a tool (`claude` or `codex`), its dependencies, an estimate in agent hours, design and security flags, and acceptance checks (commands, or manual checks you confirm yourself). The plan review popup shows the steps, their clocks and the sign-off flags; flags pelhaim derived from the step's fields or keywords are marked. `[1] Approve & depart`, `[E] Edit` (the plan as TOML in `$VISUAL` / `$EDITOR`, opened in a terminal; every valid save is a new revision), `[2] Discard`. No step runs before you approve. The approved steps appear as stations on the project's line at once, with their clocks, before any agent starts.

**Trains.** Each ready step gets its own agent (`claude -p` or `codex exec`) in its own worktree, `~/.local/share/pelhaim/worktrees/<slug>/<step>-<train#>`, on its own branch, `pelhaim/<slug>/<step>-<train#>`, stacked on the branch of the step it depends on (other dependencies are merged in). At most `max_concurrent` (default 4) run at once. They all fold into the project's one train; its tag shows `×N` while several run and `✓` while one is checking.

**When a step is done.** The agent declares it complete (pelhaim's `step_complete` tool, or a final JSON line); ending a turn without that is not completion. pelhaim then runs the step's command checks (or the project's `check`) in the worktree, up to `max_check_attempts` times (default 3), sending failures back to the agent. A check that outlives `check_timeout` is killed with its whole process group; background processes a check leaves running after it exits normally are not killed (accepted for M2, owner decision 2026-12-20).

**Where it stops for you** (auto mode, the default). Agents work inside their worktree without asking. pelhaim raises an alert when:

- an agent asks a question;
- an agent needs a permission your `[approval]` rules say to ask about (Claude only, and only when an in-worktree class is set to `ask`; see the accepted risk under Guarantees);
- a step flagged `decision`, `merge`, `prod` or `security`, or with a manual check, passes its checks and waits for your sign-off (`[1] Sign off`, `[R] Reject with note`; a security sign-off is answered at the Mac only);
- a merge conflict stops a worktree from being prepared;
- an agent ends its turn without declaring the step complete (`[1] Mark complete`, `[N] Nudge…`);
- a chain of steps is done and its pull requests are ready to push (`[1] Approve`, `[N] Not now`).

Every answered question, sign-off, plan approval and pull-request approval is logged as a decision. From the inset you can take an agent over in a terminal (`T`: the terminal resumes the same session and pelhaim stops driving it), stop it (`S`), retry a failed station (`R`) or open its worktree (`O`).

**Git.** pelhaim never merges, never commits to or merges into the project's `base_branch`, never pushes it, and never runs `gh pr merge`. When every step of a chain is done, pelhaim fills in the pull requests (commits, diffstat) and raises one approval for the stack. Only after you approve does it run `git push` for those branches and `gh pr create`, each pull request based on its predecessor's branch; a stack whose base branch has no pull request yet waits for it. Nothing retries on its own: a failed push puts the approval back in the tray. Branches are never removed. Worktrees are kept unless `[git] remove_worktrees = true`: then a Done station's worktree is removed once pelhaim runs no process in it, it was never taken over in a terminal, no step that depends on it still waits for its own worktree, and its review is captured (or the capture failed). Removal is never forced, so a worktree with uncommitted changes stays.

## Config

`~/.config/pelhaim/config.toml` (override with `PELHAIM_CONFIG` or `--config`). Unknown keys are errors. A missing file means defaults.

```toml
mode = ["observe"]

[observe]
active_window = "48h"      # sessions touched within this window get a train
stall_after = "10m"        # "off" disables
permission_after = "20s"

[[project]]
slug = "safeascent"
name = "SafeAscent"
path = "~/Developer/SafeAscent" # optional: sessions in this repo land here
order = 1
log_section = "SafeAscent" # heading in DECISION-LOG.md, default: name
color = "teal"             # optional line colour: a palette name or "#RRGGBB"; default from the slug

[dispatch]
sessions = []              # session ids drawn on DISPATCH

[keep_awake]
enabled = true
include_observed = true
keep_display_awake = false

[decision_log]
path = "~/Developer/DECISION-LOG.md"
write = "on_click"         # on_click | off

[board]
palette = "matte"          # matte | film | high_contrast
motion = "full"            # full | reduced
max_stations = 5           # stations shown per line (1–20)
auto_projects = true       # place untagged sessions by their repo; draw lines for unknown repos and tags

[notify]
enabled = true             # macOS notifications whenever pelhaim's window is not focused, or is hidden (screen locked, display asleep, fully covered)
```

Notifications are posted by running `/usr/bin/osascript` (`display notification`), which macOS is expected to attribute to Script Editor (not yet checked on a real Mac): allow notifications for Script Editor (or whichever app the first prompt names) in System Settings → Notifications, or none show. A post that fails to run (`osascript` missing, a non-zero exit, a timeout) is logged once, without its text; a notification macOS declines to show is not detected. A stop that closed over 60 s before pelhaim saw it (a startup catch-up replay) is not announced.

Launch keys (all optional; the values shown are the defaults unless marked):

```toml
mode = ["observe", "launch"]

[[project]]
slug = "safeascent"
name = "SafeAscent"
path = "~/Developer/SafeAscent"  # required to plan or launch
base_branch = "main"
check = ["cargo", "test"]        # example (default: none); runs when a step has no command check
check_env = []                   # extra env vars checks may see (they get a scrubbed env)
park_when_blocked = false        # let agents park a design question and keep working

[launch]
claude_bin = "claude"
codex_bin = "codex"
max_concurrent = 4
max_check_attempts = 3
check_timeout = "20m"
planner_timeout = "10m"          # a planner still drafting after this is killed and fails
# max_budget_usd = 2.5           # passed to claude --max-budget-usd
takeover_terminal = ["open", "-a", "Terminal"]

[approval]                       # allow | ask | deny, per risk class
read_only = "allow"
worktree_write = "allow"
worktree_exec = "allow"
git_train_branch = "allow"
outside_worktree = "ask"
network = "ask"
secrets = "ask"
destructive = "ask"

[project_overrides.safeascent.approval]
destructive = "allow"            # example: loosening outside_worktree, secrets or destructive draws a red ! on the line label

[git]
branch_prefix = "pelhaim/"
# worktree_root = "~/.local/share/pelhaim/worktrees"
remove_worktrees = false         # true: remove a Done, signed-off station's worktree once its agent has exited and its review is captured (never forced; the branch is kept)

[review]
max_diff = "2MiB"                # a review keeps this much of a stop's diff (B, KiB, MiB, GiB); the rest is cut with a note

[conversations]
save = true                      # false: save no conversations (files already saved stay until retention)
keep_days = 90                   # delete files not written for this many days (at least 1)
max_total = "2GiB"               # then delete the oldest whole files until the folder is this size
redact = true                    # mask common secret shapes before saving; one-way
```

`[direct]` and a `direct` mode are rejected until Direct mode lands in M4. There is no key for any permission-bypass flag.

## Reviewing a stop

When a train reaches a stop, a card shows beside it for 5 s: the stop's title, `+12 −3 in 4 files` for a stop pelhaim launched, and "click to review". Clicking the card or the stop (or `R` with the train selected) opens the review, in normal lettering, above the console. It has five tabs:

- **Summary**: the agent's completion summary and notes, when the stop started and closed, and its estimate.
- **Changes**: the files the step's branch changed since its base (`base...HEAD`, what a push would send), with `+N −M` each; pick one to see its diff, added lines green and removed lines red, with no syntax colouring. A diff over `[review] max_diff` is cut, with a note; a worktree with uncommitted edits shows `N files changed but not committed` (counted, not diffed).
- **History**: the branch's commits since the base, newest first (at most 200, proposal).
- **Checks**: each check's command, result and output tail.
- **Decisions**: the decisions logged for that step (decisions logged before this version are not linked).

While the stop awaits your sign-off, the review shows the popup's `[1] Sign off` and `[R] Reject with note`, and the sign-off popup has `[V] View review`. The review never edits, pushes, merges or opens a pull request.

pelhaim captures a launched stop's review read-only from its worktree each time the stop starts checking, awaits sign-off and is done, and saves it in `pelhaim.db`, so it survives a restart and `[git] remove_worktrees` (a worktree is removed only after its review is captured, or the capture failed). For a session pelhaim did not start, the review lists the commits made during that stop, from one read-only `git log` in the line's project directory (the session's own checkout when it is inside that repository), labelled "approximate: commits made during this stop, not proven to be this agent's", with no diff, summary or checks. It runs only when you open the review, also in `pelhaim observe`.

If there is nothing to show, the review says why instead of loading forever: "No review saved for this stop." for a stop pelhaim launched whose capture failed or has not replied yet, and "Couldn't read this stop's commits." for another stop whose commits could not be read (its line has no `[[project]]` path, or git failed). A failure that may pass (git failed or timed out, or pelhaim was too busy to load the review) is tried again every 5 seconds while the review is open, up to 3 times.

The tab keys, `[V] View review`, the modal's title and its notes and empty-state texts (including the two above) are proposals for the owner to confirm.

## Saved conversations and the train view

pelhaim saves, on this Mac only, every conversation it sees or runs: the trains it launches (their CLI stream as received and the messages you send them), the planner, the Claude Code and Codex sessions it observes (what observe reads from now on, not older transcripts), and the console chat, whose last 500 rows come back in the reply log after a restart under `— earlier session —`. Files live in `<data_dir>/conversations/<project>/<session>.jsonl` (sessions with no line yet in `_unsorted`, the console in `_pelhaim`, one file per month), the folder `0700` and each file `0600`; saving stops with a Failure if either is opened up to others or a symlink appears, until `[R] Retry`. `[conversations]` sets it: `save` (on), `keep_days = 90` and `max_total = "2GiB"` (oldest whole files deleted first, at start-up and hourly), and `redact` (on).

Redaction masks common secret shapes as `[redacted:<kind>]` before anything is written: Anthropic, OpenAI, GitHub, AWS and Slack keys, private key blocks, and assignments whose key ends in `_KEY`, `_TOKEN`, `_SECRET` or contains `PASSWORD`: `KEY=value`, `KEY: value`, `export KEY=value` and JSON `"KEY": "value"` pairs, at the start of a line or after whitespace, a shell separator (`;`, `&&`, `||`, `|`) or an opening quote or brace (mid-line, an unquoted key must be upper case, so code such as `let api_key = load()` is left). It cannot catch a password typed as prose, a JWT, a database URL with a password, or a key split across messages. The same masking runs over stop reviews (the ones saved before this version too, once), the schema 5 upgrade backup, and new decision, answer and alert text before it is saved or written to `DECISION-LOG.md`; decisions and log entries written before this version are not rewritten. Masking is one-way. Backups such as Time Machine copy the folder.

Double-click a train (or `Enter` with its inset open, or `[V] Train view` in the inset) to open its train view, full screen:

- **progress**: the line's stops with their start and close times and `ARR`, the agent's checklist (`□` to do, `▸` doing, `✓` done) and its current tool call; click a stop to review it.
- **conversation**: newest at the bottom; your messages and the agent's text in full, each tool call on one line, tool output folded until you open it (`Enter` or a click on the selected row; `F` opens or folds all). At most the last 4 MiB of a file is read; older rows show as `+N earlier (not loaded)`.
- **decisions**: this train's decisions, newest first, and its open alerts (click one to answer it).
- **talk**: message (`M`), redirect (`D`) or stop (`S`) the train, as from the board, with its queued messages and `[x]` to cancel one. A session pelhaim did not start says "answer in its own terminal".

`[Forget]` deletes the train's saved conversation and never saves that session again (as `pelhaim forget --session`). While the view is open, another train waiting on you shows in a strip under the title (`Tab` goes to it) instead of a popup; Mac notifications are unchanged. The palette's **Saved conversations…** opens a past session's conversation, read-only. The view's layout, labels and keys are proposals for the owner to confirm.

## Install and run

You need Rust; the exact toolchain is pinned in `rust-toolchain.toml` and `rustup` installs it on first build.

```sh
cargo run --release -p pelhaim -- observe     # open the board, observe only
cargo run --release -p pelhaim                # open the board; with launch on (the default) also start the orchestrator
cargo run --release -p pelhaim -- plan --project <slug> "goal"
cargo run --release -p pelhaim -- launch --project <slug> [--tool codex] [--estimate 2h] "prompt"
cargo run --release -p pelhaim -- doctor      # CLI versions and launch flags, Codex resume keys, gh auth, project repos, config, data dir, log, keep-awake, GPU
cargo run --release -p pelhaim -- decisions   # logged decisions, newest first; --open lists open ones
cargo run --release -p pelhaim -- forget --session <key> | --project <slug> | --before <YYYY-MM-DD> | --all [--dry-run]
cargo run --release -p pelhaim -- --headless --dump-scene out.json   # catch up once, write the scene, exit
```

Data lives in `~/.local/share/pelhaim/` (override `PELHAIM_DATA_DIR`): `pelhaim.db` and `logs/pelhaim.log`, and for launch `worktrees/`, `plans/` (plan files for editing), `launch/` (each train's MCP config and schema file) and `terminal/` (take-over and editor scripts).

This build stores plans, stations, pushed branch heads, station reviews and the index of saved conversations at database schema 6. Its first run backs up the database (`pelhaim.db.schema5.bak`, or the next free name) and migrates it; an older pelhaim (schema 5 or earlier), such as a previously installed app, then refuses to open it. With `[conversations] redact` on (the default), the stop reviews in that backup are masked right after the upgrade, as the ones in `pelhaim.db` are, so it stays a usable backup without the keys it held.

### Forgetting saved conversations

`pelhaim forget` deletes saved conversations: one session (`--session claude:<id>`), a project's (`--project <slug>`), every file last written before a date (`--before 2026-12-01`, local midnight), or all of them (`--all`, which includes the console's monthly files). Give exactly one. It deletes the files and their index rows, prints one line per file, and marks each session as forgotten, so it is never saved again, even while it goes on running or from a copy pelhaim reads again later. A `--session` with nothing saved yet is marked too (`<key>: nothing saved; it will not be saved from now on`). The mark is written before the file is deleted, so a delete that fails still leaves the session unsaved. The console is not marked: new console rows are saved into a fresh file. `--dry-run` prints the same and deletes nothing. It refuses while the board runs (quit pelhaim first, or use `[Forget]` in the train view); on a database this build has never opened, there is nothing saved and it changes nothing.

It does not delete the stop reviews and decisions pelhaim keeps in `pelhaim.db`, the entries in `DECISION-LOG.md`, the `pelhaim.db` upgrade backups, Time Machine or other backup copies, or the session files Claude Code and Codex keep in `~/.claude` and `~/.codex`.

Run the tests with `cargo test --workspace`.

### macOS app

```sh
scripts/bundle-macos.sh             # builds target/pelhaim.app (release binary, icon, ad-hoc signature)
scripts/bundle-macos.sh --install   # also copies it to ~/Applications
```

The app opens `pelhaim observe`, so it never launches agents. It is signed ad hoc, not notarised, so it is for the machine that built it.

### App icon

The icon is the front of a metro car with pelhaim's own LED route sign on its forehead: a red dot-matrix "1" with a long diagonal flag (drawn for the icon; the board font's short-hooked "1" read as an "L" at icon size) inside a ring of LEDs. It is drawn from code by `crates/pelhaim-board/examples/icon.rs`; 16 and 32 px come from the hand-tuned grids `assets/icon/grid-{16,32}.txt`. `tools/icon/build.sh` regenerates `assets/icon/png/`, `assets/icon/pelhaim.iconset/` and (with macOS `iconutil`) `assets/icon/pelhaim.icns`. On Linux and Windows the window uses the 256 px PNG; macOS uses the bundle's icon.

## Keyboard and mouse

| Input | Action |
|---|---|
| Click a tag | Select the train; its status shows in the console strip. |
| Double-click a tag | Open the train view on that train. |
| `Enter` | Open the zoom inset on the selected train; `Enter` again, or `V` in the inset, opens the train view. |
| Click a yellow tag | Open its alert. |
| `Tab` / `Shift-Tab` | Cycle trains with open alerts, oldest first. |
| `J` / `K` | Next / previous train. |
| `1`–`9`, `Enter` | Highlight an alert option, then send it. |
| `Esc` | Close the topmost popup or inset, then clear the selection. |
| `Space` | Pause board motion (state still updates). |
| `0` / `F` | Fit the whole board / the selection. |
| `⌘=` / `⌘-`, pinch, scroll | Zoom and pan. |
| `⌘↑` | Toggle the radio log. |
| `/` | Focus the console: `/goto <train>`, `/decisions`, `/decisions export`, `/mode`, `/plan <project> <goal>`, `@<train> <text>` (send to a launched agent), `/help`. |
| `T` / `S` / `R` / `O` in the inset | For a launched agent: take over in a terminal (`Shift-T` forces it mid-turn), stop, retry the station, open the worktree in a terminal. |
| Click a stop, or its arrival card | Review it (a stop pelhaim launched once it is checking, awaits sign-off or is done; any other stop once it has closed). |
| `R` (train selected, no inset) | Review the newest reviewable stop on that train's line. |
| `←` / `→`, `Tab` in a review | Switch tabs (proposal). |
| `↑` / `↓`, `PgUp` / `PgDn` in a review | Pick a file in Changes; scroll. |
| `[` / `]` in a review | Previous / next reviewable stop on the line. |
| `1` / `R` in a review | While the stop awaits sign-off: sign off, or reject with a note typed in the console. |
| `V` in a sign-off popup | Open the stop's review (`[V] View review`, proposal). |
| `←` / `→` in the train view | Move between progress, conversation and decisions (proposal, as all train view keys). |
| `↑` / `↓`, `Enter` in the train view | Select a row (a stop, a conversation row, a decision or alert); open it. |
| `PgUp` / `PgDn`, `End` in the train view | Scroll the conversation; back to the newest. |
| `M` or `T` / `D` / `S` in the train view | Talk to the train: message, redirect, stop. While talking every key types; `Esc` leaves the field with its text kept. |
| `F` in the train view | Open or fold every row. |
| `Tab` in the train view | Go to the other train that waits on you. |
| `Esc` in the train view | Close the topmost thing (palette, popup, review, the forget question, an opened row, the talk field), then the view, back to the board as it was. |

## Guarantees

- **Read-only observe.** pelhaim only opens session files under `~/.claude` and `~/.codex` for reading. It never writes, renames, creates or deletes anything there, and never types into or signals a session it did not start. You answer observed sessions' questions in their own terminal.
- **Privacy.** pelhaim saves the conversations it sees and runs, on this Mac only, under `<data_dir>/conversations/<project>/<session>.jsonl` (`~/.local/share/pelhaim` or `PELHAIM_DATA_DIR`): the trains it launches (their CLI stream and your messages), the Claude Code and Codex sessions it observes (what observe reads from now on, not older transcripts), the planner, and the console chat. The folder is created `0700` and each file `0600`; if pelhaim finds the folder, a project folder or a file readable by others, or a symlink in it, it stops saving and raises a Failure that names the fix (`[R] Retry` once fixed). Files are kept `[conversations] keep_days = 90` days and `max_total = "2GiB"` in all, oldest whole files deleted first, at start-up and hourly; `save = false` stops saving (files already saved stay until retention deletes them). Before anything is written, common secret shapes are masked as `[redacted:<kind>]` (Anthropic, OpenAI, GitHub, AWS and Slack keys, private key blocks, and `KEY=value`, `export KEY=value` and JSON `"KEY": "value"` assignments, also mid-line, whose key ends in `_KEY`, `_TOKEN`, `_SECRET` or contains `PASSWORD`); `redact = false` turns this off. Masking is one-way: turning it off later does not bring masked text back. It catches those shapes only: a password typed as prose, a JWT, a database URL with a password, or a key split across messages is saved as it is. Backups such as Time Machine copy this folder, as they do `~/.claude` and `~/.codex`. Besides conversations, the database holds your assignments, dismissals, decisions, approved plans with their stations, and, for each stop pelhaim launched, its review (the agent's completion summary and notes, the diff, commit subjects and commit author names of its branch, and its check output tails). Those copy code and agent text into `pelhaim.db` (0600, in a 0700 folder), which a backup such as Time Machine includes. The log holds ids, counts and states. There is no telemetry. pelhaim itself reaches the network only through `git push` and `gh pr create` after you approve a pull request, and through doctor's `gh auth status` and `codex doctor`; the agents it launches reach their own services, as they do when you run them.
- **No permission bypass.** pelhaim never passes `--dangerously-skip-permissions`, `bypassPermissions` or `--dangerously-bypass-approvals-and-sandbox`, and has no config key for them.
- **Claude auto mode is an accepted risk** (owner decision 2026-11-24, spec §10.1 R17). Launched Claude agents run with `--permission-mode auto` by default. Auto mode does **not** ask before network reads (for example `curl` of a web page), writes outside the agent's worktree, or `git remote add`. So for Claude, `network = "ask"` and `outside_worktree = "ask"` are **not enforced**: those actions happen without an alert. `git push`, `git merge`, `gh pr …` (which includes `gh pr merge`) and `gh api` stay hard-denied to the agent, and pelhaim pushes and opens pull requests only after you approve the alert. Codex agents run in Codex's workspace-write sandbox, which keeps network off unless `network = "allow"`. `pelhaim doctor` prints this note on every run.
- **Decision log.** In observe mode `DECISION-LOG.md` is written only when you click `[Log decision]`, by inserting one entry (atomic rename, previous version kept as `DECISION-LOG.md.pelhaim-bak`). In launch mode the decisions pelhaim records itself (plan approvals, answered questions, sign-offs, pull-request approvals, parked defaults, and your confirmation or override of a parked default, as a new dated entry that leaves the parked one as it was) are also inserted as soon as they are recorded, the same way, with no click (owner decision 2026-12-20), unless `[decision_log].write = "off"`.

## Keep-awake

While any observed train is working, pelhaim holds the Mac awake with `/usr/bin/caffeinate -i -m -s -w <pid>` (Linux: `systemd-inhibit`, unverified), released 60 s after the last one stops. The AWAKE lamp in the console strip shows it; clicking it pauses the hold for an hour. Battery caveat: on battery only idle and disk sleep are prevented, so closing the lid still sleeps the machine.

## License

MIT. See `LICENSE`. The bundled JetBrains Mono font (`assets/font/jetbrains-mono/`) is under the SIL Open Font License 1.1 (`assets/font/jetbrains-mono/OFL.txt`); the macOS app bundle carries a copy in `Contents/Resources/`.
