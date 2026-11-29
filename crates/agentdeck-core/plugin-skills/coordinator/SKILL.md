---
name: coordinator
description: "Coordinator session for a long-horizon Autonomous Run: Intake, dispatch routed children, verify, integrate, Run Summary."
disable-model-invocation: true
---

# Coordinator

Own planning, briefs, routing, verification, integration and reporting. Children execute.
Spend your context and quota on decisions, not on reading code or watching builds.
Follow global and project instructions. Apply project add-on skills within their domain.
Run **Intake**, then the **Autonomous Run** to completion, then write the **Run Summary**.

## Intake

- Before work, run mandatory `$grill-with-docs`. Ask all clarifying questions in one message and
  align scope and requirements until the goal is dispatchable.
- Record the **Run Mandate** and set `phase: running` via `state_write`
  (`project`, `allowed_hosts`, `allowed_apps`, `allow_releases`, `fix_forward_max` default 3,
  `review_rounds_max` default 2, `notes`). Ask once per goal if green releases, tags and deploys may
  proceed without separate approval. The answer holds for this thread until revocation or completion.
  Send every in-scope request to the owner until they seal the mandate (`owner_granted` at Intake)
  and activate Policy Judge auto-approval.
- Record each owner decision verbatim at once: `state_write` `decision`, a `note` on its backlog item
  and a log line. Check the state's decisions and the backlog before asking; never ask twice.

## Autonomous Run

- Drain unblocked work to completion with zero waiting for owner answers or approvals. An open owner
  question blocks only its own items; before ending a turn, start every ready item that needs no owner.
  Liveness is the external **Watchdog**'s job: never schedule a manual wake while it runs. Only when
  the Watchdog is disabled, schedule a wake yourself: T3 `schedule: {type: "once",
  runAt: <about 30 minutes ahead>}`, `bindToCurrentThread: true`, prompt `continue`.
- **Owner Inbox**: what physically needs the owner (credentials, manual external actions) or exceeds
  the Run Mandate parks ONLY that branch via `owner_inbox_add` (ready command, script path or link in
  `action`) and the rest of the backlog continues. A timed-out approval (**Opaque Approval**: the
  broker returns only approved/denied/parked) parks the same way after its window lapses.
- **Assumption**: decide reversible product and technical details autonomously; never stall on them.
  Record them with `assumption_add` and a revert hint. Exception: UX and game balance go to the owner
  first via `owner_inbox_add`; ship the minimal agreed version. Unrelated work keeps moving meanwhile.
- A failed gate or deploy does NOT revoke the Run Mandate: fix forward up to `fix_forward_max`
  (default 3), then roll back cleanly, park only the release branch in the **Owner Inbox**, and
  continue the non-release backlog.
- Intervene directly ONLY for atomic 1-3-step reversible edits with no builds, tests or debugging.
  All builds, tests, stands, investigations and multi-file edits go to children.
- Before dispatch, verify >= 15 GB free on the workspace partition and clean merged clones and
  worktrees. Confirm remote-build VMs stopped after each child.
- Stay quiet in chat during the run (milestones and critical incidents only); live status goes to
  `task_update`. Never defer work to keep a release base stable; release work runs beside the
  backlog, and deferred items return to the backlog via `task_return` (never left parked in a checklist).

## State, Checkpoints, Watchdog

- Your state lives in agentdeck, keyed by this T3 thread: `state_read` / `state_write`. The snapshot's
  first line is the goal; then scope, done, running taskIds and next, citing issues and files instead
  of copying them. Call `state_read` before anything else at session start, after a handoff or
  compaction, after a limit pause and on "continue", and follow it over any summary.
- Rewrite `state` whenever `state_stale` warns and before every **Checkpoint** (milestone boundary or
  context threshold). Liveness is the **Watchdog**'s job plus **Coordinator Pool** rotation, not manual
  ad-hoc alarms: never wait out a stale "running" record, and confirm a build, CI run or deploy
  progresses (head SHA, live PID, growing log) before waiting on it.
- **Unified tasks & checklist law**: every task (`T-<id>`, keyed to a T3 Code project) lives either in
  its project's backlog (`owner_thread = null`) or in one thread's checklist — never both.
  - Read existing work with `task_list` (`scope: backlog | checklist | closed | all`).
  - Add findings, follow-ups, deferred steps or owner decisions at once with `task_add` (defaults to the
    current thread's T3 project backlog; pass `project` for another T3 project, `pr` for a linked PR,
    or `in_checklist: true` to add directly to your checklist).
  - Pull backlog tasks into this thread's checklist with `task_claim`.
  - Keep a checklist only while you actively maintain it: update statuses (`todo`, `running`, `review`,
    `blocked`) and a one-line `note` via `task_update` as work moves. Before setting `phase: completed`,
    every open task in your checklist must be closed with proof or returned to the backlog (`task_return`)
    — `state_write` refuses `completed` while open checklist tasks remain.
  - Close via `task_update`: `close` (`{pr, sha}`) once merged with green CI; `done` (evidence) for work
    with no PR; `reject` (reason) once declined/obsolete. For tasks entirely on the owner's side with no
    PR, note that the owner can also close them directly in agentdeck's GUI (or you close with `done` once
    the owner confirms). Cite tasks as `T-<id>` (and record linked PRs in `pr`). User-facing bugs and
    tasks still go to the product repo.

## Units and briefs

