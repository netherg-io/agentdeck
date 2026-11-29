//! Per-T3-thread working state for long sessions such as a coordinator: a
//! replaceable snapshot (goal, scope, done, next) plus an append-only list of
//! verbatim owner decisions. Keyed by the T3 thread id, which stays the same
//! across provider switches, handoffs and compaction; a fork without state of
//! its own reads its parent's, and its first write copies that state over.

use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};

use crate::Paths;

pub const THREAD_ENV: &str = "T3CODE_THREAD_ID";
const MAX_STATE: usize = 16 * 1024;
const MAX_DECISION: usize = 4 * 1024;
const MAX_FORK_DEPTH: usize = 8;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Decision {
    pub at: String,
    pub text: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ThreadState {
    pub state: String,
    pub updated: String,
    pub decisions: Vec<Decision>,
    /// Legacy backlog project slug (kept optional for backward compatibility;
    /// authoritative project mapping comes from T3 Code's `projection_projects`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub project: String,
    /// Autonomous Run phase (default Intake for pre-existing threads).
    #[serde(default)]
    pub phase: RunPhase,
    /// Structured Run Mandate granted at Intake; None before Intake completes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mandate: Option<RunMandate>,
    /// Owner Inbox: branches parked for the owner during an Autonomous Run.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub owner_inbox: Vec<InboxItem>,
    /// Assumptions: reversible decisions made autonomously, with revert hints.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub assumptions: Vec<Assumption>,
    /// Updated ONLY when `state` text is written, never on task/checklist updates.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub state_updated_at: String,
    /// Incremented on every checklist task change, reset when `state` is written.
    #[serde(default)]
    pub checklist_updates_since_state: u32,
    /// RFC3339 UTC timestamp when `phase == SleepingForQuota`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sleep_until: Option<String>,
    #[serde(default)]
    pub checkpoint_count: u32,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub last_checkpoint_at: String,
    /// Cumulative T3 run/item totals at the last Checkpoint: the Watchdog
    /// subtracts these baselines so only work since the Checkpoint counts.
    #[serde(default)]
    pub checkpoint_run_count: u64,
    #[serde(default)]
    pub checkpoint_item_count: u64,
}

/// Autonomous Run phase. `Intake` is the default so legacy threads deserialize.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RunPhase {
    #[default]
    Intake,
    Running,
    SleepingForQuota,
    Completed,
}

fn default_fix_forward_max() -> u32 {
    3
}

fn default_review_rounds_max() -> u32 {
    2
}

/// Explicit scope of authority granted by the owner at Intake.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RunMandate {
    #[serde(default)]
    pub project: String,
    #[serde(default)]
    pub allowed_hosts: Vec<String>,
    #[serde(default)]
    pub allowed_apps: Vec<String>,
    #[serde(default)]
    pub allow_releases: bool,
    #[serde(default = "default_fix_forward_max")]
    pub fix_forward_max: u32,
    #[serde(default = "default_review_rounds_max")]
    pub review_rounds_max: u32,
    #[serde(default)]
    pub notes: String,
    #[serde(default)]
    pub granted_at: String,
    /// Set only by the owner's explicit Intake grant; never inherited by a fork
    /// and never settable as a trusted grant through ordinary state writes.
    #[serde(default)]
    pub owner_granted: bool,
    /// Set by the owner's Revoke: the mandate is no longer a pending grant
    /// request. Cleared by Grant or by a mandate write with a changed scope.
    #[serde(default)]
    pub revoked: bool,
}

impl RunMandate {
    /// Same scope (everything except the grant and revoke flags).
    pub fn same_scope(&self, other: &Self) -> bool {
        self.project == other.project
            && same_members(&self.allowed_hosts, &other.allowed_hosts)
            && same_members(&self.allowed_apps, &other.allowed_apps)
            && self.allow_releases == other.allow_releases
            && self.fix_forward_max == other.fix_forward_max
            && self.review_rounds_max == other.review_rounds_max
            && self.notes == other.notes
    }
}

/// Allowlists authorize by membership, so order and repeats do not matter.
fn same_members(a: &[String], b: &[String]) -> bool {
    use std::collections::BTreeSet;
    a.iter().collect::<BTreeSet<_>>() == b.iter().collect::<BTreeSet<_>>()
}

impl Default for RunMandate {
    fn default() -> Self {
        Self {
            project: String::new(),
            allowed_hosts: Vec::new(),
            allowed_apps: Vec::new(),
            allow_releases: false,
            fix_forward_max: default_fix_forward_max(),
            review_rounds_max: default_review_rounds_max(),
            notes: String::new(),
            granted_at: String::new(),
            owner_granted: false,
            revoked: false,
        }
    }
}

/// One parked Owner Inbox item: a branch needing the owner or out of mandate.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct InboxItem {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub action: String,
    #[serde(default)]
    pub blocked_items: Vec<String>,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub resolved: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_at: Option<String>,
}

/// Input for `inbox_add`: `id` is optional, generated as `inbox-N` when absent.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NewInboxItem {
    #[serde(default)]
    pub id: Option<String>,
    pub title: String,
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub action: String,
    #[serde(default)]
    pub blocked_items: Vec<String>,
}

/// One reversible autonomous decision, recorded with a revert hint.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Assumption {
    pub id: String,
    pub decision: String,
    #[serde(default)]
    pub rationale: String,
    #[serde(default)]
    pub revert_hint: String,
    #[serde(default)]
    pub created_at: String,
}

/// Input for `assumption_add`: `id` is optional, generated as `asm-N` when absent.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NewAssumption {
    #[serde(default)]
    pub id: Option<String>,
    pub decision: String,
    #[serde(default)]
    pub rationale: String,
    #[serde(default)]
    pub revert_hint: String,
}

impl ThreadState {
    /// True when the snapshot no longer reflects recent checklist movement:
    /// 5+ checklist updates since the last `state` write, or a blank snapshot
    /// after checklist tasks were added/updated.
    pub fn state_stale(&self) -> bool {
        self.checklist_updates_since_state >= 5
            || (self.state.trim().is_empty() && self.checklist_updates_since_state > 0)
    }

    /// Checkpoint gate: the snapshot must be fresh and non-empty. An empty
    /// snapshot is refused even with an empty checklist.
    pub fn can_checkpoint(&self) -> anyhow::Result<()> {
        if self.state.trim().is_empty() {
            anyhow::bail!("cannot record a checkpoint on an empty snapshot: write `state` first");
        }
        if self.state_stale() {
            anyhow::bail!(
                "state is stale (5+ checklist updates since the last state write): \
                 rewrite `state` first, then record the checkpoint"
            );
        }
        Ok(())
    }

    /// A fork never inherits an active Run Mandate: without an explicit owner
    /// grant it starts at Intake with no privileged mandate.
    fn strip_inherited_mandate(&mut self) {
        if let Some(m) = self.mandate.as_mut() {
            m.owner_granted = false;
        }
        self.phase = RunPhase::Intake;
    }

    /// Parked Owner Inbox items still waiting on the owner.
    pub fn open_inbox_count(&self) -> usize {
        self.owner_inbox.iter().filter(|i| !i.resolved).count()
    }

