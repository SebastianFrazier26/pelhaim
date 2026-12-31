# Launch acceptance run (owner checklist): M2 launch mode, M3a, M3b and M3c

This is the live run of launch mode with the real `claude`, `codex` and `gh`: spec §13's "done when" for M2 (sections 0–6), then the M3a controls (section 7, spec `docs/superpowers/specs/2026-12-21-pelhaim-m3.md` §7), M3b's review at the stop (section 8, the same spec §8.1) and M3c's saved conversations and train view (section 9, the same spec §5 and §8.2), step by step, on current `main`. Sections 10 and 11 are the optional checks and the clean-up. Write your results in the hand-off report, not in this repo.

Checklist updated 2026-12-23 for `main` at 3eccccb (M2 #4, M3a #5, schema 4 #7). Before that it pointed at the old `feat/m2-launch` checkout. Section 8 (M3b, schema 5) added 2026-12-23 for `feat/m3b` (draft PR #10); run it once that branch is on `main`. Section 9 (M3c, schema 6) added 2026-12-28 for `feat/m3c`; run it once that branch is on `main`.

**Read this first.**

- **The tests never run a real `claude`, `codex` or `gh`.** Every launch test drives a scripted fake (`pelhaim-fakes`), a temp git repository and a bare local `origin`. Real runs so far: the Task 1 spike on 2026-11-24 (`claude` 2.1.332, `codex` 0.158.0, in a throwaway repo), and an agent's launch on 2026-12-21 (three real Claude sessions in a throwaway project; agent-reported in the decision log). That run passed plan, edit, approve, worktrees, stacking, the question, checks, sign-off, the PR popup, decisions and timings. It did **not** cover the real window, Codex steps, take-over or a real push and PR: steps 9–12 and 16–17 below, which are yours (owner decision 2026-12-22). Nothing in section 7 (M3a) has been seen in a real window or against a real agent (PR #5), nor anything in section 8 (M3b, PR #10). The list of what has never been checked is at the end.
- **Use a throwaway repository, not a real project.** Agents will commit to branches in it, and approving a pull request pushes those branches and opens pull requests on GitHub. Create a new scratch repository on GitHub for this run.
- **The first run of this build creates or migrates the database at schema 6** (schema 5 before M3c, 4 before M3b; `SCHEMA_VERSION` in `crates/pelhaim-store/src/db.rs`). An existing older database is first copied to `pelhaim.db.schema<N>.bak` beside it. After that, an older pelhaim, such as the app you installed earlier, refuses to open it with "the store has schema version 6, newer than this pelhaim (N)". Step 0 keeps the trial in its own data directory so your real database is untouched.
- **Launch mode is on by default.** With this build, a bare `pelhaim` opens the board **and starts the orchestrator** (so it can run planners and agents). `pelhaim observe` never starts it, whatever the config says. The installed app opens `pelhaim observe`.
- **Accepted risk.** Launched Claude agents run in auto mode, which does not ask before network reads or writes outside their worktree. `network = "ask"` and `outside_worktree = "ask"` are not enforced for Claude (owner decision 2026-11-24, spec §10.1 R17). Trains cannot push or publish by themselves: they run under the push block (owner ruling 2026-12-21, design doc §7.8), and a push happens only when you press Approve.

## CLI versions for this run

Installed on this Mac when the checklist was updated (2026-12-23): `claude --version` → `2.1.357 (Claude Code)`, `codex --version` → `codex-cli 0.158.0`. Check again before you start; they may have updated.

Tested lists on `main` (`crates/pelhaim-adapters/src/observe/version.rs`): Claude `2.1.331`, `2.1.332`; Codex `0.158.0`, `0.162.1`. So this run would test:

- **Claude 2.1.357: not on the tested list** (newer than 2.1.332). `pelhaim doctor` and the board will flag it as untested. The open decision "add claude 2.1.353 as a tested version after your run" is also still open; 2.1.357 is newer than both.
- **Codex 0.158.0: on the tested list** (the spike's version). Note that the tested list's newer entry, 0.162.1, is not what is installed.

Nothing is marked tested by this checklist; adding a version to the tested list is a code change after your run.

## 0. Before

Quit any running pelhaim you started from a development build. The installed app (`pelhaim observe`) can keep running: the trial uses its own data directory and config, and the data-folder lock is per folder.

Build current `main` in its own checkout. `~/Developer/pelhaim-m2` is the old M2 branch (`feat/m2-launch`, b896aec): do not use it. A detached worktree leaves your main checkout and its branch alone:

```sh
export PATH="$HOME/.cargo/bin:$PATH"
git -C ~/Developer/pelhaim fetch origin
git -C ~/Developer/pelhaim worktree add --detach ~/Developer/pelhaim-trial-build origin/main
cd ~/Developer/pelhaim-trial-build
git log --oneline -1                               # 3eccccb or later; note the hash in your report
cargo build --release -p pelhaim
./target/release/pelhaim --version
export PELHAIM_DATA_DIR=~/pelhaim-trial-data      # a new, empty directory: created at schema 4; the real database is untouched
export PELHAIM_CONFIG=~/pelhaim-trial-data/config.toml
mkdir -p "$PELHAIM_DATA_DIR"
```

If the worktree already exists from an earlier run, update it instead: `git -C ~/Developer/pelhaim-trial-build checkout --detach origin/main` after the fetch.

Keep both variables set in every terminal you use for this run. If you ever run this build without them, it migrates your real `~/.local/share/pelhaim/pelhaim.db` to schema 4 (after copying it to `pelhaim.db.schema<N>.bak`), and the installed app then refuses it. To go back: quit pelhaim, remove `pelhaim.db-wal` and `pelhaim.db-shm`, and replace `pelhaim.db` with the newest backup (CHANGELOG, 2026-12-22 upgrade note).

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

- [ ] `claude: <version> (tested 2.1.332)` and `codex: <version> (tested 0.162.1)` (doctor shows the highest tested version). With the versions above, Claude is flagged as untested; that is expected, not a failure.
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

## 7. M3a: operate the board

Spec `docs/superpowers/specs/2026-12-21-pelhaim-m3.md` §7, built in #5 (18a81f6) and #7 (3eccccb). Use a fresh short plan for this section so you have a train that is mid-turn: for example `⌘K` → Plan a goal → Trial, with a goal like "Add a word-count function with tests, in three steps". Step 20 quit the board: start it again with `./target/release/pelhaim`, with the trial variables still set.

**Palette (§7.1)**

21. [ ] `⌘K` opens a palette titled `Palette` over the board with ten actions: `Plan a goal…`, `Message a train…`, `Redirect a train…`, `Stop a train…`, `Cancel a queued message…`, `Go to a line…`, `Recent decisions`, `Export decisions`, `Mode`, `Help`. Typing filters them (case-blind substring; `line` leaves only `Go to a line…`, while `go` would also keep `Plan a goal…`); arrows and `Enter`, or a click, pick one. `Esc` on this first page, or `⌘K` again, closes it.
22. [ ] `Plan a goal…` lists projects under `Pick a project`; pick Trial. The console prompt reads `PLAN Trial ▸ `: type the goal in plain words and press `Enter`. The reply log shows `▸ plan trial: <goal>`, then `… planning trial: <goal>`, and the DISPATCH strip shows `· planning 1…` while the planner runs. When it ends, the log says `plan ready for review: <goal>` and the plan review popup opens (or `planner ended without a plan: <goal> (see alerts)`). Approve it.
23. [ ] `Go to a line…` lists the lines; picking one scrolls the board to it. `Recent decisions`, `Export decisions`, `Mode` and `Help` print the same cards as `/decisions`, `/decisions export`, `/mode` and the console's help (`Mode` shows `observe` and `launch` both on).
24. [ ] `Message a train…` and the other train pickers list **only trains pelhaim launched**: a Claude Code session you have open in a terminal (observed) never appears, even though its train is on the board. With no launched train the picker says `no train pelhaim drives`.

**Message, queue, redirect and stop (§7.3–7.5)**

25. [ ] Click a launched train (or open its inset; the inset shows `[M] Message` and `[D] Redirect`) and press `M`. The console prompt reads `TO <number> ▸ `, so you type no number. Type a short message and press `Enter`: the reply log shows `▸ to <number>: <text>`. `Esc` instead cancels without sending.
26. [ ] While that train is mid-turn (working), send it two more messages. Each is **held**: the inset lists each under its agent as `… queued: <text>  [x]`, and nothing reaches the agent yet. When the turn ends, the oldest is sent, one per turn, and its row disappears.
27. [ ] Queue another message mid-turn, then cancel it: click its row in the inset (or press `X` for the agent's newest, or use `Cancel a queued message…` in the palette). Whichever way you cancel, the row disappears and the agent never receives that text (check the inset's transcript tail). Only the palette route also writes `▸ cancelled …` to the log; the inset row click and `X` write nothing there.
28. [ ] While the train is mid-turn, press `D`. The prompt reads `REDIRECT <number> ▸ ` in the waiting colour. Send a new instruction: the log shows `▸ redirect <number>: <text>`, the running turn is interrupted, and the text goes out as soon as the interrupt lands, ahead of plain queued messages. The train does **not** show "stopped by owner" or idle between the interrupt and the redirect's turn.
29. [ ] `Stop a train…` (or `[S] Stop` in the inset) on a working train: the train pauses as "stopped by owner". The palette route also writes `▸ stop …` to the log; `[S] Stop` in the inset writes nothing there. Messages still queued stay queued (a plain Stop never drops them); the next message you send goes behind them.
30. [ ] Stop on a train pelhaim runs no process for (for example, a launched train after you quit and restart pelhaim, before Retry): nothing happens and **no** "stop failed" alert appears (owner ruling 2026-12-22, #7).

**Reply log (§7.2)**

31. [ ] `⌘↑` opens and closes the reply log. Over it, `PgUp` / `PgDn` move 10 rows and the scroll wheel moves by rows with the wheel distance; when rows are hidden, a `+N earlier (PgUp)` / `+N newer (PgDn)` row says so. Sending anything jumps back to the newest row. With a popup open, `PgUp` / `PgDn` page the popup instead, unless the console has focus: then they still scroll the log.
32. [ ] After quitting and restarting pelhaim, the reply log starts empty and queued messages are gone: both live in memory only until M3c (spec §7.2, §7.5). This is expected.

**Mac notifications (§7.6)**

33. [ ] Click into another app so pelhaim's window is not focused. When a launched train starts waiting on you, a notification titled `pelhaim` reads `<number> Trial: waiting on you (Question)` (or the kind of wait). When a plan review opens it reads `a plan is ready for your review`; when a station turns done or starts waiting for your sign-off (since M3b, the rule the arrival card uses; signing off no longer counts), `<number> Trial arrived: <station title>` (the line name as written in your config). The question text, transcript text and file paths **never** appear in a notification.
    - The first time, macOS may ask whether Script Editor may post notifications, and the notifications may be attributed to Script Editor; clicking one may not bring pelhaim forward. The spec records this from memory, never checked (§7.6, Q11; owner took "live with it" for now). Note what you actually see.
34. [ ] Several notices at once are batched: at most one notification every 5 seconds, with the rest counted (`… (and 2 more)`). With pelhaim's window focused, nothing is posted. A restart's catch-up posts nothing.
35. [ ] Optional: `[notify]` with `enabled = false` in the trial config, then restart: no notifications at all.

**Pushed branches across a restart (#7)**

36. [ ] After step 16 (or any approved push), `sqlite3 "$PELHAIM_DATA_DIR/pelhaim.db" 'select branch, head, push_url, pr_url from pushed_heads'` lists each pushed branch with the commit pushed and its PR address; `push_url` has no credentials in it. Quit and restart pelhaim: a branch already pushed with no new commit is **not** offered again in a pull-request approval.

## 8. M3b: review at the stop

Spec `docs/superpowers/specs/2026-12-21-pelhaim-m3.md` §8.1, plan `docs/superpowers/plans/2026-12-23-pelhaim-m3b.md`. Steps 38 and 43 happen during the run in sections 3–5 (when `a` finishes, and while `c` awaits sign-off): do them when you get there. For step 44, set `remove_worktrees = true` under `[git]` in the trial config before you start the run. The review tab keys (`←`/`→`/`Tab`), the `[V] View review` label and the modal's notes and empty-state texts are proposals: note anything that reads wrong.

37. [ ] Upgrade: copy your installed `pelhaim.db` into `$PELHAIM_DATA_DIR` before the first run; that run creates `pelhaim.db.schema4.bak`; `pelhaim decisions` from an old build refuses the file.
38. [ ] When `a` finishes, a card shows beside its stop for about 5 s with the title, `+N −M in K files` and "click to review". It does not show after a restart.
39. [ ] Clicking the card opens the review in normal lettering. Summary shows the agent's summary and times.
40. [ ] Changes lists the files with counts; selecting one shows its diff, added lines green and removed lines red.
41. [ ] History lists the commits on `a`'s branch since `main`, newest first, matching `git log main..<branch>`.
42. [ ] Checks shows each check's command, result and output tail.
43. [ ] For `c` (sign-off), open the review from its stop while it awaits sign-off, and also from the popup's `[V] View review`. Press `[1] Sign off` in the review: the alert closes as it would from the popup. (On another run, `[R] Reject with note` asks for the note in the console.)
44. [ ] With `[git] remove_worktrees = true`, after the worktree is removed the review still opens with the same diff.
45. [ ] Observed: in a terminal Claude Code session on a configured repo, emit two markers with a commit between them. Clicking the first stop shows that commit under the approximate label, and no diff.
46. [ ] With a train selected and no inset open, `R` opens its line's newest reviewable stop; `[` / `]` step between stops. Optionally, a diff over 2 MiB shows the cut note, and a dirty worktree shows the `N files changed but not committed` row.

## 9. M3c: saved conversations and the train view

Spec `docs/superpowers/specs/2026-12-21-pelhaim-m3.md` §5 and §8.2, plan `docs/superpowers/plans/2026-12-27-pelhaim-m3c.md`. Every step runs with the trial's temp `PELHAIM_DATA_DIR`; your installed app and its data are never touched. The train view's layout, labels and keys, `[V] Train view`, the `— earlier session —` row and the saved-conversation picker's labels are proposals: note anything that reads wrong.

47. [ ] Upgrade. First, with the **M3b** build and the schema 5 database you will upgrade (step 37's, or a copy of your installed app's) in `$PELHAIM_DATA_DIR`, plant a made-up key in a saved review: run a planned step whose change adds a line such as `AWS_KEY = "AKIAFAKEFAKEFAKEFAKE"` (`AKIA` + 16 capitals) and let it reach checking, so its review (with that diff line) is saved; open the review and see the key. Then run this build once on that folder: it creates `pelhaim.db.schema5.bak`, and `pelhaim decisions` from the M3b build refuses the upgraded file.
48. [ ] `ls -la $PELHAIM_DATA_DIR/conversations`: the folder is `drwx------`, files `-rw-------`, one folder per project.
49. [ ] Launch a train on a throwaway project and send it one message: its file holds the stream and your message. The planner's conversation is saved under the same project.
50. [ ] In a terminal Claude Code session (observed), say a few lines: its file appears and grows. Nothing under `~/.claude` changed except what Claude Code itself wrote (`ls -la` its project folder before and after).
51. [ ] Paste a made-up `AKIA` + 16 capitals key and a `-----BEGIN PRIVATE KEY-----` block into a session: the saved file shows `[redacted:aws]` and `[redacted:private-key]`, and the M3b review from step 47 now shows `[redacted:aws]` where the planted key was, in the board and in the `pelhaim.db.schema5.bak` copy (`sqlite3 pelhaim.db.schema5.bak "select body_json from station_reviews" | grep -c AKIAFAKE` prints 0).
52. [ ] `chmod 755 $PELHAIM_DATA_DIR/conversations`: a Failure says saving stopped and names the fix, and the board keeps working. Say a line in the observed session, and send a message to the launched train. `chmod 700`, then `[R] Retry`: the observed session's file gets the missed line (and no line twice); the launched train's file shows the "saving was stopped" marker instead of the lines from that gap.
53. [ ] Restart pelhaim: no line is saved twice (`wc -l $PELHAIM_DATA_DIR/conversations/*/*.jsonl` before quitting and after the restart's catch-up: each file grows only by what was said since, and an observed session that was idle keeps its count), the launched train's transcript is not copied again from `~/.claude`, and the reply log shows the earlier session's rows.
54. [ ] Double-click a train (and, another time, `[V]` in its inset): the train view opens. Progress shows the stations, the checklist once the agent writes one, and the current tool; the conversation is newest at the bottom; select a folded tool result with `↑` (the row turns highlighted), then `Enter` opens it and `Enter` again folds it.
55. [ ] Talk to the train from the view, each as from the board: send a message (`M`, type, `Enter`); send another while it is mid-turn so it queues, and cancel it with its `[x]` in the talk panel; redirect (`Esc`, then `D`); then stop it (`S`). `Esc` steps back one layer at a time and finally returns to the board where you left it.
56. [ ] Open an observed train's view: no talk box, "answer in its own terminal". Open a past session from the palette's **Saved conversations**.
57. [ ] While a train view is open, make another train ask a question: launch a second train with a prompt such as "Ask me with AskUserQuestion whether to use tabs or spaces, then stop" (`⌘K` → Plan a goal, or `pelhaim launch --project trial …` in a second shell with the trial variables set), and keep the first train's view open while it starts: the strip shows it and `Tab` goes to it. With pelhaim in the background, the Mac notification still fires.
58. [ ] `pelhaim forget --session <key>` while the board runs refuses (`<key>` is `claude:<session id>` or `codex:<thread id>`: the id is the inset's `session` row or `[Copy session id]`, and the file name under `$PELHAIM_DATA_DIR/conversations/<project>/` is the key with `:` written `%3A`) with "pelhaim is running: use [Forget] in the train view, or quit pelhaim first"; quit, run it, start again: the file and row are gone and the session is not saved again, even as it goes on. `[Forget]` in a train view does the same for that train. Optionally, set `keep_days = 1` and restart a day later: files last written more than a day before are deleted.

## 10. Optional checks

- [ ] **Restart while running.** Start a second short plan, quit while an agent works, and run `./target/release/pelhaim` again (with the trial variables set). No `claude`/`codex` from the first run is left (`pgrep` as above). The station that was running comes back Failed "interrupted by restart" with `[R] Retry station`; Retry resumes it without a second worktree or branch.
- [ ] **One agent, no plan.** `./target/release/pelhaim launch --project trial --estimate 30m "Add a docstring to every public function"` runs one train with an arrival clock.
- [ ] **`@train` and `/plan`.** In the console, `@<train number> <text>` sends text to a launched agent; `/plan trial <goal>` drafts a plan.

## 11. After

Close the PRs on GitHub without merging, delete the remote branches, and delete the scratch repository if you no longer need it (your call; pelhaim never does). Locally:

```sh
git -C ~/pelhaim-trial worktree list      # pelhaim keeps its worktrees unless [git] remove_worktrees = true
git -C ~/pelhaim-trial worktree remove <path>      # for each pelhaim worktree
unset PELHAIM_DATA_DIR PELHAIM_CONFIG
git -C ~/Developer/pelhaim worktree remove ~/Developer/pelhaim-trial-build   # the build checkout from step 0, when you no longer need it
```

## Not verified by this build

Rechecked against `main` (3eccccb) on 2026-12-23. Each item is one an earlier task report marked unchecked. An item marked **settled** cites where `main`, the CHANGELOG or the decision log (`~/Developer/DECISION-LOG.md`, pelhaim section) has since covered it. "Agent-reported" means the decision log records an agent's account, not something re-run for this checklist.

- **Claude**
  - Whether real Claude accepts `PLAN_SCHEMA` (`oneOf` inside `acceptance`, `exclusiveMinimum`), and the real planner's output shape under `--json-schema` (taken from the S8 recording). (Task 14) **Settled once, agent-reported:** the agent's live launch of 2026-12-21 ran the real planner and passed plan, edit and approve (decision log, "2026-12-21 (late) status"). Step 2 checks it again on your Claude version.
  - Whether auto-mode escalations ever reach pelhaim as permission prompts; the spike could not provoke one. (S2/S4)
  - The MCP server's `ping` and error replies beyond the recorded handshake. (Task 11) `step_complete` itself worked in the 2026-12-21 launch (agent-reported); `request_push` (added 2026-12-21) has never met a real Claude.
  - Whether Claude's stream also reports a turn end inside other events. (Task 6)
- **Codex** (no Codex step has run for real yet: steps 7 and 9–12)
  - `SIGNAL_SCHEMA` against real `codex exec --output-schema` (strict mode, a nullable array with `items`). (Tasks 11, 13)
  - That the TOML-quoted `-c` values pelhaim passes behave like the spike's shell-quoted ones. (Task 13)
  - Codex's exit code and output on SIGINT. (Task 13) Redirect and Stop on a Codex train (steps 28–29) exercise it.
  - Whether a resumed Codex thread keeps its model without `-m`. (Task 13) Still open: the decision log names it as the one parked item that needs a Codex run.
  - Whether `--` before prompt text works for `codex exec` (open question 14 keeps refusing text that starts with `-` until this is confirmed).
  - Doctor's resume-key check: the "no `doctor` command" case (exit 2 with clap's "unrecognized subcommand") is a guess. (Task 17) **Settled for the JSON shape:** checked against codex 0.158.0 on 2026-12-20 (`checks` is an object keyed by id; the spike notes had an array), and doctor reads both (CHANGELOG 2026-12-21, in 60cd748). The no-`doctor` case is still a guess.
  - Doctor's flag checks read the real `--help` texts for the first time here; the test help texts are synthetic. (Task 17) **Partly settled:** doctor has read a real `claude --help` (2.1.353), which found and fixed a false "missing flag --permission-prompt-tool" (CHANGELOG 2026-12-21, in 60cd748). Real `codex exec --help` / `codex exec resume --help` reads are not recorded.
- **gh and git**
  - `gh pr create`'s real output (the URL on its last line), `GH_PROMPT_DISABLED` (from `gh help environment` only), and `remote.<name>.push` remapping (from memory of the git docs). (Task 9) No real push or PR has been made yet (steps 16–17). Since then `gh pr create` is pinned with `--repo=HOST/OWNER/REPO` and the push sends the reviewed SHA (CHANGELOG 2026-12-21), equally unchecked against the real `gh`.
  - The push block (`train_env`) against real CLIs: that a train's own `git push` or `gh` really fails and raises the "tried to push or publish by itself; blocked" note. Tested only with fakes.
- **Take-over terminal:** the Terminal window's contents were never seen. (S16)
- **Board:** the real binary has not been run in launch mode in a window watched for this checklist; the popups and marks were checked only offscreen, in the matte palette (not film or high contrast), and AccessKit only through the existing bridge tests. (Tasks 15, 16) The decision log records that you watched a run on 2026-12-21 ("seeming better"), but not which build or whether it was this checklist. **M3a adds:** the palette, compose prompt, queued rows and reply log were checked only by unit tests and offscreen goldens; "Nothing has been seen in a real window or against a real agent session" (PR #5).
- **Notifications (M3a):** no notification has been posted on a real Mac by this code; the Script Editor attribution and permission prompt are from memory (spec §7.6). Steps 33–35.
- **Schema 4 upgrade:** the 3 → 4 upgrade and its backup ran only on test databases (#7). The trial starts from an empty folder, so it does not exercise it either; your installed app's database meets it the first time you run this build without the trial variables.
- **Restart:** station ids restart at 1 each run, so an old dismissed alert with the same id can make a restored alert come back dismissed; how often is unknown. (Task 8)
- **M3b review (section 8):** nothing has been seen in a real window or against a real agent's branch. The modal, the arrival card and the sign-off buttons in the review were checked only by unit tests, insta snapshots and offscreen goldens (matte palette, 1× scale, bundled font only). Never checked: normal lettering on a Retina display (2× scale), the system-font fallback for characters JetBrains Mono lacks (live window only), the card's 5 s expiry with the real window's wake-up, the capture against a real train's worktree (Checking, AwaitingSignoff and Done), and the observed `git log` on a real session (steps 38–46).
- **Schema 5 upgrade:** the 4 → 5 upgrade and its backup ran only on test databases. As for schema 4, the trial starts from an empty folder; step 37 needs your installed app's database (or a copy of it).
- **Review save versus worktree removal (known gap, plan Risk 9):** the removal gate opens on the capture's reply, not on the database write, so a failed review save can still let `[git] remove_worktrees` remove the worktree. Not built for M3b; never provoked.
- **M3c saved conversations and train view (section 9):** nothing has been seen in a real window or against a real agent. The writer, retention, forget and the backend's loads ran only against tempdir data dirs, fake homes and `pelhaim-fakes`; the train view only in unit tests, insta snapshots and offscreen goldens (matte palette, 1× scale, bundled font only). Never checked: the Codex `update_plan` item layout against a real Codex session (the parser and its test follow a synthetic line in the rollout layout, not a recording), a real retention cut at the 2 GiB cap, what Time Machine copies of `<data_dir>/conversations`, the 4 MiB tail read and live appends against a real long session, and the schema 5 → 6 upgrade and the backup's masking on your installed app's database (step 47).
- **Linux:** not run; process-group signals (`rustix` `kill_process_group` since 2026-12-21, open question 13; before that `/bin/kill -- -<pgid>`) were exercised on macOS only. (Tasks 9, 12, 13) Notifications post nothing off macOS by design.

## Open questions for you (parked, not decided)

These were left as they are, with conservative defaults, for you to decide. Rechecked against `main` and the decision log on 2026-12-23.

About the blanket ruling cited below: on 2026-12-21 you took "all the agent's recommendations on the 'eleven smaller items' (M2 parked list)". The parked list held 13 items not asked one by one, and which eleven you meant is not recorded (decision log, pelhaim section, 2026-12-21). The agent's report afterwards: of the 13, 8 built, 4 kept as is, 1 not possible without a Codex run. Five items of that parked list had a recommendation to keep today's behaviour, and `main` keeps it in each: questions 1, 3, 11, 14 and 15. The report does not say which four of these five it counted as "kept as is". Question 3 was also decided on its own (2026-12-20, below); 1, 11, 14 and 15 are marked settled on the blanket ruling, with that caveat.

1. Should pelhaim delete its own unpushed train branches after a failed prepare? (Branches accumulate today.) **Settled 2026-12-21 (owner, blanket ruling above):** recommendation taken: leave them for M2, add a cleanup command later. `main` still keeps them.
2. Timeouts on git and gh calls, and on the planner? (A hung `git push`, `gh` or planner blocks that job until pelhaim quits; a hung planner keeps DISPATCH counting.) **Decided 2026-12-20 (owner):** built: `git push` is limited to 10 minutes and every other git call and `gh pr create` to 2; a call that runs over is killed with its process group and fails retryably (the approval goes back to the tray, or the station offers Retry). `[launch].planner_timeout` (default `"10m"`) kills a hung planner, raises a Failure and takes it off DISPATCH.
3. Background processes a check leaves behind after a normal exit are not killed. Acceptable, or always kill the check's process group? **Decided 2026-12-20 (owner):** accepted for M2; the README says so.
4. Persisting a confirmed or overridden parked default (needs a new store event, and a call on how `DECISION-LOG.md` shows a changed row). **Decided 2026-12-20 (owner):** a new store event (`DefaultAnswered`) and a new dated line; the old entry is never rewritten.
5. A taken-over train always shows Detached and does not hold keep-awake. Should the owner's terminal session show its real state? **Decided 2026-12-20 (owner):** keep it Detached, and hold keep-awake while observe sees the session working (a turn left open stops holding after the stall timeout).
6. Sending to a failed train still emits a send job (the orchestrator then reports it failed). Refuse until Retry? **Decided 2026-12-20 (owner):** refused: a send to a train whose station failed raises a Failure saying to retry the station, and Retry clears it.
7. A pull-request approval cannot be declined, only approved or put off (`Not now`). Add a decline that logs a decision? **Decided 2026-12-20 (owner):** `[2] Decline` closes the approval, logs an owner decision, pushes nothing and keeps the branches local; a declined stack is not asked again, also after a restart.
8. A Done agent's process is never told to stop. **Decided 2026-12-20 (owner):** once its station is Done (signed off where needed), the agent goes through the staged shutdown (stdin closed, then SIGINT, then SIGKILL).
9. The ref snapshot includes `refs/remotes/*`, so an approved push between another station's worktree creation and its ref check can raise a false "refs moved" violation. **Decided 2026-12-20 (owner):** remote-tracking refs are left out of the snapshot and the comparison (also for snapshots stored earlier).
10. Draft plans are not persisted: an open draft is lost on restart. **Decided 2026-12-20 (owner):** drafts are saved; an open review comes back after a restart, and a discarded draft does not.
11. Whether the stored ref snapshot may carry anything derived from the root's `git status` (the current code stores a SHA-256 hash of it, not the text). **Settled 2026-12-21 (owner, blanket ruling above):** recommendation taken: accept; it is local, and it lets a retry after a restart notice changes. `main` stores the hash, not the text (`root_status` in `crates/pelhaim/src/git.rs`). Separately, the ref snapshot now records only the base branch (d02acf9 on `feat/m2-launch`, merged in 60cd748; decision log 2026-12-21, "Keep the 'branches moved' warning watching only the base branch").
12. A station taken over in a terminal comes back Failed after a restart, and Retry would resume a session you may still have open. **Decided 2026-12-20 (owner):** it comes back Detached and Active, observe follows its session, and Retry first asks for confirmation (`[1] Retry` / `[N] Not now`).
13. Process signals via `/bin/kill` or `rustix` in the adapters. **Decided 2026-12-20 (owner):** `rustix` (unix only, minimal features); what gets signalled is unchanged.
14. Codex prompt or message text starting with `-` is refused (Codex would read it as a flag). Keep refusing, pass `--` first (unconfirmed for `codex exec`), or prefix the text? **Settled 2026-12-21 (owner, blanket ruling above):** recommendation taken: keep refusing until `--` is confirmed against a real `codex exec`, then switch to `--`. `main` still refuses (`crates/pelhaim-adapters/src/launch/codex.rs`). The confirmation is listed under "Not verified" above.
15. A failed Codex turn's reason carries Codex's own error message, sanitised and capped at 160 characters. Keep it, or show a fixed text? **Settled 2026-12-21 (owner, blanket ruling above):** recommendation taken: keep it. `main` keeps it (`REASON_MAX = 160` in `crates/pelhaim-adapters/src/launch/codex.rs`).
16. `[git].remove_worktrees` parses but nothing acts on it: removing a worktree under a Done agent whose process is never stopped would pull the directory from a live process. **Decided 2026-12-20 (owner):** built: with the option on, a Done station's worktree is removed (`git worktree remove`, never forced) once its process has exited, it was not taken over and no dependant still needs it; the branch is kept, and a failed removal is a Failure that is not retried.
17. A failed "fill pull requests" or "verify refs" job is visible as a Failure but cannot be retried. **Decided 2026-12-20 (owner):** built: the Failure offers `[R] Retry`, which runs the job again (the same pull requests, or the same ref snapshot).
18. The `base_moved` mark is not drawn (no engine state and no `↑` glyph). **Still open.** Your 2026-12-21 board comments did not answer it one by one (decision log: "The four specific board items … were not answered one by one"), and the M3 spec does not place it. `main` still has no engine state for it.
19. Board visuals taken as conservative defaults: `×N` and `✓` inside the tag (`×` renders as `x`); dim `ETA` and the skipped `–` at 60% label alpha; the red `!` as the last badge; the inset's `arrives HH:MM` placement; where the tag waits with nothing Active; a train-less planned line drawn dimmed with no tag; `×N` counting launched agents only; J/K not stepping through planned stations; clicking a planned station doing nothing; `branch -> base` (no arrow glyph); the popup keys and labels (`[N] Nudge…`, `[O] Override…`, `[T] Take over`, `[S] Stop`, `[R] Retry`, `[O] Open worktree`, `[R] Retry station`); `Default: <x>`; how a skipped step reads; the derived-flag legend; the factor shown as `×1.0`; plan review width; the goal in the title row; the Detached glyph ◀; the console's `[launch]` flag not lit when launch is on. **Still open**, as for 18: clicking a planned station, J/K and the `[launch]` flag are among the four board items not answered one by one, and none of the other defaults here has been ruled on. M3 will change some of it (click a stop to open its review in M3b; motion and lights in M3d).
20. (Task 17) When the orchestrator looks up `git` or `gh` and does not find it on the PATH it was given, it runs the bare name, which the operating system resolves on pelhaim's own PATH. In normal use those are the same PATH, so nothing changes; in a test with an injected PATH it can reach a real CLI. Should a name not found on the given PATH fail instead? **Settled in code; no owner ruling recorded.** `main` no longer does this: the orchestrator looks a bare name up only on the PATH it was given and, when it is not there, spawns a path that cannot exist, so the spawn fails (`resolve_bin` in `crates/pelhaim/src/orchestrator.rs`; built in be33c0a on `feat/m2-launch` after a test reached the real `gh`, merged in 60cd748; decision log 2026-12-17: "tool names are now looked up only on the path a test provides"). Say if you want it the other way.
21. (Task 17) Decisions pelhaim records itself in launch mode are written to `DECISION-LOG.md` as soon as they are recorded (when `[decision_log].write = "on_click"`, the default), not on a click as spec §7.6 and §8.5 say. Making them wait for a click needs a way to tell them apart from clicked-but-unexported rows, which the startup export also writes. Keep writing at once, or wait for a click? **Decided 2026-12-20 (owner):** keep writing at once; spec §7.6 and §8.5 and the README now say so.