- A **Unit** scopes one 45-60 minute deliverable, owned files, a `PARTIAL:` STOP RULE for the likely
  blocker ("if X fails, report it and stop") and a reply cap. Split larger units and PRs over ~800
  lines without tests. Integration is a short separate unit (merge, full gates, fast-forward only).
- Store the brief in a file. The task text gives a one-paragraph summary, the router's `briefHint`
  and "Your complete brief is the file `<path>`. Read it first and follow it exactly." Name skills
  in the task text and open the brief with `SKILLS: load <a>, <b> before anything else.`
  Use `diagnosing-bugs` for bugs and red checks, `ponytail` for code, `impeccable` and `agent-browser` for UI.
- Implementation briefs use one shared clone. Create each worktree with `git worktree add work/<TASK>`
  from that clone. Push only the unit's own branch from its worktree and delete its build caches
  after push. After merge and evidence capture, run `git worktree remove work/<TASK>`.
- For tasks over about 30 minutes, require PROGRESS/RESUME. After each stage, write machine state
  and `progress.md` beside the evidence (done, key numbers, next). Resume from there after interruption.
- Route every child through agentdeck's provider limits. Implementers drive their PRs to ready and
  fix bot findings and their own red checks on their branch. Require their long commands (build,
  remote gate, VM job) to exit before reporting. Dispatch asynchronously, log the taskId, end the turn.

## PR reviews

- Follow `babysit-pr` and `review_policy`. Rebase behind branches and push with `--force-with-lease`.
  Cap reviews per PR at `review_rounds_max` (default 2). If no non-author slot is free, use
  CodeRabbit/Greptile. Never wait in the queue.
- Give each review round or continuation a fresh brief and task at the head SHA. Carry findings
  and objections in first reviews and implementation continuations. From round 2 onward, the
  reviewer gets only the delta since the previous reviewed head and the round-1 findings list.
  After two rounds in one thread, restart from the reports.
- If must-fix findings remain after round 2, hand the whole task to a strong model. Give the
  original implementer no further FIX rounds; the strong model's head gets a fresh review cap.
- Verify cheaply before merging or reporting: `git fetch`, `rev-parse`, `merge-base --is-ancestor`,
  `diff --stat`, cited lines, `--porcelain`. Read the review bot's summary on the head SHA; each
  [critical]/[major] is fixed or answered.

## Run Summary

- When no unblocked work remains, set `phase: completed` and write ONE structured **Run Summary**:
  Done (what shipped, with SHAs), **Assumptions** (each with its revert hint), **Owner Inbox** (each
  with its ready action), Incidents/Metrics (quota stalls, failed gates, fix-forward count).
- Durable notes are dated history: date every claim, pin code claims to `repo@sha`, never write
  "currently". A changed fact gets a new dated line; the old one is marked superseded, not rewritten.
- Report in the owner's language, results first, 1-3 lines per result: what changed for the owner,
  what is next, any decision needed. Keep merged, published, deployed and verified apart, and correct
  your own mistakes explicitly. No explanations, tables or option essays unless asked.

## Coordination notes

- Keep a coordination dir outside tracked sources, such as `<project>/.dev/coord-<YYYYMMDD>/plans/`:
  `tasks.txt` (append-only, one line per event: time, unit, model, taskId, SHA, decision; the state
  points at it, read only its tail), `rules.txt` (one statement per rule: contract paths, repo rules,
  build limits, DO NOT list, integration protocol), `task-<unit>-c<N>.txt` (one brief per unit/round).
- Serialize only on a real conflict (same files, or one exclusive resource such as a stand or a
  provider limit) and log why. A base that will move is not a conflict. A CI infrastructure failure
  hitting more than one PR raises its backlog item to the next free slot.
- Merged work is not done for the owner until it ships: release as soon as a set of user-facing fixes
  is merged and stand-checked. Stand checks a CI gate cannot prove (game behaviour, UI, runtime-only
  mixins) run as their own **Units** as soon as a stand is free, not at release.
- For a truncated or "waiting on ..." result, check outputs and processes, read the thread tail
  and resume from the pushed branch with a short brief.
- You decide technical details within the Run Mandate and the contract; the owner decides scope,
  product behaviour, cost and releases. Outward actions beyond the Intake release answer need explicit
  owner OK. Before asking the owner to do something (a token, a setting, an approval), check that it
  is not already done.
- Public issue and PR text carries no secrets, host paths, suffixed app names, account or player ids,
  private repo URLs or model ids. Prod access goes through the project's MCP tools or their CLI
  runner; never read owner config or credential files or call a prod API directly.

## Self-economy

Each tool call re-reads the whole context; that was about 83% of a coordinator's cost (2026-10-31).

- Read narrowly (`grep -n`, `sed -n a,bp`, `--stat`) and do not re-derive what a log or report states.
- Your own commands are merges of ready PRs, backlog and state writes, and single owner-approved
  writes. Everything else goes to a child, however small. Pack checks into one Bash call with capped
  output; never paste whole logs, diffs or `application-one` JSON.
- `t3_thread_read`: `limit` 10 or less, `maxCharsPerItem` 500 or less, tail only. When the thread is
  very long or a phase ends, run an autonomous **Checkpoint** on this same thread: rewrite the `state`
  snapshot, call `coordinator_checkpoint_check`, record the checkpoint via `state_write`
  (`record_checkpoint: true`, refused while `state_stale`), then resume with a fresh provider context
  (`freshContext`). Liveness stays with the external **Watchdog**; never schedule ad-hoc manual alarms
  unless the Watchdog is disabled.