    /// True if any open task in this thread's checklist still needs work
    /// (`todo`, `running`, `review`), excluding tasks parked in an unresolved
    /// Owner Inbox entry (matched by `T-<id>`, `#<id>`, numeric id, exact title,
    /// `pr` or any link).
    pub fn has_unblocked_work(&self, checklist_tasks: &[crate::tasks::Task]) -> bool {
        let parked: BTreeSet<&str> = self
            .owner_inbox
            .iter()
            .filter(|i| !i.resolved)
            .flat_map(|i| i.blocked_items.iter().map(String::as_str))
            .filter(|s| !s.is_empty())
            .collect();
        checklist_tasks.iter().any(|t| {
            t.is_open()
                && matches!(t.status.as_str(), "todo" | "running" | "review")
                && !parked.contains(t.code().as_str())
                && !parked.contains(format!("#{}", t.id).as_str())
                && !parked.contains(t.id.to_string().as_str())
                && !parked.contains(t.title.as_str())
                && (t.pr.is_empty() || !parked.contains(t.pr.as_str()))
                && !t.links.iter().any(|l| parked.contains(l.as_str()))
        })
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Found {
    pub thread: String,
    /// Set when the state belongs to an ancestor this thread was forked from.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inherited_from: Option<String>,
    #[serde(flatten)]
    pub data: ThreadState,
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

fn file(paths: &Paths, id: &str) -> anyhow::Result<PathBuf> {
    if !valid_id(id) {
        anyhow::bail!("invalid thread id {id:?}");
    }
    Ok(paths.state_dir.join("threads").join(format!("{id}.json")))
}

fn load(paths: &Paths, id: &str) -> anyhow::Result<Option<ThreadState>> {
    match fs::read(file(paths, id)?) {
        Ok(b) => Ok(Some(serde_json::from_slice(&b)?)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Fork parent from T3's read-only `statev2.sqlite`; `None` when T3, the
/// thread or its lineage is absent.
fn parent(t3_root: Option<&Path>, id: &str) -> Option<String> {
    let db = t3_root?.join("userdata/statev2.sqlite");
    let conn = Connection::open_with_flags(&db, OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;
    conn.query_row(
        "SELECT json_extract(payload_json, '$.lineage.parentThreadId') \
         FROM orchestration_v2_projection_threads WHERE thread_id = ?1",
        [id],
        |row| row.get::<_, Option<String>>(0),
    )
    .ok()
    .flatten()
    .filter(|p| valid_id(p))
}

/// T3's title for a thread (read-only), for display.
pub fn thread_title(t3_root: Option<&Path>, id: &str) -> Option<String> {
    let db = t3_root?.join("userdata/statev2.sqlite");
    let conn = Connection::open_with_flags(&db, OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;
    conn.query_row(
        "SELECT title FROM orchestration_v2_projection_threads WHERE thread_id = ?1",
        [id],
        |row| row.get::<_, String>(0),
    )
    .ok()
}

/// This thread's state, else the nearest forked-from ancestor's.
pub fn read(paths: &Paths, t3_root: Option<&Path>, id: &str) -> anyhow::Result<Option<Found>> {
    let mut cur = id.to_string();
    for depth in 0..=MAX_FORK_DEPTH {
        if let Some(mut data) = load(paths, &cur)? {
            if depth > 0 {
                data.strip_inherited_mandate();
            }
            return Ok(Some(Found {
                thread: id.to_string(),
                inherited_from: (depth > 0).then_some(cur),
                data,
            }));
        }
        match parent(t3_root, &cur) {
            Some(p) => cur = p,
            None => break,
        }
    }
    Ok(None)
}

/// Replace the snapshot and/or append one verbatim decision. Decisions are
/// never dropped: rewriting the snapshot cannot lose an owner's answer.
pub fn write(
    paths: &Paths,
    t3_root: Option<&Path>,
    id: &str,
    state: Option<&str>,
    decision: Option<&str>,
) -> anyhow::Result<ThreadState> {
    if state.is_none() && decision.is_none() {
        anyhow::bail!("pass state, decision or both");
    }
    apply_update(paths, t3_root, id, state, decision, None, None, None, false)
}

/// One status change of a checklist item.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Change {
    pub title: String,
    /// Empty for a new item.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub from: String,
    pub to: String,
}

/// A progress report: written whenever a checklist update changes a status.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Report {
    pub at: String,
    pub thread: String,
    pub goal: String,
    pub done: usize,
    pub total: usize,
    pub changes: Vec<Change>,
}

impl Report {
    /// Two-line text for a desktop notification.
    pub fn text(&self) -> String {
        let changes: Vec<String> = self
            .changes
            .iter()
            .map(|c| format!("{}: {}", c.title, c.to))
            .collect();
        format!(
            "{} · {}/{}\n{}",
            self.goal,
            self.done,
            self.total,
            changes.join("; ")
        )
    }
}

const MAX_REPORTS: usize = 500;

fn reports_file(paths: &Paths) -> PathBuf {
    paths.state_dir.join("coordinator/reports.jsonl")
}

pub(crate) fn append_report(paths: &Paths, r: &Report) -> anyhow::Result<()> {
    // Serialized by an exclusive flock so concurrent checklist updates from
    // several threads never race on the shared temp path or truncate lines.
    let dir = paths.state_dir.join("coordinator");
    fs::create_dir_all(&dir)?;
    let _guard = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join("reports.lock"))?;
    _guard.lock()?;
    let path = reports_file(paths);
    let mut lines: Vec<String> = fs::read_to_string(&path)
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect();
    lines.push(serde_json::to_string(r)?);
    let keep = lines.len().saturating_sub(MAX_REPORTS);
    crate::tasks::save_text(&path, &(lines[keep..].join("\n") + "\n"))
}

/// Newest reports first.
pub fn reports(paths: &Paths, limit: usize) -> Vec<Report> {
    let mut out: Vec<Report> = fs::read_to_string(reports_file(paths))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    out.reverse();
    out.truncate(limit);
    out
}

/// Increment `checklist_updates_since_state` when a task in `id`'s checklist
/// changes. Does not overwrite `state_updated_at`.
pub(crate) fn bump_checklist_updates(
    paths: &Paths,
    t3_root: Option<&Path>,
    id: &str,
) -> anyhow::Result<ThreadState> {
    mutate(paths, t3_root, id, |data, _| {
        data.checklist_updates_since_state = data.checklist_updates_since_state.saturating_add(1);
        Ok(())
    })
}

/// Set run metadata (phase, mandate, sleep deadline) and optionally record a
/// Checkpoint. When `record_checkpoint` is true the resulting snapshot must
/// be fresh and non-empty (see `can_checkpoint`). `sleep_until`: None leaves
/// the deadline unchanged, Some(None) clears it, Some(Some(t)) sets it.
pub fn set_run_meta(
    paths: &Paths,
    t3_root: Option<&Path>,
    id: &str,
    phase: Option<RunPhase>,
    mandate: Option<RunMandate>,
    sleep_until: Option<Option<String>>,
    record_checkpoint: bool,
) -> anyhow::Result<ThreadState> {
    apply_update(
        paths,
        t3_root,
        id,
        None,
        None,
        phase,
        mandate,
        sleep_until,
        record_checkpoint,
    )
}

/// Partial state write; absent fields keep their value. `sleep_until`: None
/// leaves the deadline unchanged, Some(None) clears it, Some(Some(t)) sets
/// it. `checkpoint_run_count` / `checkpoint_item_count` are cumulative T3
/// totals stored only when `record_checkpoint` succeeds (the Watchdog
/// subtracts them so only work since the Checkpoint counts).
#[derive(Debug, Clone, Default)]
pub struct StateUpdate<'a> {
    pub state: Option<&'a str>,
    pub decision: Option<&'a str>,
    pub phase: Option<RunPhase>,
    pub mandate: Option<RunMandate>,
    pub sleep_until: Option<Option<String>>,
    pub record_checkpoint: bool,
    pub checkpoint_run_count: Option<u64>,
    pub checkpoint_item_count: Option<u64>,
}

/// One atomic transaction for every state change: validates sizes, the RFC3339
/// `sleep_until` deadline and checkpoint freshness under the per-thread lock,
/// then mutates and saves once. `write` and `set_run_meta` delegate here so
/// all writers share one locked path.
// Arity is the union of the two delegating APIs; bundling would churn U5's call sites.
#[allow(clippy::too_many_arguments)]
pub fn apply_update(
    paths: &Paths,
    t3_root: Option<&Path>,
    id: &str,
    state: Option<&str>,
    decision: Option<&str>,
    phase: Option<RunPhase>,
    mandate: Option<RunMandate>,
    sleep_until: Option<Option<String>>,
    record_checkpoint: bool,
) -> anyhow::Result<ThreadState> {
    apply_state_update(
        paths,
        t3_root,
        id,
        StateUpdate {
            state,
            decision,
            phase,
            mandate,
            sleep_until,
            record_checkpoint,
            checkpoint_run_count: None,
            checkpoint_item_count: None,
        },
    )
}

/// Same locked transaction as [`apply_update`], but also records cumulative
/// T3 run/item baselines when `update.record_checkpoint` succeeds.
pub fn apply_state_update(
    paths: &Paths,
    t3_root: Option<&Path>,
    id: &str,
    update: StateUpdate<'_>,
) -> anyhow::Result<ThreadState> {
    if update.state.is_some_and(|s| s.len() > MAX_STATE) {
        anyhow::bail!(
            "state over {MAX_STATE} bytes: keep it a summary that cites issues and files"
        );
    }
    if update.decision.is_some_and(|d| d.len() > MAX_DECISION) {
        anyhow::bail!("decision over {MAX_DECISION} bytes");
    }
    if let Some(Some(s)) = update.sleep_until.as_ref()
        && !valid_sleep_until(s)
    {
        anyhow::bail!("sleep_until {s:?} is not RFC3339 (YYYY-MM-DDTHH:MM:SSZ)");
    }
    let apply = |data: &mut ThreadState, now: &str| -> anyhow::Result<()> {
        if let Some(s) = update.state {
            data.state = s.to_string();
            // Fresh snapshot: it reflects all checklist movement so far.
            data.state_updated_at = now.to_string();
            data.checklist_updates_since_state = 0;
        }
        if let Some(d) = update.decision {
            data.decisions.push(Decision {
                at: now.to_string(),
                text: d.to_string(),
            });
        }
        if let Some(p) = update.phase {
            data.phase = p;
        }
        if let Some(mut m) = update.mandate {
            // Re-sending the same scope keeps the owner's revoke; only a
            // changed scope is a new grant request.
            m.revoked = data
                .mandate
                .as_ref()
                .is_some_and(|old| old.revoked && old.same_scope(&m));
            data.mandate = Some(m);
        }
        // A finished or reset run never keeps a live owner grant: a later
        // `Running` write without a fresh grant stays ungranted.
        if matches!(data.phase, RunPhase::Completed | RunPhase::Intake)
            && let Some(m) = data.mandate.as_mut()
        {
            m.owner_granted = false;
        }
        if let Some(s) = update.sleep_until.clone() {
            data.sleep_until = s;
        }
        if update.record_checkpoint {
            // After the fresh snapshot above, so one call can write state and
            // record its checkpoint together.
            data.can_checkpoint()?;
            data.checkpoint_count = data.checkpoint_count.saturating_add(1);
            data.last_checkpoint_at = now.to_string();
            if let Some(n) = update.checkpoint_run_count {
                data.checkpoint_run_count = n;
            }
            if let Some(n) = update.checkpoint_item_count {
                data.checkpoint_item_count = n;
            }
        }
        Ok(())
    };
    if update.phase == Some(RunPhase::Completed) {
        // Hold the task-store lock across the emptiness check and phase commit
        // (lock order: store_lock -> thread_lock) so a concurrent claim/add
        // cannot land an open task before Completed is saved.
        crate::tasks::with_store_lock_and_open_tasks(paths, t3_root, id, |open| {
            if !open.is_empty() {
                let refs: Vec<String> = open.iter().map(|t| t.code()).collect();
                anyhow::bail!(
                    "cannot set phase=completed while open tasks remain in this checklist ({}); \
                     close each with task_update (close/done/reject) or return it to the backlog with task_return",
                    refs.join(", ")
                );
            }
            mutate_locked_store(paths, t3_root, id, apply)
        })
    } else {
        mutate(paths, t3_root, id, apply)
    }
}

/// Owner Grant sealed under the per-thread lock: requires an existing mandate
/// matching `expected` (scope fields only; `owner_granted` is ignored),
/// rejects completed runs, and flips ONLY `owner_granted` on (scope untouched).
/// Intake, Running and SleepingForQuota are all grantable.
pub fn grant_mandate_if_matches(
    paths: &Paths,
    t3_root: Option<&Path>,
    thread_id: &str,
    expected: &RunMandate,
) -> anyhow::Result<ThreadState> {
    mutate(paths, t3_root, thread_id, |data, _| {
        let m = data
            .mandate
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("thread {thread_id:?} has no mandate to grant"))?;
        if data.phase == RunPhase::Completed {
            anyhow::bail!("thread {thread_id:?} is completed: start a new run instead");
        }
        if !m.same_scope(expected) {
            anyhow::bail!(
                "thread {thread_id:?} mandate changed since it was shown: re-check before granting"
            );
        }
        m.owner_granted = true;
        m.revoked = false;
        Ok(())
    })
}

/// Owner Revoke under the per-thread lock: clears ONLY `owner_granted` on the
/// existing mandate without replacing scope.
pub fn revoke_mandate(
    paths: &Paths,
    t3_root: Option<&Path>,
    thread_id: &str,
) -> anyhow::Result<ThreadState> {
    mutate(paths, t3_root, thread_id, |data, _| {
        let m = data
            .mandate
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("thread {thread_id:?} has no mandate to revoke"))?;
        m.owner_granted = false;
        m.revoked = true;
        Ok(())
    })
}

/// Atomic compare-and-swap of run phase for the Watchdog: under the
/// per-thread lock, returns `Ok(None)` without writing when the current
/// `phase` or `sleep_until` deadline differs from the expected pair;
/// otherwise writes the new phase/deadline (revoking `owner_granted` on
/// `Completed`/`Intake`) and returns the saved state.
pub fn transition_phase_if(
    paths: &Paths,
    t3_root: Option<&Path>,
    thread_id: &str,
    expected_phase: RunPhase,
    expected_sleep_until: Option<&str>,
    new_phase: RunPhase,
    new_sleep_until: Option<Option<String>>,
) -> anyhow::Result<Option<ThreadState>> {
    crate::tasks::ensure_migrated(paths, t3_root)?;
    let (path, _guard) = thread_lock(paths, thread_id)?;
    let mut data = load_or_seed(paths, t3_root, thread_id)?;
    if data.phase != expected_phase || data.sleep_until.as_deref() != expected_sleep_until {
        return Ok(None);
    }
    data.phase = new_phase;
    if let Some(s) = new_sleep_until {
        data.sleep_until = s;
    }
    if matches!(new_phase, RunPhase::Completed | RunPhase::Intake)
        && let Some(m) = data.mandate.as_mut()
    {
        m.owner_granted = false;
    }
    let now = utc_now();
    data.updated = now;
    crate::tasks::save_json(&path, &data)?;
    Ok(Some(data))
}

/// Checked RFC3339 deadline (`YYYY-MM-DDTHH:MM:SS[.frac]` with `Z` or a
/// numeric `±HH:MM` zone); rejects the malformed timestamps that can crash
/// quota processing. No date crate in scope, so fields are range-checked here.
fn valid_sleep_until(s: &str) -> bool {
    let b = s.as_bytes();
    let dt = if matches!(b.last(), Some(b'Z' | b'z')) {
        &b[..b.len() - 1]
    } else {
        if b.len() < 25 {
            return false;
        }
        let z = &b[b.len() - 6..];
        if !matches!(z[0], b'+' | b'-') || z[3] != b':' {
            return false;
        }
        let (Some(zh), Some(zm)) = (num(&z[1..3]), num(&z[4..6])) else {
            return false;
        };
        if zh > 23 || zm > 59 {
            return false;
        }
        &b[..b.len() - 6]
    };
    if dt.len() < 19 {
        return false;
    }
    if dt[4] != b'-' || dt[7] != b'-' || !matches!(dt[10], b'T' | b't') {
        return false;
    }
    if dt[13] != b':' || dt[16] != b':' {
        return false;
    }
    if !dt[19..].is_empty()
        && !(dt.len() > 20 && dt[19] == b'.' && dt[20..].iter().all(|c| c.is_ascii_digit()))
    {
        return false;
    }
    let (Some(y), Some(mo), Some(d), Some(h), Some(mi), Some(se)) = (
        num(&dt[0..4]),
        num(&dt[5..7]),
        num(&dt[8..10]),
        num(&dt[11..13]),
        num(&dt[14..16]),
        num(&dt[17..19]),
    ) else {
        return false;
    };
    if mo == 0 || mo > 12 || h > 23 || mi > 59 || se > 59 {
        return false;
    }
    let leap = y % 4 == 0 && (y % 100 != 0 || y % 400 == 0);
    let dim = match mo {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        _ => {
            if leap {
                29
            } else {
                28
            }
        }
    };
    d >= 1 && d <= dim
}

fn num(b: &[u8]) -> Option<u32> {
    if b.is_empty() || !b.iter().all(|c| c.is_ascii_digit()) {
        return None;
    }
    std::str::from_utf8(b).ok()?.parse().ok()
}

fn next_id(prefix: &str, used: &[String]) -> String {
    let mut n = used.len() + 1;
    loop {
        let cand = format!("{prefix}-{n}");
        if !used.iter().any(|u| u == &cand) {
            return cand;
        }
        n += 1;
    }
}

/// Park one branch in the Owner Inbox. The id is caller-provided or `inbox-N`.
pub fn inbox_add(
    paths: &Paths,
    t3_root: Option<&Path>,
    id: &str,
    item: NewInboxItem,
) -> anyhow::Result<InboxItem> {
    if item.title.trim().is_empty() {
        anyhow::bail!("inbox item needs a title");
    }
    let full = mutate(paths, t3_root, id, |data, now| {
        let used: Vec<String> = data.owner_inbox.iter().map(|i| i.id.clone()).collect();
        let item_id = item
            .id
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| next_id("inbox", &used));
        if item_id.len() > 64 {
            anyhow::bail!("inbox id must be 1-64 chars");
        }
        if used.iter().any(|u| u == &item_id) {
            anyhow::bail!("inbox item {item_id:?} already exists");
        }
        data.owner_inbox.push(InboxItem {
            id: item_id,
            title: item.title.clone(),
            reason: item.reason.clone(),
            action: item.action.clone(),
            blocked_items: item.blocked_items.clone(),
            created_at: now.to_string(),
            resolved: false,
            resolved_at: None,
        });
        Ok(())
    })?;
    full.owner_inbox
        .last()
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("inbox item was not saved"))
}

/// Mark one Owner Inbox item resolved (the owner handled it or it lapsed).
pub fn inbox_resolve(
    paths: &Paths,
    t3_root: Option<&Path>,
    id: &str,
    item_id: &str,
) -> anyhow::Result<InboxItem> {
    let full = mutate(paths, t3_root, id, |data, now| {
        let item = data
            .owner_inbox
            .iter_mut()
            .find(|i| i.id == item_id)
            .ok_or_else(|| anyhow::anyhow!("no inbox item {item_id:?}"))?;
        item.resolved = true;
        item.resolved_at = Some(now.to_string());
        Ok(())
    })?;
    full.owner_inbox
        .into_iter()
        .find(|i| i.id == item_id)
        .ok_or_else(|| anyhow::anyhow!("no inbox item {item_id:?}"))
}

/// Record one reversible autonomous decision with a revert hint.
pub fn assumption_add(
    paths: &Paths,
    t3_root: Option<&Path>,
    id: &str,
    item: NewAssumption,
) -> anyhow::Result<Assumption> {
    if item.decision.trim().is_empty() {
        anyhow::bail!("assumption needs a decision");
    }
    let full = mutate(paths, t3_root, id, |data, now| {
        let used: Vec<String> = data.assumptions.iter().map(|a| a.id.clone()).collect();
        let asm_id = item
            .id
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| next_id("asm", &used));
        if asm_id.len() > 64 {
            anyhow::bail!("assumption id must be 1-64 chars");
        }
        if used.iter().any(|u| u == &asm_id) {
            anyhow::bail!("assumption {asm_id:?} already exists");
        }
        data.assumptions.push(Assumption {
            id: asm_id,
            decision: item.decision.clone(),
            rationale: item.rationale.clone(),
            revert_hint: item.revert_hint.clone(),
            created_at: now.to_string(),
        });
        Ok(())
    })?;
    full.assumptions
        .last()
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("assumption was not saved"))
}

/// Exclusive flock on `<thread_id>.lock` (same pattern as `backlog::locked`),
/// so concurrent writers never interleave on one thread's file.
fn thread_lock(paths: &Paths, id: &str) -> anyhow::Result<(PathBuf, File)> {
    let path = file(paths, id)?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let guard = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path.with_extension("lock"))?;
    guard.lock()?;
    Ok((path, guard))
}

/// This thread's state, else a forked-from ancestor's (mandate stripped), else
/// a blank state.
fn load_or_seed(paths: &Paths, t3_root: Option<&Path>, id: &str) -> anyhow::Result<ThreadState> {
    match load(paths, id)? {
        Some(d) => Ok(d),
        None => Ok(read(paths, t3_root, id)?
            .map(|f| {
                let mut d = f.data;
                if f.inherited_from.is_some() {
                    d.strip_inherited_mandate();
                }
                d
            })
            .unwrap_or_default()),
    }
}

/// Remove the legacy `checklist` array from `threads/<id>.json` under the
/// per-thread lock without touching any other field. Safe to repeat.
pub(crate) fn strip_legacy_checklist(paths: &Paths, id: &str) -> anyhow::Result<()> {
    let (path, _guard) = thread_lock(paths, id)?;
    let bytes = match fs::read(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    let mut val: serde_json::Value = serde_json::from_slice(&bytes)?;
    if val
        .as_object_mut()
        .and_then(|o| o.remove("checklist"))
        .is_some()
    {
        crate::tasks::save_json(&path, &val)?;
    }
    Ok(())
}

/// Inner `mutate` for callers that already ensured migration (and may hold
/// `store_lock`). Lock order is strictly `store_lock` -> `thread_lock`.
fn mutate_locked_store(
    paths: &Paths,
    t3_root: Option<&Path>,
    id: &str,
    f: impl FnOnce(&mut ThreadState, &str) -> anyhow::Result<()>,
) -> anyhow::Result<ThreadState> {
    let (path, _guard) = thread_lock(paths, id)?;
    let mut data = load_or_seed(paths, t3_root, id)?;
    let now = utc_now();
    f(&mut data, &now)?;
    data.updated = now;
    crate::tasks::save_json(&path, &data)?;
    Ok(data)
}

/// Load this thread's state (or seed it from a forked-from ancestor), apply
/// `f`, stamp it and save atomically. Runs one-time legacy checklist migration
/// first so a typed rewrite can never discard unmigrated checklists.
fn mutate(
    paths: &Paths,
    t3_root: Option<&Path>,
    id: &str,
    f: impl FnOnce(&mut ThreadState, &str) -> anyhow::Result<()>,
) -> anyhow::Result<ThreadState> {
    crate::tasks::ensure_migrated(paths, t3_root)?;
    mutate_locked_store(paths, t3_root, id, f)
}

/// Every thread with saved state, newest update first (for the GUI and applet).
pub fn list(paths: &Paths) -> Vec<(String, ThreadState)> {
    let mut out: Vec<(String, ThreadState)> = fs::read_dir(paths.state_dir.join("threads"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let id = name.strip_suffix(".json")?.to_string();
            let data = serde_json::from_slice(&fs::read(e.path()).ok()?).ok()?;
            valid_id(&id).then_some((id, data))
        })
        .collect();
    out.sort_by(|a, b| b.1.updated.cmp(&a.1.updated));
    out
}

/// Short text for MCP `initialize` instructions: the snapshot's first line
/// (the goal), open checklist tasks, and how to get the rest. Harnesses
/// truncate long instructions, so the full state is a tool call away instead.
/// `coordinator`: the Checklist law is a coordinator rule, sent only while that plugin is on.
pub fn instructions(
    found: Option<&Found>,
    thread_tasks: &[crate::tasks::Task],
    coordinator: bool,
) -> String {
    let base = "Long sessions keep their goal, scope, progress and the owner's verbatim decisions with \
        `state_read` / `state_write` (keyed by this T3 thread, kept across provider switches, handoffs \
        and compaction). Write the snapshot at each checkpoint and every owner decision the moment it is given.";
    let law = "Checklist law: every task lives either in a project backlog or in one thread's checklist. \
        Keeping a checklist is optional, but once you add or claim tasks (`task_add` / `task_claim`), \
        you must keep their statuses current (`task_update`) and before finishing either close each \
        with proof (`close` {pr, sha}, `done` <evidence>, `reject` <reason>) or return it to the \
        backlog (`task_return`). Owner-side tasks without a PR can also be closed by the owner in agentdeck GUI.";
    let mut parts = vec![base.to_string()];
    if coordinator {
        parts.push(law.to_string());
    }
    if let Some(f) = found {
        let goal: String = f
            .data
            .state
            .lines()
            .next()
            .unwrap_or("")
            .chars()
            .take(300)
            .collect();
        let total = thread_tasks.len();
        let done = thread_tasks.iter().filter(|t| t.is_closed()).count();
        parts.push(format!(
            "This thread has saved state (updated {}, {} owner decisions{}{}). First line: {goal}\n\
             Call `state_read` before acting after a handoff, compaction, limit pause or \"continue\", \
             and follow it over any summary.",
            f.data.updated,
            f.data.decisions.len(),
            if total == 0 {
                String::new()
            } else {
                format!(", checklist {done}/{total}")
            },
            f.inherited_from
                .as_deref()
                .map(|p| format!(", from forked thread {p}"))
                .unwrap_or_default(),
        ));
    }
    let open: Vec<&crate::tasks::Task> = thread_tasks.iter().filter(|t| t.is_open()).collect();
    if !open.is_empty() {
        let summary: Vec<String> = open
            .iter()
            .take(8)
            .map(|t| format!("{} [{}] {}", t.code(), t.status, t.title))
            .collect();
        let more = if open.len() > 8 {
            format!(" (+{} more)", open.len() - 8)
        } else {
            String::new()
        };
        parts.push(format!(
            "Open tasks in this thread's checklist ({}): {}{}",
            open.len(),
            summary.join("; "),
            more
        ));
    }
    parts.join("\n")
}

pub(crate) fn utc_now() -> String {
    utc(SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0))
}

fn utc(secs: i64) -> String {
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // Civil date from days since 1970-01-01 (H. Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fx(tag: &str) -> (PathBuf, Paths) {
        let dir =
            std::env::temp_dir().join(format!("agentdeck-tstate-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let paths = Paths::new(dir.join("config"), dir.join("state"));
        (dir, paths)
    }

    fn t3_with_fork(dir: &Path, child: &str, parent: &str) -> PathBuf {
        let root = dir.join("t3");
        fs::create_dir_all(root.join("userdata")).unwrap();
        let c = Connection::open(root.join("userdata/statev2.sqlite")).unwrap();
        c.execute_batch(
            "CREATE TABLE orchestration_v2_projection_threads (thread_id TEXT PRIMARY KEY, payload_json TEXT NOT NULL);",
        )
        .unwrap();
        c.execute(
            "INSERT INTO orchestration_v2_projection_threads VALUES (?1, ?2)",
            [
                child,
                &format!(r#"{{"lineage":{{"parentThreadId":"{parent}"}}}}"#),
            ],
        )
        .unwrap();
        root
    }

    #[test]
    fn snapshot_replaces_decisions_accumulate() {
        let (dir, paths) = fx("acc");
        write(
            &paths,
            None,
            "t1",
            Some("Goal: ship #71\nnext: deploy"),
            None,
        )
        .unwrap();
        write(&paths, None, "t1", None, Some("«Подтверждаю» deploys")).unwrap();
        let s = write(
            &paths,
            None,
            "t1",
            Some("Goal: ship #71\nnext: verify"),
            None,
        )
        .unwrap();
        assert_eq!(s.state, "Goal: ship #71\nnext: verify");
        assert_eq!(s.decisions.len(), 1);
        assert_eq!(s.decisions[0].text, "«Подтверждаю» deploys");
        let f = read(&paths, None, "t1").unwrap().unwrap();
        assert!(f.inherited_from.is_none());
        assert!(instructions(Some(&f), &[], true).contains("First line: Goal: ship #71"));
        assert!(instructions(Some(&f), &[], true).contains("Checklist law"));
        assert!(!instructions(Some(&f), &[], false).contains("Checklist law"));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn fork_inherits_then_owns() {
        let (dir, paths) = fx("fork");
        let t3 = t3_with_fork(&dir, "child", "parent");
        write(&paths, None, "parent", Some("Goal: A"), Some("owner: yes")).unwrap();
        let f = read(&paths, Some(&t3), "child").unwrap().unwrap();
        assert_eq!(f.inherited_from.as_deref(), Some("parent"));
        let s = write(&paths, Some(&t3), "child", None, Some("owner: also B")).unwrap();
        assert_eq!(s.state, "Goal: A");
        assert_eq!(s.decisions.len(), 2);
        assert_eq!(load(&paths, "parent").unwrap().unwrap().decisions.len(), 1);
        assert!(
            read(&paths, Some(&t3), "child")
                .unwrap()
                .unwrap()
                .inherited_from
                .is_none()
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn completed_phase_refused_with_open_tasks() {
        let (dir, paths) = fx("complete-guard");
        write(&paths, None, "t", Some("Goal: x"), None).unwrap();
        let (task, _) = crate::tasks::add(
            &paths,
            None,
            crate::tasks::NewTask {
                title: "Open item".into(),
                project: Some("blockfield".into()),
                owner_thread: Some("t".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let err = set_run_meta(
            &paths,
            None,
            "t",
            Some(RunPhase::Completed),
            None,
            None,
            false,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("T-1"), "{err}");
        // Returning or closing allows completion.
        crate::tasks::return_to_backlog(
            &paths,
            None,
            crate::tasks::Actor::Agent {
                thread_id: Some("t".into()),
            },
            &[task.id],
            None,
        )
        .unwrap();
        let s = set_run_meta(
            &paths,
            None,
            "t",
            Some(RunPhase::Completed),
            None,
            None,
            false,
        )
        .unwrap();
        assert_eq!(s.phase, RunPhase::Completed);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn rejects_bad_ids_and_sizes() {
        let (dir, paths) = fx("bad");
        assert!(write(&paths, None, "../x", Some("s"), None).is_err());
        assert!(write(&paths, None, "t", None, None).is_err());
        assert!(write(&paths, None, "t", Some(&"x".repeat(MAX_STATE + 1)), None).is_err());
        assert!(read(&paths, None, "none").unwrap().is_none());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn utc_formats_known_instants() {
        assert_eq!(utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(utc(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(utc(1_794_787_199), "2026-11-15T23:59:59Z");
    }

    #[test]
    fn legacy_json_without_new_fields_still_loads() {
        let (dir, paths) = fx("legacy");
        let legacy = serde_json::json!({
            "state": "Goal: old",
            "updated": "2026-01-01T00:00:00Z",
            "decisions": [],
            "checklist": [{"id": "a", "title": "A", "status": "todo"}]
        });
        let path = paths.state_dir.join("threads").join("old.json");
        crate::tasks::save_json(&path, &legacy).unwrap();
        let f = read(&paths, None, "old").unwrap().unwrap();
        assert_eq!(f.data.phase, RunPhase::Intake);
        assert!(f.data.mandate.is_none());
        assert!(f.data.owner_inbox.is_empty());
        assert!(f.data.sleep_until.is_none());
        assert_eq!(f.data.checklist_updates_since_state, 0);
        assert_eq!(f.data.checkpoint_count, 0);
        assert_eq!(f.data.checkpoint_run_count, 0);
        assert_eq!(f.data.checkpoint_item_count, 0);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn freshness_tracks_checklist_updates_until_state_write() {
        let (dir, paths) = fx("stale");
        // Blank snapshot + checklist task = stale.
        let (task, _) = crate::tasks::add(
            &paths,
            None,
            crate::tasks::NewTask {
                title: "A".into(),
                project: Some("blockfield".into()),
                owner_thread: Some("t".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let s = load(&paths, "t").unwrap().unwrap();
        assert!(s.state_stale());
        assert_eq!(s.checklist_updates_since_state, 1);
        assert!(s.state_updated_at.is_empty());
        // A fresh snapshot clears the counter and stamps state_updated_at.
        let s = write(&paths, None, "t", Some("Goal: x"), None).unwrap();
        assert!(!s.state_stale());
        assert_eq!(s.checklist_updates_since_state, 0);
        assert!(!s.state_updated_at.is_empty());
        // Five checklist updates without a state write = stale.
        for _ in 0..5 {
            crate::tasks::update(
                &paths,
                None,
                task.id,
                crate::tasks::Actor::Agent {
                    thread_id: Some("t".into()),
                },
                crate::tasks::TaskPatch {
                    note: Some("still running".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        }
        let s = load(&paths, "t").unwrap().unwrap();
        assert_eq!(s.checklist_updates_since_state, 5);
        assert!(s.state_stale());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn inbox_and_assumptions_round_trip() {
        let (dir, paths) = fx("inbox");
        let item = inbox_add(
            &paths,
            None,
            "t",
            NewInboxItem {
                title: "Need token".into(),
                reason: "owner must paste it".into(),
                action: "paste into chat".into(),
                blocked_items: vec!["b".into()],
                ..NewInboxItem::default()
            },
        )
        .unwrap();
        assert_eq!(item.id, "inbox-1");
        assert!(!item.resolved);
        let s = load(&paths, "t").unwrap().unwrap();
        assert_eq!(s.open_inbox_count(), 1);
        let done = inbox_resolve(&paths, None, "t", &item.id).unwrap();
        assert!(done.resolved && done.resolved_at.is_some());
        assert!(inbox_resolve(&paths, None, "t", "absent").is_err());
        let asm = assumption_add(
            &paths,
            None,
            "t",
            NewAssumption {
                decision: "Use X".into(),
                rationale: "fits".into(),
                revert_hint: "switch to Y".into(),
                ..NewAssumption::default()
            },
        )
        .unwrap();
        assert_eq!(asm.id, "asm-1");
        assert!(
            inbox_add(
                &paths,
                None,
                "t",
                NewInboxItem {
                    id: Some(item.id.clone()),
                    title: "dup".into(),
                    ..NewInboxItem::default()
                }
            )
            .is_err()
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn run_meta_sets_fields_and_gates_checkpoints_on_freshness() {
        let (dir, paths) = fx("meta");
        write(&paths, None, "t", Some("Goal: x"), None).unwrap();
        let s = set_run_meta(
            &paths,
            None,
            "t",
            Some(RunPhase::Running),
            Some(RunMandate {
                project: "blockfield".into(),
                ..RunMandate::default()
            }),
            Some(Some("2026-11-22T00:00:00Z".into())),
            true,
        )
        .unwrap();
        assert_eq!(s.phase, RunPhase::Running);
        assert_eq!(s.mandate.as_ref().unwrap().fix_forward_max, 3);
        assert_eq!(s.checkpoint_count, 1);
        assert!(!s.last_checkpoint_at.is_empty());
        // Age the snapshot, then a checkpoint must be refused.
        let (task, _) = crate::tasks::add(
            &paths,
            None,
            crate::tasks::NewTask {
                title: "A".into(),
                project: Some("blockfield".into()),
                owner_thread: Some("t".into()),
                ..Default::default()
            },
        )
        .unwrap();
        for _ in 0..4 {
            crate::tasks::update(
                &paths,
                None,
                task.id,
                crate::tasks::Actor::Agent {
                    thread_id: Some("t".into()),
                },
                crate::tasks::TaskPatch {
                    note: Some("n".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        }
        assert!(
            set_run_meta(&paths, None, "t", None, None, None, true).is_err(),
            "stale checkpoint must be refused"
        );
        // Non-checkpoint meta changes still work while stale.
        let s = set_run_meta(
            &paths,
            None,
            "t",
            Some(RunPhase::SleepingForQuota),
            None,
            None,
            false,
        )
        .unwrap();
        assert_eq!(s.phase, RunPhase::SleepingForQuota);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn fork_strips_owner_mandate() {
        let (dir, paths) = fx("strip");
        let t3 = t3_with_fork(&dir, "child", "parent");
        set_run_meta(
            &paths,
            None,
            "parent",
            Some(RunPhase::Running),
            Some(RunMandate {
                project: "blockfield".into(),
                owner_granted: true,
                ..RunMandate::default()
            }),
            None,
            false,
        )
        .unwrap();
        let f = read(&paths, Some(&t3), "child").unwrap().unwrap();
        assert_eq!(f.inherited_from.as_deref(), Some("parent"));
        assert_eq!(f.data.phase, RunPhase::Intake);
        assert!(!f.data.mandate.as_ref().unwrap().owner_granted);
        // First write on the fork persists the stripped mandate.
        let s = write(&paths, Some(&t3), "child", None, Some("owner: ok")).unwrap();
        assert_eq!(s.phase, RunPhase::Intake);
        assert!(!s.mandate.as_ref().unwrap().owner_granted);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn unblocked_work_excludes_parked_inbox_items() {
        let (dir, paths) = fx("parked");
        let (a, _) = crate::tasks::add(
            &paths,
            None,
            crate::tasks::NewTask {
                title: "A".into(),
                project: Some("blockfield".into()),
                owner_thread: Some("t".into()),
                links: vec!["repo#a".into()],
                ..Default::default()
            },
        )
        .unwrap();
        let tasks = crate::tasks::tasks_for_thread(&paths, None, "t").unwrap();
        assert!(
            load(&paths, "t")
                .unwrap()
                .unwrap()
                .has_unblocked_work(&tasks)
        );
        // Park by T-<id>; title and link matches count too.
        inbox_add(
            &paths,
            None,
            "t",
            NewInboxItem {
                title: "need owner".into(),
                blocked_items: vec![a.code(), "A".into(), "repo#a".into()],
                ..NewInboxItem::default()
            },
        )
        .unwrap();
        let tasks = crate::tasks::tasks_for_thread(&paths, None, "t").unwrap();
        assert!(
            !load(&paths, "t")
                .unwrap()
                .unwrap()
                .has_unblocked_work(&tasks)
        );
        // A fresh todo item outside the inbox still counts.
        let (b, _) = crate::tasks::add(
            &paths,
            None,
            crate::tasks::NewTask {
                title: "B".into(),
                project: Some("blockfield".into()),
                owner_thread: Some("t".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let tasks = crate::tasks::tasks_for_thread(&paths, None, "t").unwrap();
        assert!(
            load(&paths, "t")
                .unwrap()
                .unwrap()
                .has_unblocked_work(&tasks)
        );
        crate::tasks::return_to_backlog(
            &paths,
            None,
            crate::tasks::Actor::Agent {
                thread_id: Some("t".into()),
            },
            &[b.id],
            None,
        )
        .unwrap();
        let tasks = crate::tasks::tasks_for_thread(&paths, None, "t").unwrap();
        assert!(
            !load(&paths, "t")
                .unwrap()
                .unwrap()
                .has_unblocked_work(&tasks)
        );
        // Resolving the entry restores eligibility.
        inbox_resolve(&paths, None, "t", "inbox-1").unwrap();
        let tasks = crate::tasks::tasks_for_thread(&paths, None, "t").unwrap();
        assert!(
            load(&paths, "t")
                .unwrap()
                .unwrap()
                .has_unblocked_work(&tasks)
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn apply_update_validates_sleep_until_and_empty_checkpoint() {
        let (dir, paths) = fx("apply");
        // Empty snapshot: checkpoint refused even with an empty checklist.
        assert!(set_run_meta(&paths, None, "t", None, None, None, true).is_err());
        // Malformed deadlines refused at the write boundary.
        for bad in [
            "2026-11-22",
            "2026-11-22 00:00:00",
            "2026-13-01T00:00:00Z",
            "2026-11-31T00:00:00Z",
            "2023-02-29T00:00:00Z",
            "2026-11-22T24:00:00Z",
            "2026-11-22T00:00Z",
            "not-a-date",
            "",
        ] {
            assert!(
                set_run_meta(&paths, None, "t", None, None, Some(Some(bad.into())), false).is_err(),
                "{bad:?} must be refused"
            );
        }
        // Valid deadlines (leap day, frac, offset) accepted; clearing works.
        for good in [
            "2026-11-22T00:00:00Z",
            "2024-02-29T12:30:59z",
            "2026-11-22T00:00:00.5Z",
            "2026-11-22T00:00:00+02:00",
        ] {
            set_run_meta(
                &paths,
                None,
                "t",
                None,
                None,
                Some(Some(good.into())),
                false,
            )
            .unwrap();
            assert_eq!(
                load(&paths, "t").unwrap().unwrap().sleep_until.as_deref(),
                Some(good)
            );
        }
        set_run_meta(&paths, None, "t", None, None, Some(None), false).unwrap();
        assert!(load(&paths, "t").unwrap().unwrap().sleep_until.is_none());
        // Fresh state + checkpoint in one atomic call succeeds.
        let s = apply_update(
            &paths,
            None,
            "t",
            Some("Goal: x"),
            None,
            Some(RunPhase::Running),
            None,
            None,
            true,
        )
        .unwrap();
        assert_eq!(s.checkpoint_count, 1);
        assert!(!s.last_checkpoint_at.is_empty());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn unblocked_work_ignores_closed_and_blocked() {
        let (dir, paths) = fx("unblocked");
        let (a, _) = crate::tasks::add(
            &paths,
            None,
            crate::tasks::NewTask {
                title: "A".into(),
                project: Some("blockfield".into()),
                owner_thread: Some("t".into()),
                ..Default::default()
            },
        )
        .unwrap();
        crate::tasks::update(
            &paths,
            None,
            a.id,
            crate::tasks::Actor::Agent {
                thread_id: Some("t".into()),
            },
            crate::tasks::TaskPatch {
                done: Some("verified".into()),
                ..Default::default()
            },
        )
        .unwrap();
        crate::tasks::add(
            &paths,
            None,
            crate::tasks::NewTask {
                title: "C".into(),
                project: Some("blockfield".into()),
                owner_thread: Some("t".into()),
                status: Some("blocked".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let tasks = crate::tasks::tasks_for_thread(&paths, None, "t").unwrap();
        assert!(
            !load(&paths, "t")
                .unwrap()
                .unwrap()
                .has_unblocked_work(&tasks)
        );
        crate::tasks::add(
            &paths,
            None,
            crate::tasks::NewTask {
                title: "D".into(),
                project: Some("blockfield".into()),
                owner_thread: Some("t".into()),
                status: Some("review".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let tasks = crate::tasks::tasks_for_thread(&paths, None, "t").unwrap();
        assert!(
            load(&paths, "t")
                .unwrap()
                .unwrap()
                .has_unblocked_work(&tasks)
        );
        let _ = fs::remove_dir_all(dir);
    }

    fn granted_mandate() -> RunMandate {
        RunMandate {
            project: "blockfield".into(),
            allowed_hosts: vec!["staging".into()],
            allowed_apps: vec!["deploy".into()],
            owner_granted: true,
            ..RunMandate::default()
        }
    }

    #[test]
    fn completing_or_intake_revokes_owner_grant() {
        let (dir, paths) = fx("revoke");
        write(&paths, None, "t", Some("Goal: x"), None).unwrap();
        set_run_meta(
            &paths,
            None,
            "t",
            Some(RunPhase::Running),
            Some(granted_mandate()),
            None,
            false,
        )
        .unwrap();
        assert!(
            load(&paths, "t")
                .unwrap()
                .unwrap()
                .mandate
                .unwrap()
                .owner_granted
        );
        // Completing the run clears the grant ...
        let s = set_run_meta(
            &paths,
            None,
            "t",
            Some(RunPhase::Completed),
            None,
            None,
            false,
        )
        .unwrap();
        assert!(!s.mandate.as_ref().unwrap().owner_granted);
        // ... and flipping back to Running does not resurrect it.
        let s = set_run_meta(
            &paths,
            None,
            "t",
            Some(RunPhase::Running),
            None,
            None,
            false,
        )
        .unwrap();
        assert!(!s.mandate.as_ref().unwrap().owner_granted);
        // Same for a reset to Intake.
        set_run_meta(
            &paths,
            None,
            "t",
            Some(RunPhase::Running),
            Some(granted_mandate()),
            None,
            false,
        )
        .unwrap();
        let s = set_run_meta(&paths, None, "t", Some(RunPhase::Intake), None, None, false).unwrap();
        assert!(!s.mandate.as_ref().unwrap().owner_granted);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn grant_and_revoke_mandate_keep_scope() {
        let (dir, paths) = fx("grant");
        write(&paths, None, "t", Some("Goal: x"), None).unwrap();
        // No mandate: both fail.
        assert!(grant_mandate_if_matches(&paths, None, "t", &granted_mandate()).is_err());
        assert!(revoke_mandate(&paths, None, "t").is_err());
        // Intake is grantable, and only the flag flips.
        set_run_meta(
            &paths,
            None,
            "t",
            Some(RunPhase::Intake),
            Some(RunMandate {
                owner_granted: false,
                ..granted_mandate()
            }),
            None,
            false,
        )
        .unwrap();
        let shown = RunMandate {
            owner_granted: false,
            ..granted_mandate()
        };
        let s = grant_mandate_if_matches(&paths, None, "t", &shown).unwrap();
        let m = s.mandate.unwrap();
        assert!(m.owner_granted);
        assert_eq!(
            (m.project.as_str(), m.allowed_hosts, m.allowed_apps),
            (
                "blockfield",
                vec!["staging".to_string()],
                vec!["deploy".to_string()]
            )
        );
        // A concurrently modified scope is rejected, grant untouched.
        let mut changed = shown.clone();
        changed.allowed_hosts.push("prod".into());
        set_run_meta(
            &paths,
            None,
            "t",
            Some(RunPhase::Running),
            Some(changed),
            None,
            false,
        )
        .unwrap();
        assert!(grant_mandate_if_matches(&paths, None, "t", &shown).is_err());
        // Completed runs are never grantable.
        set_run_meta(
            &paths,
            None,
            "t",
            Some(RunPhase::Completed),
            None,
            None,
            false,
        )
        .unwrap();
        assert!(grant_mandate_if_matches(&paths, None, "t", &shown).is_err());
        // Revoke clears only the grant and marks the mandate revoked.
        let s = revoke_mandate(&paths, None, "t").unwrap();
        let m = s.mandate.unwrap();
        assert!(!m.owner_granted);
        assert!(m.revoked);
        // Re-sending the same scope keeps the revoke; a new scope is a new
        // request.
        let resend = |hosts: Vec<String>| {
            set_run_meta(
                &paths,
                None,
                "t",
                Some(RunPhase::Running),
                Some(RunMandate {
                    owner_granted: false,
                    allowed_hosts: hosts,
                    ..granted_mandate()
                }),
                None,
                false,
            )
            .unwrap()
            .mandate
            .unwrap()
            .revoked
        };
        assert!(resend(vec!["staging".into(), "prod".into()]));
        assert!(resend(vec!["prod".into(), "staging".into()]));
        assert!(!resend(vec!["staging".into()]));
        // A caller cannot carry `revoked: true` onto a changed scope either.
        let s = revoke_mandate(&paths, None, "t").unwrap();
        let mut edited = s.mandate.unwrap();
        edited.allowed_hosts.push("qa".into());
        let edited = set_run_meta(
            &paths,
            None,
            "t",
            Some(RunPhase::Running),
            Some(edited),
            None,
            false,
        )
        .unwrap()
        .mandate
        .unwrap();
        assert!(!edited.revoked);
        assert_eq!(
            m.allowed_hosts,
            vec!["staging".to_string(), "prod".to_string()]
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn transition_phase_if_is_a_locked_cas() {
        let (dir, paths) = fx("cas");
        write(&paths, None, "t", Some("Goal: x"), None).unwrap();
        set_run_meta(
            &paths,
            None,
            "t",
            Some(RunPhase::SleepingForQuota),
            Some(granted_mandate()),
            Some(Some("2026-11-22T00:00:00Z".into())),
            false,
        )
        .unwrap();
        // Wrong expected phase: no write.
        assert!(
            transition_phase_if(
                &paths,
                None,
                "t",
                RunPhase::Running,
                Some("2026-11-22T00:00:00Z"),
                RunPhase::Running,
                Some(None),
            )
            .unwrap()
            .is_none()
        );
        assert_eq!(
            load(&paths, "t").unwrap().unwrap().phase,
            RunPhase::SleepingForQuota
        );
        // Wrong expected deadline: no write.
        assert!(
            transition_phase_if(
                &paths,
                None,
                "t",
                RunPhase::SleepingForQuota,
                Some("2026-11-23T00:00:00Z"),
                RunPhase::Running,
                Some(None),
            )
            .unwrap()
            .is_none()
        );
        // Match: flips phase and clears the deadline.
        let s = transition_phase_if(
            &paths,
            None,
            "t",
            RunPhase::SleepingForQuota,
            Some("2026-11-22T00:00:00Z"),
            RunPhase::Running,
            Some(None),
        )
        .unwrap()
        .unwrap();
        assert_eq!(s.phase, RunPhase::Running);
        assert!(s.sleep_until.is_none());
        assert!(s.mandate.as_ref().unwrap().owner_granted);
        // A completed thread is never flipped back to Running (stale CAS loses).
        set_run_meta(
            &paths,
            None,
            "t",
            Some(RunPhase::Completed),
            None,
            None,
            false,
        )
        .unwrap();
        assert!(
            transition_phase_if(
                &paths,
                None,
                "t",
                RunPhase::SleepingForQuota,
                None,
                RunPhase::Running,
                Some(None),
            )
            .unwrap()
            .is_none()
        );
        let s = load(&paths, "t").unwrap().unwrap();
        assert_eq!(s.phase, RunPhase::Completed);
        assert!(!s.mandate.as_ref().unwrap().owner_granted);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn checkpoint_baselines_recorded_only_on_success() {
        let (dir, paths) = fx("baselines");
        write(&paths, None, "t", Some("Goal: x"), None).unwrap();
        let s = apply_state_update(
            &paths,
            None,
            "t",
            StateUpdate {
                record_checkpoint: true,
                checkpoint_run_count: Some(81),
                checkpoint_item_count: Some(1501),
                ..StateUpdate::default()
            },
        )
        .unwrap();
        assert_eq!(
            (
                s.checkpoint_count,
                s.checkpoint_run_count,
                s.checkpoint_item_count
            ),
            (1, 81, 1501)
        );
        // A checkpoint without totals leaves the baselines alone.
        let s = apply_state_update(
            &paths,
            None,
            "t",
            StateUpdate {
                record_checkpoint: true,
                ..StateUpdate::default()
            },
        )
        .unwrap();
        assert_eq!(
            (
                s.checkpoint_count,
                s.checkpoint_run_count,
                s.checkpoint_item_count
            ),
            (2, 81, 1501)
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn failed_checkpoint_rolls_back_decision() {
        let (dir, paths) = fx("rollback");
        write(&paths, None, "t", Some("Goal: x"), None).unwrap();
        // Age the snapshot: 5 checklist updates make it stale.
        let (task, _) = crate::tasks::add(
            &paths,
            None,
            crate::tasks::NewTask {
                title: "A".into(),
                project: Some("blockfield".into()),
                owner_thread: Some("t".into()),
                ..Default::default()
            },
        )
        .unwrap();
        for _ in 0..5 {
            crate::tasks::update(
                &paths,
                None,
                task.id,
                crate::tasks::Actor::Agent {
                    thread_id: Some("t".into()),
                },
                crate::tasks::TaskPatch {
                    note: Some("still running".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        }
        let before = load(&paths, "t").unwrap().unwrap();
        assert!(before.state_stale());
        assert!(
            apply_update(
                &paths,
                None,
                "t",
                None,
                Some("owner: go"),
                None,
                None,
                None,
                true,
            )
            .is_err()
        );
        let after = load(&paths, "t").unwrap().unwrap();
        assert!(
            after.decisions.is_empty(),
            "failed checkpoint must not keep the decision"
        );
        assert_eq!(after.decisions, before.decisions);
        assert_eq!(after.checkpoint_count, before.checkpoint_count);
        assert_eq!(after.state, before.state);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn concurrent_reports_all_land() {
        let (dir, paths) = fx("reports");
        write(&paths, None, "t", Some("Goal: x"), None).unwrap();
        std::thread::scope(|s| {
            for t in 0..8 {
                let p = Paths::new(paths.config_dir.clone(), paths.state_dir.clone());
                s.spawn(move || {
                    for i in 0..10 {
                        crate::tasks::add(
                            &p,
                            None,
                            crate::tasks::NewTask {
                                title: format!("item {t}-{i}"),
                                project: Some("blockfield".into()),
                                owner_thread: Some("t".into()),
                                ..Default::default()
                            },
                        )
                        .unwrap();
                    }
                });
            }
        });
        let lines = fs::read_to_string(paths.state_dir.join("coordinator/reports.jsonl")).unwrap();
        assert_eq!(lines.lines().count(), 80);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn state_write_migrates_legacy_checklist_before_rewriting() {
        let (dir, paths) = fx("migrate-before-write");
        let th_dir = paths.state_dir.join("threads");
        fs::create_dir_all(&th_dir).unwrap();
        fs::write(
            th_dir.join("t-legacy.json"),
            serde_json::to_vec_pretty(&serde_json::json!({
                "state": "Goal: old",
                "updated": "2026-11-28T00:00:00Z",
                "decisions": [],
                "project": "blockfield",
                "checklist": [
                    { "id": "c1", "title": "Must not be lost", "status": "running", "note": "wip" }
                ]
            }))
            .unwrap(),
        )
        .unwrap();

        // First post-upgrade action is a normal state_write.
        write(&paths, None, "t-legacy", Some("Goal: updated"), None).unwrap();

        let store = crate::tasks::load(&paths, None).unwrap();
        assert_eq!(store.tasks.len(), 1);
        assert_eq!(store.tasks[0].title, "Must not be lost");
        assert_eq!(store.tasks[0].owner_thread.as_deref(), Some("t-legacy"));
        assert_eq!(store.tasks[0].status, "running");

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn owner_grant_as_first_action_resolves_legacy_checklist_project_via_t3() {
        let (dir, paths) = fx("grant-first-migrate");
        let t3 = dir.join("t3");
        fs::create_dir_all(t3.join("userdata")).unwrap();
        let conn = rusqlite::Connection::open(t3.join("userdata/statev2.sqlite")).unwrap();
        conn.execute_batch(
            "CREATE TABLE projection_projects (
                project_id TEXT PRIMARY KEY,
                title TEXT NOT NULL,
                workspace_root TEXT,
                deleted_at TEXT
            );
            CREATE TABLE orchestration_v2_projection_threads (
                thread_id TEXT PRIMARY KEY,
                project_id TEXT NOT NULL,
                title TEXT NOT NULL,
                archived_at TEXT,
                deleted_at TEXT,
                payload_json TEXT NOT NULL
            );
            INSERT INTO projection_projects VALUES ('p-bf', 'Blockfield', '/tmp/bf', NULL);
            INSERT INTO orchestration_v2_projection_threads VALUES ('t-owner', 'p-bf', 'Owner run', NULL, NULL, '{}');",
        )
        .unwrap();
        drop(conn);

        let th_dir = paths.state_dir.join("threads");
        fs::create_dir_all(&th_dir).unwrap();
        let mandate = RunMandate {
            project: "blockfield".into(),
            owner_granted: false,
            ..Default::default()
        };
        // Legacy thread has NO optional `project` slug, only T3 DB maps `t-owner` -> `p-bf`.
        fs::write(
            th_dir.join("t-owner.json"),
            serde_json::to_vec_pretty(&serde_json::json!({
                "state": "Goal: grant me",
                "updated": "2026-11-28T00:00:00Z",
                "decisions": [],
                "phase": "intake",
                "mandate": mandate,
                "checklist": [
                    { "id": "c1", "title": "Legacy item without slug", "status": "todo" }
                ]
            }))
            .unwrap(),
        )
        .unwrap();

        let granted = grant_mandate_if_matches(&paths, Some(&t3), "t-owner", &mandate).unwrap();
        assert!(granted.mandate.unwrap().owner_granted);

        let store = crate::tasks::load(&paths, Some(&t3)).unwrap();
        assert_eq!(store.tasks.len(), 1);
        assert_eq!(store.tasks[0].project_id, "p-bf");
        assert_eq!(store.tasks[0].project_name, "Blockfield");
        let _ = fs::remove_dir_all(dir);
    }
}
