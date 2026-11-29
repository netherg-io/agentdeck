//! Unified coordinator task store (`coordinator/tasks.json`): every open task
//! lives either in a project's backlog (`owner_thread = None`) or in exactly
//! one T3 thread's checklist (`owner_thread = Some(thread_id)`).
//!
//! Task IDs are globally sequential (`T-1`, `T-2`, …) so moving a task across
//! projects or referencing it from cross-project checklists never breaks its
//! ID.
//! Projects are keyed by T3 Code's `project_id` (`projection_projects`) with a
//! cached display title refreshed from T3 when available.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Context;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::Paths;
use crate::t3::{self, T3Project};
use crate::thread_state::{self, Change, Decision, Report, utc_now};

const MAX_TEXT: usize = 16 * 1024;
const MAX_CHECKLIST_ITEMS: usize = 200;

/// Valid statuses for an open task inside a thread's checklist.
/// `held` is intentionally absent: deferred tasks return to the backlog.
pub const ACTIVE_STATUSES: [&str; 4] = ["todo", "running", "review", "blocked"];

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ClosedKind {
    #[default]
    Pr,
    Done,
    Rejected,
    Owner,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Closed {
    pub at: String,
    #[serde(default)]
    pub kind: ClosedKind,
    /// PR that fixed the task (`owner/repo#n` or URL) and the merged SHA.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub pr: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub sha: String,
    /// Why it was closed without a fix (obsolete, duplicate, declined).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reason: String,
    /// Operational or owner-side work done without a PR.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub evidence: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Task {
    pub id: u64,
    /// Stable T3 `project_id` (or slug fallback when T3 DB is absent in tests).
    pub project_id: String,
    /// Cached T3 project title, refreshed from T3 when available.
    pub project_name: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub body: String,
    /// Closing criterion.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub close_when: String,
    /// Optional linked PR (e.g. `PR #70`, `owner/repo#70`) displayed beside
    /// `T-<id>`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub pr: String,
    /// `None` = in project backlog; `Some(tid)` = in thread `tid`'s checklist.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_thread: Option<String>,
    /// `"backlog"` when open and unclaimed; one of [`ACTIVE_STATUSES`] when
    /// open in a checklist; `"closed"` when finished/rejected.
    pub status: String,
    /// One-line live note on what runs or blocks now.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub note: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub labels: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub links: Vec<String>,
    /// Dated append-only history lines.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub history: Vec<Decision>,
    pub created: String,
    pub updated: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closed: Option<Closed>,
}

impl Task {
    pub fn code(&self) -> String {
        format!("T-{}", self.id)
    }

    pub fn is_closed(&self) -> bool {
        self.status == "closed" || self.closed.is_some()
    }

    pub fn is_open(&self) -> bool {
        !self.is_closed()
    }

    pub fn is_backlog(&self) -> bool {
        self.is_open() && self.owner_thread.is_none()
    }

    pub fn is_in_checklist(&self, thread_id: &str) -> bool {
        self.owner_thread.as_deref() == Some(thread_id)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TaskStore {
    #[serde(default = "store_version")]
    pub version: u32,
    pub next_id: u64,
    pub tasks: Vec<Task>,
}

fn store_version() -> u32 {
    1
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct NewTask {
    pub title: String,
    /// T3 project ID or title; defaults to `owner_thread`'s T3 project when
    /// omitted.
    #[serde(default)]
    pub project: Option<String>,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub close_when: String,
    #[serde(default)]
    pub pr: String,
    #[serde(default)]
    pub note: String,
    #[serde(default)]
    pub labels: Vec<String>,
    #[serde(default)]
    pub links: Vec<String>,
    /// When `Some(tid)`, the task is created directly inside `tid`'s checklist.
    #[serde(default)]
    pub owner_thread: Option<String>,
    /// Initial checklist status when `owner_thread.is_some()` (defaults to
    /// `"todo"`).
    #[serde(default)]
    pub status: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ClosePatch {
    pub pr: String,
    pub sha: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct TaskPatch {
    pub title: Option<String>,
    pub body: Option<String>,
    pub close_when: Option<String>,
    pub pr: Option<String>,
    pub project: Option<String>,
    pub labels: Option<Vec<String>>,
    pub links: Option<Vec<String>>,
    pub note: Option<String>,
    /// History line to append explicitly (besides live `note`).
    pub history_note: Option<String>,
    /// Checklist status (`todo|running|review|blocked`), only valid while open
    /// in a checklist.
    pub status: Option<String>,
    pub close: Option<ClosePatch>,
    pub reject: Option<String>,
    pub done: Option<String>,
    /// Owner-only close from GUI (optional note).
    pub owner_close: Option<String>,
    #[serde(default)]
    pub reopen: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Actor {
    Agent { thread_id: Option<String> },
    Owner,
}

/// Parse a task id from integer `42` or string `"T-42"`, `"#42"`, `"42"`.
pub fn parse_task_id(v: &Value) -> anyhow::Result<u64> {
    if let Some(n) = v.as_u64() {
        if n == 0 {
            anyhow::bail!("task id must be >= 1");
        }
        return Ok(n);
    }
    if let Some(s) = v.as_str() {
        let trimmed = s.trim();
        let digits = trimmed
            .strip_prefix("T-")
            .or_else(|| trimmed.strip_prefix("t-"))
            .or_else(|| trimmed.strip_prefix('#'))
            .unwrap_or(trimmed);
        let n: u64 = digits
            .parse()
            .map_err(|_| anyhow::anyhow!("invalid task id {s:?}: expected integer or T-<n>"))?;
        if n == 0 {
            anyhow::bail!("task id must be >= 1");
        }
        return Ok(n);
    }
    anyhow::bail!("invalid task id {v}: expected integer or T-<n>");
}

/// Tasks matching a `task_list` query. `scope`: backlog, checklist (tasks
/// owned by `thread`), closed or all; `project_id` and `label` narrow it.
pub fn query<'a>(
    tasks: &'a [Task],
    scope: &str,
    thread: Option<&str>,
    project_id: Option<&str>,
    label: Option<&str>,
) -> anyhow::Result<Vec<&'a Task>> {
    if !matches!(scope, "backlog" | "checklist" | "closed" | "all") {
        anyhow::bail!("unknown scope {scope:?}: use backlog, checklist, closed or all");
    }
    Ok(tasks
        .iter()
        .filter(|t| match scope {
            "backlog" => t.is_backlog(),
            "checklist" => t.owner_thread.as_deref() == thread,
            "closed" => t.is_closed(),
            _ => true,
        })
        .filter(|t| project_id.is_none_or(|pid| t.project_id == pid))
        .filter(|t| label.is_none_or(|l| t.labels.iter().any(|x| x == l)))
        .collect())
}

/// `ids` without repeats, first occurrence order kept.
fn unique_ids(ids: &[u64]) -> Vec<u64> {
    let mut out = Vec::with_capacity(ids.len());
    for &id in ids {
        if !out.contains(&id) {
            out.push(id);
        }
    }
    out
}

pub fn parse_task_ids(v: &Value) -> anyhow::Result<Vec<u64>> {
    let arr = v
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("ids must be an array of task IDs"))?;
    if arr.is_empty() {
        anyhow::bail!("ids must not be empty");
    }
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let id = parse_task_id(item)?;
        if !out.contains(&id) {
            out.push(id);
        }
    }
    Ok(out)
}

pub(crate) fn save_json<T: Serialize>(path: &Path, data: &T) -> anyhow::Result<()> {
    write_private(path, "json.tmp", &serde_json::to_vec_pretty(data)?)
}

pub(crate) fn save_text(path: &Path, text: &str) -> anyhow::Result<()> {
    write_private(path, "tmp", text.as_bytes())
}

/// Atomic replace through a fresh 0600 temp file: task text and history stay
/// owner-only.
fn write_private(path: &Path, tmp_ext: &str, bytes: &[u8]) -> anyhow::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    fs::create_dir_all(path.parent().expect("state file has a dir"))?;
    let tmp = path.with_extension(tmp_ext);
    // A stale temp file could carry wider permissions; create_new needs it
    // gone.
    let _ = fs::remove_file(&tmp);
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    fs::rename(&tmp, path)?;
    Ok(())
}

fn store_dir(paths: &Paths) -> PathBuf {
    paths.state_dir.join("coordinator")
}

fn store_file(paths: &Paths) -> PathBuf {
    store_dir(paths).join("tasks.json")
}

fn store_lock(paths: &Paths) -> anyhow::Result<(PathBuf, File)> {
    let dir = store_dir(paths);
    fs::create_dir_all(&dir)?;
    let guard = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join("tasks.lock"))?;
    guard.lock()?;
    Ok((store_file(paths), guard))
}

fn check_text(t: &str) -> anyhow::Result<()> {
    if t.len() > MAX_TEXT {
        anyhow::bail!("text over {MAX_TEXT} bytes: link a report file instead");
    }
    Ok(())
}

fn validate_active_status(s: &str) -> anyhow::Result<()> {
    if ACTIVE_STATUSES.contains(&s) {
        return Ok(());
    }
    match s {
        "done" | "closed" => anyhow::bail!(
            "to finish a task, pass close ({{pr, sha}}), done (evidence) or reject (reason)"
        ),
        "held" => anyhow::bail!(
            "status \"held\" was removed; use task_return to move deferred tasks back to the backlog"
        ),
        other => anyhow::bail!(
            "status {other:?} is not one of {}",
            ACTIVE_STATUSES.join(", ")
        ),
    }
}

fn slugify(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_dash = false;
    for ch in s.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    out
}

fn match_t3_project<'a>(projects: &'a [T3Project], query: &str) -> Option<&'a T3Project> {
    let q = query.trim();
    if q.is_empty() {
        return None;
    }
    // 1. Exact project_id
    if let Some(p) = projects.iter().find(|p| p.id == q) {
        return Some(p);
    }
    // 2. Exact title (case-insensitive), preferring active projects
    if let Some(p) = projects
        .iter()
        .find(|p| !p.deleted && p.title.eq_ignore_ascii_case(q))
    {
        return Some(p);
    }
    // 3. Slugified title match on active projects
    //    (e.g. "blockfield-launcher" -> "Blockfield Launcher")
    let q_slug = slugify(q);
    if !q_slug.is_empty()
        && let Some(p) = projects
            .iter()
            .find(|p| !p.deleted && slugify(&p.title) == q_slug)
    {
        return Some(p);
    }
    // 4. Fallback to deleted T3 projects by exact title if nothing active
    // matched
    projects.iter().find(|p| p.title.eq_ignore_ascii_case(q))
}

/// Resolve a project reference (ID or name) or default to `thread_id`'s T3
/// project.
pub fn resolve_project(
    t3_root: Option<&Path>,
    requested: Option<&str>,
    thread_id: Option<&str>,
) -> anyhow::Result<(String, String)> {
    let all_projects = t3::try_list_projects(t3_root)?;
    let active: Vec<&T3Project> = all_projects.iter().filter(|p| !p.deleted).collect();

    if let Some(raw) = requested.map(str::trim).filter(|s| !s.is_empty()) {
        if !all_projects.is_empty() {
            if let Some(p) = match_t3_project(&all_projects, raw) {
                return Ok((p.id.clone(), p.title.clone()));
            }
            let names: Vec<&str> = active.iter().map(|p| p.title.as_str()).collect();
            anyhow::bail!(
                "unknown T3 project {raw:?}; active T3 projects: {}",
                names.join(", ")
            );
        }
        // Fallback when T3 SQLite is absent (e.g. headless unit tests).
        if raw.len() > 128 {
            anyhow::bail!("project name too long: {raw:?}");
        }
        return Ok((raw.to_string(), raw.to_string()));
    }

    if let Some(tid) = thread_id
        && let Some(meta) = t3::thread_meta(t3_root, tid)
        && let Some(pid) = meta.project_id
    {
        let title = meta.project_title.unwrap_or_else(|| pid.clone());
        return Ok((pid, title));
    }

    anyhow::bail!("project is required (current thread is not bound to a T3 project)")
}

fn load_raw(path: &Path) -> anyhow::Result<TaskStore> {
    match fs::read(path) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(TaskStore {
            version: 1,
            next_id: 1,
            tasks: Vec::new(),
        }),
        Err(e) => Err(e.into()),
    }
}

fn refresh_project_names(store: &mut TaskStore, t3_root: Option<&Path>) {
    let projects = t3::list_projects(t3_root);
    if projects.is_empty() {
        return;
    }
    let map: HashMap<&str, &str> = projects
        .iter()
        .map(|p| (p.id.as_str(), p.title.as_str()))
        .collect();
    for task in &mut store.tasks {
        if let Some(title) = map.get(task.project_id.as_str()) {
            task.project_name = (*title).to_string();
        } else if let Some(p) = match_t3_project(&projects, &task.project_id) {
            task.project_id = p.id.clone();
            task.project_name = p.title.clone();
        }
    }
}

/// Legacy backlog entry for one-time migration from
/// `coordinator/backlog/*.json`.
#[derive(Debug, Default, Deserialize)]
struct LegacyClosed {
    #[serde(default)]
    at: String,
    #[serde(default)]
    pr: String,
    #[serde(default)]
    sha: String,
    #[serde(default)]
    reason: String,
    #[serde(default)]
    evidence: String,
}

#[derive(Debug, Default, Deserialize)]
struct LegacyEntry {
    id: u64,
    title: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    close_when: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    labels: Vec<String>,
    #[serde(default)]
    links: Vec<String>,
    #[serde(default)]
    history: Vec<Decision>,
    #[serde(default)]
    created: String,
    #[serde(default)]
    updated: String,
    #[serde(default)]
    closed: Option<LegacyClosed>,
}

#[derive(Debug, Default, Deserialize)]
struct LegacyBacklog {
    #[serde(default)]
    items: Vec<LegacyEntry>,
}

#[derive(Debug, Default, Deserialize)]
struct LegacyChecklistItem {
    #[serde(default)]
    title: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    links: Vec<String>,
    #[serde(default)]
    note: String,
}

fn extract_pr_from_labels_or_closed(labels: &[String], closed_pr: &str) -> String {
    if !closed_pr.trim().is_empty() {
        return closed_pr.trim().to_string();
    }
    for l in labels {
        let lower = l.to_ascii_lowercase();
        if let Some(num) = lower.strip_prefix("pr-")
            && !num.is_empty()
            && num.chars().all(|c| c.is_ascii_digit())
        {
            return format!("PR #{num}");
        }
    }
    String::new()
}

fn parse_backlog_links(links: &[String]) -> Vec<(String, u64)> {
    let mut out = Vec::new();
    for l in links {
        if let Some(rest) = l.strip_prefix("backlog:")
            && let Some((proj, id_str)) = rest.split_once('#')
            && let Ok(num) = id_str.trim().parse::<u64>()
        {
            out.push((proj.to_string(), num));
        }
    }
    out
}

fn copy_dir_files(src: &Path, dst: &Path) -> anyhow::Result<()> {
    if !src.exists() {
        return Ok(());
    }
    use std::os::unix::fs::PermissionsExt;
    fs::create_dir_all(dst)?;
    fs::set_permissions(dst, fs::Permissions::from_mode(0o700))?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_file() {
            let out = dst.join(entry.file_name());
            fs::copy(&path, &out)?;
            // fs::copy keeps the legacy mode; backups hold task text too.
            fs::set_permissions(&out, fs::Permissions::from_mode(0o600))?;
        }
    }
    Ok(())
}

fn has_legacy_data(paths: &Paths) -> bool {
    let backlog_dir = paths.state_dir.join("coordinator/backlog");
    if let Ok(rd) = fs::read_dir(&backlog_dir)
        && rd
            .flatten()
            .any(|e| e.file_name().to_string_lossy().ends_with(".json"))
    {
        return true;
    }
    let threads_dir = paths.state_dir.join("threads");
    if let Ok(rd) = fs::read_dir(&threads_dir) {
        for entry in rd.flatten() {
            if !entry.file_name().to_string_lossy().ends_with(".json") {
                continue;
            }
            // Unreadable or malformed files count as legacy data so migration
            // runs and fails closed with the path, before any store write.
            let Some(val) = fs::read(entry.path())
                .ok()
                .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            else {
                return true;
            };
            match val.get("checklist") {
                None | Some(Value::Null) => {}
                Some(Value::Array(a)) if a.is_empty() => {}
                Some(_) => return true,
            }
        }
    }
    false
}

/// Legacy data is waiting for `ensure_migrated` (no `tasks.json` yet).
pub fn migration_pending(paths: &Paths) -> bool {
    !store_file(paths).exists() && has_legacy_data(paths)
}

/// One-time migration from `coordinator/backlog/*.json` and legacy
/// `threads/*.json` `checklist` arrays into `coordinator/tasks.json`.
/// Safe to call repeatedly: becomes a fast no-op once `tasks.json` exists.
pub fn ensure_migrated(paths: &Paths, t3_root: Option<&Path>) -> anyhow::Result<()> {
    if store_file(paths).exists() || !has_legacy_data(paths) {
        return Ok(());
    }
    let (path, _guard) = store_lock(paths)?;
    if path.exists() {
        return Ok(());
    }
    migrate_locked(paths, &path, t3_root)
}

fn migrate_locked(paths: &Paths, target_path: &Path, t3_root: Option<&Path>) -> anyhow::Result<()> {
    let t3_projects = t3::try_list_projects(t3_root)?;

    let epoch = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let backup = paths.backup_dir().join(format!("tasks-migration-{epoch}"));
    let legacy_backlog_dir = paths.state_dir.join("coordinator/backlog");
    let threads_dir = paths.state_dir.join("threads");
    copy_dir_files(&legacy_backlog_dir, &backup.join("backlog"))?;
    copy_dir_files(&threads_dir, &backup.join("threads"))?;

    let resolve_slug = |slug: &str| -> (String, String) {
        if let Some(p) = match_t3_project(&t3_projects, slug) {
            (p.id.clone(), p.title.clone())
        } else {
            (slug.to_string(), slug.to_string())
        }
    };

    // Order legacy backlog files: `blockfield` first so its #1..#N IDs stay
    // verbatim.
    let mut legacy_slugs: Vec<String> = fs::read_dir(&legacy_backlog_dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let n = e.file_name().into_string().ok()?;
            n.strip_suffix(".json").map(str::to_string)
        })
        .collect();
    legacy_slugs.sort();
    if let Some(pos) = legacy_slugs.iter().position(|s| s == "blockfield") {
        let bf = legacy_slugs.remove(pos);
        legacy_slugs.insert(0, bf);
    }

    let mut store = TaskStore {
        version: 1,
        next_id: 1,
        tasks: Vec::new(),
    };
    let mut ref_map: HashMap<(String, u64), u64> = HashMap::new();
    let now = utc_now();

    for (idx, slug) in legacy_slugs.iter().enumerate() {
        let p = legacy_backlog_dir.join(format!("{slug}.json"));
        let bytes =
            fs::read(&p).with_context(|| format!("reading legacy backlog {}", p.display()))?;
        let mut b = serde_json::from_slice::<LegacyBacklog>(&bytes)
            .with_context(|| format!("decoding legacy backlog {}", p.display()))?;
        b.items.sort_by_key(|i| i.id);
        let (project_id, project_name) = resolve_slug(slug);
        for item in b.items {
            let new_id = if idx == 0 && slug == "blockfield" && item.id >= store.next_id {
                item.id
            } else {
                store.next_id.max(1)
            };
            store.next_id = store.next_id.max(new_id + 1);
            ref_map.insert((slug.clone(), item.id), new_id);

            let is_closed = item.status == "closed" || item.closed.is_some();
            let closed_pr = item
                .closed
                .as_ref()
                .map(|c| c.pr.as_str())
                .unwrap_or_default();
            let pr = extract_pr_from_labels_or_closed(&item.labels, closed_pr);
            let closed = item.closed.map(|c| {
                let kind = if !c.pr.is_empty() {
                    ClosedKind::Pr
                } else if !c.reason.is_empty() {
                    ClosedKind::Rejected
                } else {
                    ClosedKind::Done
                };
                Closed {
                    at: if c.at.is_empty() { now.clone() } else { c.at },
                    kind,
                    pr: c.pr,
                    sha: c.sha,
                    reason: c.reason,
                    evidence: c.evidence,
                }
            });
            store.tasks.push(Task {
                id: new_id,
                project_id: project_id.clone(),
                project_name: project_name.clone(),
                title: item.title,
                body: item.body,
                close_when: item.close_when,
                pr,
                owner_thread: None,
                status: if is_closed {
                    "closed".into()
                } else {
                    "backlog".into()
                },
                note: String::new(),
                labels: item.labels,
                links: item.links,
                history: item.history,
                created: if item.created.is_empty() {
                    now.clone()
                } else {
                    item.created
                },
                updated: if item.updated.is_empty() {
                    now.clone()
                } else {
                    item.updated
                },
                closed,
            });
        }
    }

    // Collect threads with legacy checklists, newest updated first.
    let mut thread_entries: Vec<(String, PathBuf, Value, String)> = Vec::new();
    for entry in fs::read_dir(&threads_dir).into_iter().flatten().flatten() {
        let p = entry.path();
        let Some(name) = entry.file_name().into_string().ok() else {
            continue;
        };
        let Some(tid) = name.strip_suffix(".json") else {
            continue;
        };
        // Fail closed: once tasks.json exists migration never reruns, so a
        // skipped unreadable thread would lose its checklist for good.
        let bytes = fs::read(&p).with_context(|| format!("read {}", p.display()))?;
        let val = serde_json::from_slice::<Value>(&bytes)
            .with_context(|| format!("decode {}", p.display()))?;
        let updated = val
            .get("updated")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        thread_entries.push((tid.to_string(), p, val, updated));
    }
    thread_entries.sort_by(|a, b| b.3.cmp(&a.3));

    let tids: Vec<String> = thread_entries.iter().map(|t| t.0.clone()).collect();
    let metas = t3::threads_meta(t3_root, &tids);

    let mut threads_to_strip: Vec<String> = Vec::new();
    for (tid, path, mut val, _) in thread_entries {
        let checklist_val = val.as_object_mut().and_then(|o| o.remove("checklist"));
        let items: Vec<LegacyChecklistItem> = match checklist_val {
            None | Some(Value::Null) => Vec::new(),
            Some(v) => serde_json::from_value(v)
                .with_context(|| format!("decode checklist in {}", path.display()))?,
        };
        if items.is_empty() {
            continue;
        }
        let meta = metas.get(&tid);
        let dead = meta.is_some_and(|m| m.deleted || m.archived);
        let thread_proj_slug = val
            .get("project")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let (thread_pid, thread_pname) = match meta.and_then(|m| m.project_id.clone()) {
            Some(pid) => {
                let pname = meta
                    .and_then(|m| m.project_title.clone())
                    .unwrap_or_else(|| pid.clone());
                (pid, pname)
            }
            None if !thread_proj_slug.is_empty() => resolve_slug(&thread_proj_slug),
            None => ("unassigned".to_string(), "Unassigned".to_string()),
        };

        for item in items {
            let bl_refs = parse_backlog_links(&item.links);
            let mapped_ids: Vec<u64> = bl_refs
                .iter()
                .filter_map(|r| ref_map.get(r).copied())
                .collect();
            let item_is_done = item.status == "done";
            let item_is_held = item.status == "held";

            if !mapped_ids.is_empty() {
                for gid in mapped_ids {
                    let Some(task) = store.tasks.iter_mut().find(|t| t.id == gid) else {
                        continue;
                    };
                    if item_is_done {
                        if task.is_closed() && task.owner_thread.is_none() && !dead {
                            task.owner_thread = Some(tid.clone());
                        } else if task.is_open() {
                            // Closing needs PR+SHA or evidence; keep it open
                            // but record the claim.
                            let ev = if item.note.is_empty() {
                                String::new()
                            } else {
                                format!(": {}", item.note)
                            };
                            task.history.push(Decision {
                                at: now.clone(),
                                text: format!(
                                    "Migrated: legacy checklist of thread {tid} marked this done{ev}"
                                ),
                            });
                        }
                    } else if task.is_open() && task.owner_thread.is_none() {
                        if !dead && !item_is_held {
                            let st = if ACTIVE_STATUSES.contains(&item.status.as_str()) {
                                item.status.clone()
                            } else {
                                "todo".into()
                            };
                            task.owner_thread = Some(tid.clone());
                            task.status = st;
                            if !item.note.is_empty() && task.note.is_empty() {
                                task.note = item.note.clone();
                            }
                            for l in &item.links {
                                if !l.starts_with("backlog:") && !task.links.contains(l) {
                                    task.links.push(l.clone());
                                }
                            }
                        } else {
                            // Held or dead thread -> stays in backlog with
                            // history note.
                            let reason = if dead {
                                "Migrated to backlog: legacy thread was archived or deleted"
                            } else {
                                "Migrated to backlog: legacy status \"held\" removed"
                            };
                            task.history.push(Decision {
                                at: now.clone(),
                                text: reason.into(),
                            });
                        }
                    }
                }
            } else if !item.title.trim().is_empty() {
                // Ad-hoc legacy checklist item with no backlog link.
                if dead && item_is_done {
                    // Closed items in deleted/archived threads need not bloat
                    // tasks.json.
                    continue;
                }
                let new_id = store.next_id.max(1);
                store.next_id = new_id + 1;
                if item_is_done {
                    store.tasks.push(Task {
                        id: new_id,
                        project_id: thread_pid.clone(),
                        project_name: thread_pname.clone(),
                        title: item.title,
                        owner_thread: Some(tid.clone()),
                        status: "closed".into(),
                        note: item.note.clone(),
                        links: item.links,
                        created: now.clone(),
                        updated: now.clone(),
                        closed: Some(Closed {
                            at: now.clone(),
                            kind: ClosedKind::Done,
                            evidence: if item.note.is_empty() {
                                "Migrated completed checklist item".into()
                            } else {
                                item.note
                            },
                            ..Closed::default()
                        }),
                        ..Task::default()
                    });
                } else if !dead && !item_is_held {
                    let st = if ACTIVE_STATUSES.contains(&item.status.as_str()) {
                        item.status.clone()
                    } else {
                        "todo".into()
                    };
                    store.tasks.push(Task {
                        id: new_id,
                        project_id: thread_pid.clone(),
                        project_name: thread_pname.clone(),
                        title: item.title,
                        owner_thread: Some(tid.clone()),
                        status: st,
                        note: item.note,
                        links: item.links,
                        created: now.clone(),
                        updated: now.clone(),
                        ..Task::default()
                    });
                } else {
                    let mut labels = Vec::new();
                    if item_is_held {
                        labels.push("deferred".into());
                    }
                    store.tasks.push(Task {
                        id: new_id,
                        project_id: thread_pid.clone(),
                        project_name: thread_pname.clone(),
                        title: item.title,
                        owner_thread: None,
                        status: "backlog".into(),
                        note: item.note,
                        labels,
                        links: item.links,
                        history: vec![Decision {
                            at: now.clone(),
                            text: if dead {
                                "Migrated to backlog: legacy thread was archived or deleted".into()
                            } else {
                                "Migrated to backlog: legacy status \"held\" removed".into()
                            },
                        }],
                        created: now.clone(),
                        updated: now.clone(),
                        ..Task::default()
                    });
                }
            }
        }

        threads_to_strip.push(tid);
    }

    // Commit tasks.json BEFORE removing legacy checklists from thread files so
    // any failure leaves all legacy inputs intact for retry.
    save_json(target_path, &store)?;

    // Best effort: `ThreadState` has no `checklist` field, so a leftover one is
    // ignored on read and dropped by the thread's next state write.
    for tid in threads_to_strip {
        let _ = thread_state::strip_legacy_checklist(paths, &tid);
    }
    Ok(())
}

/// Read-only snapshot of the unified task store for UI polling: never runs
/// migration or reconciliation and never writes to disk.
pub fn load_readonly(paths: &Paths, t3_root: Option<&Path>) -> anyhow::Result<TaskStore> {
    let path = store_file(paths);
    if !path.exists() {
        return Ok(TaskStore {
            version: 1,
            next_id: 1,
            tasks: Vec::new(),
        });
    }
    let mut store = load_raw(&path)?;
    refresh_project_names(&mut store, t3_root);
    Ok(store)
}

/// Load the unified task store (running one-time migration if needed).
pub fn load(paths: &Paths, t3_root: Option<&Path>) -> anyhow::Result<TaskStore> {
    ensure_migrated(paths, t3_root)?;
    let mut store = load_raw(&store_file(paths))?;
    refresh_project_names(&mut store, t3_root);
    Ok(store)
}

/// Return open tasks belonging to deleted or archived T3 threads back to the
/// backlog.
pub fn reconcile_dead_threads(paths: &Paths, t3_root: Option<&Path>) -> anyhow::Result<usize> {
    ensure_migrated(paths, t3_root)?;
    let path = store_file(paths);
    if !path.exists() {
        return Ok(0);
    }
    let pre = load_raw(&path)?;
    let open_threads: Vec<String> = pre
        .tasks
        .iter()
        .filter(|t| t.is_open())
        .filter_map(|t| t.owner_thread.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    if open_threads.is_empty() {
        return Ok(0);
    }
    let metas = t3::threads_meta(t3_root, &open_threads);
    let dead: BTreeSet<String> = metas
        .into_iter()
        .filter(|(_, m)| m.deleted || m.archived)
        .map(|(id, _)| id)
        .collect();
    if dead.is_empty() {
        return Ok(0);
    }
    let (path, _guard) = store_lock(paths)?;
    let mut store = load_raw(&path)?;
    let now = utc_now();
    let mut returned = 0usize;
    for task in &mut store.tasks {
        if task.is_open()
            && let Some(tid) = task.owner_thread.as_ref()
            && dead.contains(tid)
        {
            task.owner_thread = None;
            task.status = "backlog".into();
            task.updated = now.clone();
            task.history.push(Decision {
                at: now.clone(),
                text: "Returned to backlog: thread archived or deleted in T3".into(),
            });
            returned += 1;
        }
    }
    if returned > 0 {
        save_json(&path, &store)?;
    }
    Ok(returned)
}

/// Reconcile dead threads, then load the store with refreshed T3 project names.
pub fn load_and_reconcile(paths: &Paths, t3_root: Option<&Path>) -> anyhow::Result<TaskStore> {
    reconcile_dead_threads(paths, t3_root)?;
    load(paths, t3_root)
}

/// Run `f` with the open tasks of `thread_id` while holding the task-store
/// lock, serializing completion checks against concurrent `claim` / `add`
/// mutations.
/// Lock order is strictly `store_lock` -> `thread_lock`.
pub(crate) fn with_store_lock_and_open_tasks<T>(
    paths: &Paths,
    t3_root: Option<&Path>,
    thread_id: &str,
    f: impl FnOnce(Vec<Task>) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    reconcile_dead_threads(paths, t3_root)?;
    let (path, _guard) = store_lock(paths)?;
    let store = load_raw(&path)?;
    let open = store
        .tasks
        .into_iter()
        .filter(|t| t.is_open() && t.owner_thread.as_deref() == Some(thread_id))
        .collect();
    f(open)
}

/// `(done, total)` over all tasks associated with `thread_id`.
pub fn thread_progress(tasks: &[Task], thread_id: &str) -> (usize, usize) {
    let mut done = 0;
    let mut total = 0;
    for t in tasks {
        if t.owner_thread.as_deref() == Some(thread_id) {
            total += 1;
            if t.is_closed() {
                done += 1;
            }
        }
    }
    (done, total)
}

/// Open tasks currently in `thread_id`'s checklist.
pub fn open_tasks_for_thread(
    paths: &Paths,
    t3_root: Option<&Path>,
    thread_id: &str,
) -> anyhow::Result<Vec<Task>> {
    let store = load_and_reconcile(paths, t3_root)?;
    Ok(store
        .tasks
        .into_iter()
        .filter(|t| t.is_open() && t.owner_thread.as_deref() == Some(thread_id))
        .collect())
}

/// All tasks (open + closed) associated with `thread_id`.
pub fn tasks_for_thread(
    paths: &Paths,
    t3_root: Option<&Path>,
    thread_id: &str,
) -> anyhow::Result<Vec<Task>> {
    let store = load_and_reconcile(paths, t3_root)?;
    Ok(store
        .tasks
        .into_iter()
        .filter(|t| t.owner_thread.as_deref() == Some(thread_id))
        .collect())
}

fn emit_report(
    paths: &Paths,
    t3_root: Option<&Path>,
    thread_id: &str,
    store: &TaskStore,
    changes: Vec<Change>,
) -> Option<Report> {
    if changes.is_empty() {
        return None;
    }
    let state = thread_state::bump_checklist_updates(paths, t3_root, thread_id).ok();
    let (done, total) = thread_progress(&store.tasks, thread_id);
    let goal: String = state
        .as_ref()
        .and_then(|s| s.state.lines().next())
        .unwrap_or("")
        .chars()
        .take(160)
        .collect();
    let report = Report {
        at: utc_now(),
        thread: thread_id.to_string(),
        goal,
        done,
        total,
        changes,
    };
    if let Err(e) = thread_state::append_report(paths, &report) {
        eprintln!("coordinator report not saved: {e:#}");
    }
    Some(report)
}

/// Create a new task in either a project's backlog or directly in a thread's
/// checklist.
pub fn add(
    paths: &Paths,
    t3_root: Option<&Path>,
    new: NewTask,
) -> anyhow::Result<(Task, Option<Report>)> {
    if new.title.trim().is_empty() {
        anyhow::bail!("title is required");
    }
    check_text(&new.body)?;
    check_text(&new.note)?;
    let status = if new.owner_thread.is_some() {
        let st = new.status.as_deref().unwrap_or("todo");
        validate_active_status(st)?;
        st.to_string()
    } else {
        if let Some(st) = new.status.as_deref()
            && st != "backlog"
        {
            anyhow::bail!(
                "backlog tasks cannot set checklist status {st:?}; set owner_thread \
                 (MCP: in_checklist: true)"
            );
        }
        "backlog".to_string()
    };
    let (project_id, project_name) =
        resolve_project(t3_root, new.project.as_deref(), new.owner_thread.as_deref())?;
    ensure_migrated(paths, t3_root)?;
    let (path, _guard) = store_lock(paths)?;
    let mut store = load_raw(&path)?;
    if let Some(tid) = new.owner_thread.as_deref() {
        let current = store
            .tasks
            .iter()
            .filter(|t| t.is_open() && t.owner_thread.as_deref() == Some(tid))
            .count();
        if current >= MAX_CHECKLIST_ITEMS {
            anyhow::bail!("checklist over {MAX_CHECKLIST_ITEMS} open items: group or return tasks");
        }
    }
    let now = utc_now();
    let task = Task {
        id: store.next_id.max(1),
        project_id,
        project_name,
        title: new.title.trim().to_string(),
        body: new.body,
        close_when: new.close_when,
        pr: new.pr.trim().to_string(),
        owner_thread: new.owner_thread.clone(),
        status: status.clone(),
        note: new.note,
        labels: new.labels,
        links: new.links,
        history: Vec::new(),
        created: now.clone(),
        updated: now,
        closed: None,
    };
    store.next_id = task.id + 1;
    store.tasks.push(task.clone());
    save_json(&path, &store)?;
    drop(_guard);

    let report = if let Some(tid) = new.owner_thread.as_deref() {
        emit_report(
            paths,
            t3_root,
            tid,
            &store,
            vec![Change {
                title: format!("{} {}", task.code(), task.title),
                from: String::new(),
                to: status,
            }],
        )
    } else {
        None
    };
    Ok((task, report))
}

/// Result of a batch task mutation (`claim` / `return_to_backlog`):
/// `(affected_tasks, optional_report, (done, total))` computed from the
/// committed snapshot.
pub type BatchMutation = (Vec<Task>, Option<Report>, (usize, usize));

/// Claim one or more open tasks into `thread_id`'s checklist.
/// Returns `(claimed_tasks, optional_report, (done, total))` where `(done,
/// total)`
/// is computed from the committed snapshot.
pub fn claim(
    paths: &Paths,
    t3_root: Option<&Path>,
    thread_id: &str,
    ids: &[u64],
    status: Option<&str>,
    steal: bool,
) -> anyhow::Result<BatchMutation> {
    if ids.is_empty() {
        anyhow::bail!("ids must not be empty");
    }
    let ids = &unique_ids(ids);
    let target_status = status.unwrap_or("todo");
    validate_active_status(target_status)?;
    reconcile_dead_threads(paths, t3_root)?;
    let (path, _guard) = store_lock(paths)?;
    let mut store = load_raw(&path)?;
    // Validate all IDs before mutating any.
    for &id in ids {
        let Some(t) = store.tasks.iter().find(|t| t.id == id) else {
            anyhow::bail!("no task T-{id}");
        };
        if t.is_closed() {
            anyhow::bail!("T-{id} is closed; reopen it first");
        }
        if let Some(other) = t.owner_thread.as_deref()
            && other != thread_id
            && !steal
        {
            anyhow::bail!(
                "T-{id} is already in checklist of thread {other}; return it first or pass steal: true"
            );
        }
    }
    let current_open = store
        .tasks
        .iter()
        .filter(|t| t.is_open() && t.owner_thread.as_deref() == Some(thread_id))
        .count();
    let added = ids
        .iter()
        .filter(|&&id| {
            store
                .tasks
                .iter()
                .find(|t| t.id == id)
                .is_some_and(|t| t.owner_thread.as_deref() != Some(thread_id))
        })
        .count();
    if current_open + added > MAX_CHECKLIST_ITEMS {
        anyhow::bail!("checklist over {MAX_CHECKLIST_ITEMS} open items: group or return tasks");
    }

    let now = utc_now();
    let mut claimed = Vec::with_capacity(ids.len());
    let mut changes = Vec::new();
    let mut moved_from: BTreeSet<String> = BTreeSet::new();
    let mut target_changed = false;
    for &id in ids {
        let t = store
            .tasks
            .iter_mut()
            .find(|t| t.id == id)
            .expect("validated above");
        let prev_status = t.status.clone();
        let already_mine = t.owner_thread.as_deref() == Some(thread_id);
        if !already_mine {
            target_changed = true;
            if let Some(other) = t.owner_thread.as_deref() {
                moved_from.insert(other.to_string());
                t.history.push(Decision {
                    at: now.clone(),
                    text: format!("Claimed from thread {other} by {thread_id}"),
                });
            }
        }
        t.owner_thread = Some(thread_id.to_string());
        // Re-claiming without a status keeps running/review/blocked progress;
        // a steal starts at `todo`: the old thread's progress is not ours.
        if status.is_some() || !already_mine {
            t.status = target_status.to_string();
        }
        t.updated = now.clone();
        if prev_status != t.status {
            target_changed = true;
            changes.push(Change {
                title: format!("{} {}", t.code(), t.title),
                from: prev_status,
                to: t.status.clone(),
            });
        }
        claimed.push(t.clone());
    }
    let progress = thread_progress(&store.tasks, thread_id);
    save_json(&path, &store)?;
    drop(_guard);

    for other in moved_from {
        let _ = thread_state::bump_checklist_updates(paths, t3_root, &other);
    }
    let report = if !changes.is_empty() {
        emit_report(paths, t3_root, thread_id, &store, changes)
    } else {
        if target_changed {
            let _ = thread_state::bump_checklist_updates(paths, t3_root, thread_id);
        }
        None
    };
    Ok((claimed, report, progress))
}

/// Return one or more open tasks from a checklist back to the backlog.
/// When `actor` is `Actor::Agent { thread_id: Some(tid) }`,
/// tasks must belong to `tid`.
/// Returns `(returned_tasks, optional_report, (done, total))` where `(done,
/// total)`
/// is computed from the committed snapshot for the actor's thread (or `(0, 0)`
/// for Owner).
pub fn return_to_backlog(
    paths: &Paths,
    t3_root: Option<&Path>,
    actor: Actor,
    ids: &[u64],
    note: Option<&str>,
) -> anyhow::Result<BatchMutation> {
    if ids.is_empty() {
        anyhow::bail!("ids must not be empty");
    }
    // A repeated id would hit the `take().expect` below on its second pass.
    let ids = &unique_ids(ids);
    if let Some(n) = note {
        check_text(n)?;
    }
    ensure_migrated(paths, t3_root)?;
    let (path, _guard) = store_lock(paths)?;
    let mut store = load_raw(&path)?;
    for &id in ids {
        let Some(t) = store.tasks.iter().find(|t| t.id == id) else {
            anyhow::bail!("no task T-{id}");
        };
        if t.is_closed() {
            anyhow::bail!("T-{id} is closed; use reopen instead");
        }
        let Some(owner) = t.owner_thread.as_deref() else {
            anyhow::bail!("T-{id} is already in the backlog");
        };
        if let Actor::Agent { ref thread_id } = actor
            && thread_id.as_deref() != Some(owner)
        {
            let who = thread_id.as_deref().unwrap_or("<unbound>");
            anyhow::bail!("T-{id} belongs to thread {owner}, not {who}");
        }
    }

    let now = utc_now();
    let mut returned = Vec::with_capacity(ids.len());
    let mut by_thread: BTreeMap<String, Vec<Change>> = BTreeMap::new();
    for &id in ids {
        let t = store
            .tasks
            .iter_mut()
            .find(|t| t.id == id)
            .expect("validated above");
        let prev_owner = t.owner_thread.take().expect("validated above");
        let prev_status = t.status.clone();
        t.status = "backlog".into();
        t.updated = now.clone();
        let line = match note.map(str::trim).filter(|s| !s.is_empty()) {
            Some(n) => format!("Returned to backlog: {n}"),
            None => "Returned to backlog".into(),
        };
        t.history.push(Decision {
            at: now.clone(),
            text: line,
        });
        by_thread.entry(prev_owner).or_default().push(Change {
            title: format!("{} {}", t.code(), t.title),
            from: prev_status,
            to: "backlog".into(),
        });
        returned.push(t.clone());
    }
    let progress = match actor {
        Actor::Agent {
            thread_id: Some(ref tid),
        } => thread_progress(&store.tasks, tid),
        _ => (0, 0),
    };
    save_json(&path, &store)?;
    drop(_guard);

    let mut last_report = None;
    for (tid, changes) in by_thread {
        if let Some(r) = emit_report(paths, t3_root, &tid, &store, changes) {
            last_report = Some(r);
        }
    }
    Ok((returned, last_report, progress))
}

/// Return every open task in `thread_id`'s checklist back to the backlog (owner
/// action).
pub fn return_all_open_for_thread(
    paths: &Paths,
    t3_root: Option<&Path>,
    thread_id: &str,
    note: Option<&str>,
) -> anyhow::Result<Vec<Task>> {
    if let Some(n) = note {
        check_text(n)?;
    }
    ensure_migrated(paths, t3_root)?;
    let (path, _guard) = store_lock(paths)?;
    let mut store = load_raw(&path)?;
    let now = utc_now();
    let line = match note.map(str::trim).filter(|s| !s.is_empty()) {
        Some(n) => format!("Returned to backlog: {n}"),
        None => "Returned to backlog".into(),
    };
    let mut returned = Vec::new();
    let mut changes = Vec::new();
    for t in &mut store.tasks {
        if t.is_open() && t.owner_thread.as_deref() == Some(thread_id) {
            let prev_status = t.status.clone();
            t.owner_thread = None;
            t.status = "backlog".into();
            t.updated = now.clone();
            t.history.push(Decision {
                at: now.clone(),
                text: line.clone(),
            });
            changes.push(Change {
                title: format!("{} {}", t.code(), t.title),
                from: prev_status,
                to: "backlog".into(),
            });
            returned.push(t.clone());
        }
    }
    if returned.is_empty() {
        return Ok(returned);
    }
    save_json(&path, &store)?;
    drop(_guard);

    let _ = emit_report(paths, t3_root, thread_id, &store, changes);
    Ok(returned)
}

/// Update fields, checklist status, project, or close/reopen one task.
pub fn update(
    paths: &Paths,
    t3_root: Option<&Path>,
    id: u64,
    actor: Actor,
    patch: TaskPatch,
) -> anyhow::Result<(Task, Option<Report>)> {
    for t in [&patch.body, &patch.note, &patch.history_note]
        .into_iter()
        .flatten()
    {
        check_text(t)?;
    }
    if let Some(c) = &patch.close
        && (c.pr.trim().is_empty()
            || c.sha.trim().len() < 7
            || !c.sha.trim().bytes().all(|b| b.is_ascii_hexdigit()))
    {
        anyhow::bail!("closing needs the PR and the merged SHA (at least 7 hex chars)");
    }
    let transitions = [
        patch.close.is_some(),
        patch.reject.is_some(),
        patch.done.is_some(),
        patch.owner_close.is_some(),
        patch.reopen,
    ]
    .iter()
    .filter(|b| **b)
    .count();
    if transitions > 1 {
        anyhow::bail!("pass only one of close, reject, done, owner_close and reopen");
    }
    if patch.owner_close.is_some() && !matches!(actor, Actor::Owner) {
        anyhow::bail!("owner_close is only available to the owner in GUI");
    }
    if patch.reject.as_deref().is_some_and(|r| r.trim().is_empty())
        && !matches!(actor, Actor::Owner)
    {
        anyhow::bail!("reject needs the reason");
    }
    if patch.done.as_deref().is_some_and(|d| d.trim().is_empty()) {
        anyhow::bail!("done needs the evidence: what was done and how it was verified");
    }
    if let Some(st) = patch.status.as_deref() {
        validate_active_status(st)?;
    }
    let new_project = match patch.project.as_deref() {
        Some(p) => Some(resolve_project(t3_root, Some(p), None)?),
        None => None,
    };

    ensure_migrated(paths, t3_root)?;
    let (path, _guard) = store_lock(paths)?;
    let mut store = load_raw(&path)?;
    let Some(t) = store.tasks.iter_mut().find(|t| t.id == id) else {
        anyhow::bail!("no task T-{id}");
    };

    // Cross-thread guard: agents may not set status, close or reopen
    // another thread's task.
    if let Actor::Agent { ref thread_id } = actor
        && let Some(owner) = t.owner_thread.as_deref()
        && thread_id.as_deref() != Some(owner)
        && (patch.status.is_some()
            || patch.close.is_some()
            || patch.done.is_some()
            || patch.reject.is_some()
            || patch.reopen)
    {
        let who = thread_id.as_deref().unwrap_or("<unbound>");
        anyhow::bail!(
            "T-{id} belongs to thread {owner}, not {who}; claim with steal: true or return it first"
        );
    }

    if (patch.close.is_some()
        || patch.reject.is_some()
        || patch.done.is_some()
        || patch.owner_close.is_some())
        && t.is_closed()
    {
        anyhow::bail!("T-{id} is already closed; reopen it first");
    }
    if patch.reopen && !t.is_closed() {
        anyhow::bail!("T-{id} is open; use task_return to move it to the backlog");
    }

    if patch.status.is_some() {
        if t.is_closed() && !patch.reopen {
            anyhow::bail!("T-{id} is closed; reopen it first");
        }
        if t.owner_thread.is_none() {
            anyhow::bail!(
                "T-{id} is in the backlog; claim it into a checklist with task_claim before setting status"
            );
        }
    }

    let prev_status = t.status.clone();
    let prev_owner = t.owner_thread.clone();
    let now = utc_now();

    if let Some(title) = patch.title.filter(|s| !s.trim().is_empty()) {
        t.title = title.trim().to_string();
    }
    if let Some(body) = patch.body {
        t.body = body;
    }
    if let Some(cw) = patch.close_when {
        t.close_when = cw;
    }
    if let Some(pr) = patch.pr {
        t.pr = pr.trim().to_string();
    }
    if let Some((pid, pname)) = new_project
        && t.project_id != pid
    {
        let old = t.project_name.clone();
        t.project_id = pid;
        t.project_name = pname.clone();
        t.history.push(Decision {
            at: now.clone(),
            text: format!("Moved project: {old} -> {pname}"),
        });
    }
    if let Some(labels) = patch.labels {
        t.labels = labels;
    }
    if let Some(links) = patch.links {
        t.links = links;
    }
    if let Some(note) = patch.note {
        t.note = note;
    }
    if let Some(hn) = patch.history_note.filter(|s| !s.trim().is_empty()) {
        t.history.push(Decision {
            at: now.clone(),
            text: hn,
        });
    }
    if let Some(st) = patch.status {
        t.status = st;
    }
    if let Some(c) = patch.close {
        t.status = "closed".into();
        if t.pr.is_empty() {
            t.pr = c.pr.clone();
        }
        t.closed = Some(Closed {
            at: now.clone(),
            kind: ClosedKind::Pr,
            pr: c.pr,
            sha: c.sha,
            ..Closed::default()
        });
    }
    if let Some(r) = patch.reject {
        let reason = if r.trim().is_empty() {
            "Rejected by owner".into()
        } else {
            r.trim().to_string()
        };
        t.status = "closed".into();
        t.closed = Some(Closed {
            at: now.clone(),
            kind: ClosedKind::Rejected,
            reason,
            ..Closed::default()
        });
    }
    if let Some(ev) = patch.done {
        t.status = "closed".into();
        t.closed = Some(Closed {
            at: now.clone(),
            kind: ClosedKind::Done,
            evidence: ev.trim().to_string(),
            ..Closed::default()
        });
    }
    if let Some(note) = patch.owner_close {
        let evidence = if note.trim().is_empty() {
            "Closed by owner".into()
        } else {
            note.trim().to_string()
        };
        t.status = "closed".into();
        t.closed = Some(Closed {
            at: now.clone(),
            kind: ClosedKind::Owner,
            evidence,
            ..Closed::default()
        });
    }
    if patch.reopen {
        t.status = "backlog".into();
        t.owner_thread = None;
        t.closed = None;
        t.history.push(Decision {
            at: now.clone(),
            text: "Reopened to backlog".into(),
        });
    }
    t.updated = now;
    let out = t.clone();
    let changed_status = prev_status != out.status;
    let report_thread = out.owner_thread.clone().or(prev_owner);
    save_json(&path, &store)?;
    drop(_guard);

    let report = if let Some(tid) = report_thread.as_deref() {
        if changed_status {
            emit_report(
                paths,
                t3_root,
                tid,
                &store,
                vec![Change {
                    title: format!("{} {}", out.code(), out.title),
                    from: prev_status,
                    to: if out.is_closed() {
                        match out.closed.as_ref().map(|c| &c.kind) {
                            Some(ClosedKind::Rejected) => "rejected".into(),
                            _ => "done".into(),
                        }
                    } else {
                        out.status.clone()
                    },
                }],
            )
        } else {
            // Note/field updates on a checklist task still age `state`
            // freshness
            // without emitting a desktop status-change report.
            let _ = thread_state::bump_checklist_updates(paths, t3_root, tid);
            None
        }
    } else {
        None
    };

    Ok((out, report))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    /// Temp dir removed on drop, so a failing assertion does not leak it.
    struct Guard(PathBuf);
    impl Drop for Guard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    impl std::ops::Deref for Guard {
        type Target = Path;
        fn deref(&self) -> &Path {
            &self.0
        }
    }

    fn fx(tag: &str) -> (Guard, Paths) {
        let dir = std::env::temp_dir().join(format!(
            "agentdeck-tasks-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&dir);
        let paths = Paths::new(dir.join("config"), dir.join("state"));
        (Guard(dir), paths)
    }

    fn seed_t3_db(dir: &Path) -> PathBuf {
        let root = dir.join("t3");
        fs::create_dir_all(root.join("userdata")).unwrap();
        let conn = Connection::open(root.join("userdata/statev2.sqlite")).unwrap();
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
            INSERT INTO projection_projects VALUES ('p-bf', 'blockfield', '/tmp/bf', NULL);
            INSERT INTO projection_projects VALUES ('p-launcher', 'Blockfield Launcher', '/tmp/bfl', NULL);
            INSERT INTO projection_projects VALUES ('p-ad', 'agentdeck', '/tmp/ad', NULL);
            INSERT INTO orchestration_v2_projection_threads VALUES ('t-live', 'p-bf', 'Live run', NULL, NULL, '{}');
            INSERT INTO orchestration_v2_projection_threads VALUES ('t-dead', 'p-bf', 'Deleted thread', NULL, '2026-11-28T00:00:00Z', '{}');
            INSERT INTO orchestration_v2_projection_threads VALUES ('t-arch', 'p-bf', 'Archived run', '2026-11-28T00:00:00Z', NULL, '{}');",
        )
        .unwrap();
        root
    }

    #[test]
    fn parse_ids_accepts_int_and_prefix() {
        assert_eq!(parse_task_id(&serde_json::json!(42)).unwrap(), 42);
        assert_eq!(parse_task_id(&serde_json::json!("T-42")).unwrap(), 42);
        assert_eq!(parse_task_id(&serde_json::json!("#7")).unwrap(), 7);
        assert!(parse_task_id(&serde_json::json!(0)).is_err());
        assert!(parse_task_id(&serde_json::json!("bad")).is_err());
    }

    #[test]
    fn task_lifecycle_claim_return_close_reopen_and_guards() {
        let (dir, paths) = fx("lifecycle");
        let t3 = seed_t3_db(&dir);

        // Unknown T3 project rejected with valid names listed.
        let err = add(
            &paths,
            Some(&t3),
            NewTask {
                title: "Bad proj".into(),
                project: Some("nonexistent".into()),
                ..NewTask::default()
            },
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("Blockfield Launcher"), "{err}");

        // Slugified name resolves to T3 project.
        let (t1, rep) = add(
            &paths,
            Some(&t3),
            NewTask {
                title: "Fix launcher".into(),
                project: Some("blockfield-launcher".into()),
                pr: "PR #70".into(),
                ..NewTask::default()
            },
        )
        .unwrap();
        assert!(rep.is_none());
        assert_eq!(t1.id, 1);
        assert_eq!(t1.code(), "T-1");
        assert_eq!(t1.project_id, "p-launcher");
        assert_eq!(t1.project_name, "Blockfield Launcher");
        assert!(t1.is_backlog());

        // Cannot set checklist status while still in backlog.
        assert!(
            update(
                &paths,
                Some(&t3),
                1,
                Actor::Agent {
                    thread_id: Some("t-live".into())
                },
                TaskPatch {
                    status: Some("running".into()),
                    ..TaskPatch::default()
                },
            )
            .is_err()
        );

        // Claim into checklist.
        let (claimed, rep, prog) =
            claim(&paths, Some(&t3), "t-live", &[1], Some("running"), false).unwrap();
        assert_eq!(claimed[0].owner_thread.as_deref(), Some("t-live"));
        assert_eq!(claimed[0].status, "running");
        assert!(rep.is_some());
        assert_eq!(prog, (0, 1));

        // Another thread cannot claim without steal: true.
        assert!(claim(&paths, Some(&t3), "t-other", &[1], None, false).is_err());

        // `held` and raw `status: "done"` are rejected with clear guidance.
        let err_held = update(
            &paths,
            Some(&t3),
            1,
            Actor::Agent {
                thread_id: Some("t-live".into()),
            },
            TaskPatch {
                status: Some("held".into()),
                ..TaskPatch::default()
            },
        )
        .unwrap_err()
        .to_string();
        assert!(err_held.contains("task_return"), "{err_held}");

        let err_done = update(
            &paths,
            Some(&t3),
            1,
            Actor::Agent {
                thread_id: Some("t-live".into()),
            },
            TaskPatch {
                status: Some("done".into()),
                ..TaskPatch::default()
            },
        )
        .unwrap_err()
        .to_string();
        assert!(err_done.contains("evidence"), "{err_done}");

        // Return to backlog.
        let (ret, _, prog) = return_to_backlog(
            &paths,
            Some(&t3),
            Actor::Agent {
                thread_id: Some("t-live".into()),
            },
            &[1],
            Some("deferred to next release"),
        )
        .unwrap();
        assert!(ret[0].is_backlog());
        assert_eq!(prog, (0, 0));
        assert!(ret[0].history.last().unwrap().text.contains("deferred"));

        // Claim again and close with PR+SHA, then reopen -> returns to backlog!
        claim(&paths, Some(&t3), "t-live", &[1], None, false).unwrap();
        let (closed, _) = update(
            &paths,
            Some(&t3),
            1,
            Actor::Agent {
                thread_id: Some("t-live".into()),
            },
            TaskPatch {
                close: Some(ClosePatch {
                    pr: "org/repo#70".into(),
                    sha: "abc1234".into(),
                }),
                ..TaskPatch::default()
            },
        )
        .unwrap();
        assert!(closed.is_closed());
        assert_eq!(closed.owner_thread.as_deref(), Some("t-live"));

        let (reopened, _) = update(
            &paths,
            Some(&t3),
            1,
            Actor::Owner,
            TaskPatch {
                reopen: true,
                ..TaskPatch::default()
            },
        )
        .unwrap();
        assert!(reopened.is_backlog());
        assert!(reopened.owner_thread.is_none());

        // Owner close without note works; agent cannot use owner_close.
        assert!(
            update(
                &paths,
                Some(&t3),
                1,
                Actor::Agent {
                    thread_id: Some("t-live".into())
                },
                TaskPatch {
                    owner_close: Some(String::new()),
                    ..TaskPatch::default()
                },
            )
            .is_err()
        );
        let (oc, _) = update(
            &paths,
            Some(&t3),
            1,
            Actor::Owner,
            TaskPatch {
                owner_close: Some(String::new()),
                ..TaskPatch::default()
            },
        )
        .unwrap();
        assert_eq!(oc.closed.unwrap().kind, ClosedKind::Owner);
    }

    #[test]
    fn dead_and_archived_threads_auto_return_open_tasks() {
        let (dir, paths) = fx("dead-return");
        let t3 = seed_t3_db(&dir);

        let (t1, _) = add(
            &paths,
            Some(&t3),
            NewTask {
                title: "In deleted thread".into(),
                owner_thread: Some("t-dead".into()),
                ..NewTask::default()
            },
        )
        .unwrap();
        let (t2, _) = add(
            &paths,
            Some(&t3),
            NewTask {
                title: "In archived thread".into(),
                owner_thread: Some("t-arch".into()),
                ..NewTask::default()
            },
        )
        .unwrap();
        let (t3_task, _) = add(
            &paths,
            Some(&t3),
            NewTask {
                title: "In live thread".into(),
                owner_thread: Some("t-live".into()),
                ..NewTask::default()
            },
        )
        .unwrap();

        let returned = reconcile_dead_threads(&paths, Some(&t3)).unwrap();
        assert_eq!(returned, 2);
        let store = load(&paths, Some(&t3)).unwrap();
        assert!(
            store
                .tasks
                .iter()
                .find(|t| t.id == t1.id)
                .unwrap()
                .is_backlog()
        );
        assert!(
            store
                .tasks
                .iter()
                .find(|t| t.id == t2.id)
                .unwrap()
                .is_backlog()
        );
        assert_eq!(
            store
                .tasks
                .iter()
                .find(|t| t.id == t3_task.id)
                .unwrap()
                .owner_thread
                .as_deref(),
            Some("t-live")
        );
    }

    #[test]
    fn legacy_migration_preserves_blockfield_ids_and_deduplicates() {
        let (dir, paths) = fx("migrate");
        let t3 = seed_t3_db(&dir);

        let bl_dir = paths.state_dir.join("coordinator/backlog");
        let th_dir = paths.state_dir.join("threads");
        fs::create_dir_all(&bl_dir).unwrap();
        fs::create_dir_all(&th_dir).unwrap();

        fs::write(
            bl_dir.join("blockfield.json"),
            serde_json::to_vec_pretty(&serde_json::json!({
                "next_id": 11,
                "items": [
                    { "id": 10, "title": "BF task 10", "status": "open", "labels": ["pr-70"], "created": "2026-11-01T00:00:00Z", "updated": "2026-11-01T00:00:00Z" }
                ]
            }))
            .unwrap(),
        )
        .unwrap();
        fs::write(
            bl_dir.join("agentdeck.json"),
            serde_json::to_vec_pretty(&serde_json::json!({
                "next_id": 3,
                "items": [
                    { "id": 1, "title": "AD task 1", "status": "open", "created": "2026-11-01T00:00:00Z", "updated": "2026-11-01T00:00:00Z" },
                    { "id": 2, "title": "AD task 2", "status": "open", "created": "2026-11-01T00:00:00Z", "updated": "2026-11-01T00:00:00Z" }
                ]
            }))
            .unwrap(),
        )
        .unwrap();
        fs::write(
            th_dir.join("t-live.json"),
            serde_json::to_vec_pretty(&serde_json::json!({
                "state": "Goal: ship",
                "updated": "2026-11-28T00:00:00Z",
                "decisions": [],
                "project": "blockfield",
                "checklist": [
                    { "id": "u1", "title": "BF task 10", "status": "running", "links": ["backlog:blockfield#10"], "note": "in progress" },
                    { "id": "u2", "title": "Deferred ad-hoc", "status": "held", "note": "later" },
                    { "id": "u3", "title": "AD task 2", "status": "done", "links": ["backlog:agentdeck#2"], "note": "merged" }
                ]
            }))
            .unwrap(),
        )
        .unwrap();

        let store = load(&paths, Some(&t3)).unwrap();
        let bf10 = store
            .tasks
            .iter()
            .find(|t| t.id == 10)
            .expect("keeps ID 10");
        assert_eq!(bf10.project_id, "p-bf");
        assert_eq!(bf10.pr, "PR #70");
        assert_eq!(bf10.owner_thread.as_deref(), Some("t-live"));
        assert_eq!(bf10.status, "running");

        let ad = store.tasks.iter().find(|t| t.title == "AD task 1").unwrap();
        assert_eq!(ad.id, 11);
        assert_eq!(ad.project_id, "p-ad");
        assert!(ad.is_backlog());

        let held = store
            .tasks
            .iter()
            .find(|t| t.title == "Deferred ad-hoc")
            .unwrap();
        assert!(held.is_backlog());
        assert!(held.labels.contains(&"deferred".to_string()));

        // A done checklist item cannot close an open backlog task, but leaves a
        // trace.
        let ad2 = store.tasks.iter().find(|t| t.title == "AD task 2").unwrap();
        assert!(ad2.is_backlog());
        assert!(
            ad2.history
                .iter()
                .any(|d| d.text.contains("thread t-live marked this done: merged")),
            "{:?}",
            ad2.history
        );

        // Backups are owner-only regardless of the legacy file mode.
        {
            use std::os::unix::fs::PermissionsExt;
            let backup = fs::read_dir(paths.backup_dir())
                .unwrap()
                .flatten()
                .find(|e| {
                    e.file_name()
                        .to_string_lossy()
                        .starts_with("tasks-migration-")
                })
                .unwrap()
                .path();
            let f = backup.join("threads/t-live.json");
            assert_eq!(
                fs::metadata(&f).unwrap().permissions().mode() & 0o777,
                0o600
            );
            let d = backup.join("threads");
            assert_eq!(
                fs::metadata(&d).unwrap().permissions().mode() & 0o777,
                0o700
            );
        }

        // Legacy checklist stripped from thread file.
        let raw_thread: Value =
            serde_json::from_slice(&fs::read(th_dir.join("t-live.json")).unwrap()).unwrap();
        assert!(raw_thread.get("checklist").is_none());
    }

    #[test]
    fn closing_already_closed_task_refused_and_preserves_record() {
        let (_dir, paths) = fx("double-close");
        let (t, _) = add(
            &paths,
            None,
            NewTask {
                title: "Ship feature".into(),
                project: Some("blockfield".into()),
                owner_thread: Some("t-1".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let (closed, _) = update(
            &paths,
            None,
            t.id,
            Actor::Agent {
                thread_id: Some("t-1".into()),
            },
            TaskPatch {
                close: Some(ClosePatch {
                    pr: "PR #70".into(),
                    sha: "abcdef1".into(),
                }),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(closed.closed.as_ref().unwrap().sha, "abcdef1");

        // Rejecting or re-closing without reopening must fail and keep the
        // original PR+SHA.
        let err = update(
            &paths,
            None,
            t.id,
            Actor::Owner,
            TaskPatch {
                reject: Some("changed mind".into()),
                ..Default::default()
            },
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("already closed"), "{err}");

        let reloaded = load(&paths, None).unwrap();
        let saved = reloaded.tasks.iter().find(|x| x.id == t.id).unwrap();
        assert_eq!(saved.closed.as_ref().unwrap().kind, ClosedKind::Pr);
        assert_eq!(saved.closed.as_ref().unwrap().sha, "abcdef1");
    }

    #[test]
    fn steal_same_status_bumps_freshness_on_both_threads() {
        let (_dir, paths) = fx("steal-freshness");
        thread_state::write(&paths, None, "t-a", Some("Goal: A"), None).unwrap();
        thread_state::write(&paths, None, "t-b", Some("Goal: B"), None).unwrap();
        let (t, _) = add(
            &paths,
            None,
            NewTask {
                title: "Shared item".into(),
                project: Some("blockfield".into()),
                owner_thread: Some("t-a".into()),
                ..Default::default()
            },
        )
        .unwrap();
        // Reset freshness on both threads after initial add.
        thread_state::write(&paths, None, "t-a", Some("Goal: A"), None).unwrap();
        thread_state::write(&paths, None, "t-b", Some("Goal: B"), None).unwrap();

        // Steal from t-a into t-b keeping the same status ("todo").
        let (_, _, prog) = claim(&paths, None, "t-b", &[t.id], Some("todo"), true).unwrap();
        assert_eq!(prog, (0, 1));
        assert_eq!(
            thread_state::read(&paths, None, "t-a")
                .unwrap()
                .unwrap()
                .data
                .checklist_updates_since_state,
            1
        );
        assert_eq!(
            thread_state::read(&paths, None, "t-b")
                .unwrap()
                .unwrap()
                .data
                .checklist_updates_since_state,
            1
        );
    }

    #[test]
    fn migration_fails_on_malformed_backlog_and_load_readonly_never_writes() {
        let (dir, paths) = fx("malformed-migration");
        let bl_dir = paths.state_dir.join("coordinator/backlog");
        let th_dir = paths.state_dir.join("threads");
        fs::create_dir_all(&bl_dir).unwrap();
        fs::create_dir_all(&th_dir).unwrap();
        fs::write(bl_dir.join("broken.json"), b"{not valid json").unwrap();
        fs::write(
            th_dir.join("t-1.json"),
            serde_json::to_vec_pretty(&serde_json::json!({
                "state": "Goal",
                "updated": "2026-11-28T00:00:00Z",
                "decisions": [],
                "checklist": [{ "id": "c1", "title": "Keep me", "status": "todo" }]
            }))
            .unwrap(),
        )
        .unwrap();

        // Read-only load must not attempt migration or create tasks.json.
        let ro = load_readonly(&paths, None).unwrap();
        assert!(ro.tasks.is_empty());
        assert!(!store_file(&paths).exists());

        // Real load fails with an error identifying the malformed file and
        // leaves thread intact.
        let err = load(&paths, None).unwrap_err().to_string();
        assert!(err.contains("broken.json"), "{err}");
        assert!(!store_file(&paths).exists());
        let raw_thread: Value =
            serde_json::from_slice(&fs::read(th_dir.join("t-1.json")).unwrap()).unwrap();
        assert!(raw_thread.get("checklist").is_some());

        fs::remove_file(bl_dir.join("broken.json")).unwrap();

        // Unreadable thread JSON or a malformed checklist aborts before
        // tasks.json is written.
        fs::write(th_dir.join("t-bad.json"), b"{oops").unwrap();
        let err = format!("{:#}", load(&paths, None).unwrap_err());
        assert!(err.contains("t-bad.json"), "{err}");
        assert!(!store_file(&paths).exists());
        fs::write(
            th_dir.join("t-bad.json"),
            br#"{"checklist": [{"id": 5, "title": []}]}"#,
        )
        .unwrap();
        let err = format!("{:#}", load(&paths, None).unwrap_err());
        assert!(
            err.contains("checklist in") && err.contains("t-bad.json"),
            "{err}"
        );
        assert!(!store_file(&paths).exists());
        fs::remove_file(th_dir.join("t-bad.json")).unwrap();

        // Refresh remaps slug-keyed tasks once T3 projects become available.
        // Corrupt T3 DB must abort migration instead of silently falling back
        // to slugs.
        let bad_t3 = dir.join("bad-t3");
        fs::create_dir_all(bad_t3.join("userdata")).unwrap();
        fs::write(bad_t3.join("userdata/statev2.sqlite"), b"not a sqlite db").unwrap();
        assert!(load(&paths, Some(&bad_t3)).is_err());
        assert!(!store_file(&paths).exists());

        let migrated = load(&paths, None).unwrap();
        assert_eq!(migrated.tasks.len(), 1);
        let t3 = seed_t3_db(&dir);
        let (slug_task, _) = add(
            &paths,
            None,
            NewTask {
                title: "Slug task".into(),
                project: Some("blockfield".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(slug_task.project_id, "blockfield");
        let refreshed = load(&paths, Some(&t3)).unwrap();
        let remapped = refreshed
            .tasks
            .iter()
            .find(|x| x.id == slug_task.id)
            .unwrap();
        assert_eq!(remapped.project_id, "p-bf");
        assert_eq!(remapped.project_name, "blockfield");
    }

    #[test]
    fn unbound_agent_cannot_mutate_or_return_owned_checklist_task() {
        let (_dir, paths) = fx("unbound-guard");
        let (t, _) = add(
            &paths,
            None,
            NewTask {
                title: "Owned".into(),
                project: Some("agentdeck".into()),
                owner_thread: Some("t-owner".into()),
                ..NewTask::default()
            },
        )
        .unwrap();

        let err = update(
            &paths,
            None,
            t.id,
            Actor::Agent { thread_id: None },
            TaskPatch {
                status: Some("running".into()),
                ..TaskPatch::default()
            },
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("belongs to thread t-owner"), "{err}");

        let err = return_to_backlog(
            &paths,
            None,
            Actor::Agent { thread_id: None },
            &[t.id],
            None,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("belongs to thread t-owner"), "{err}");

        // Reopen applies to closed tasks only.
        let err = update(
            &paths,
            None,
            t.id,
            Actor::Owner,
            TaskPatch {
                reopen: true,
                ..TaskPatch::default()
            },
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("is open"), "{err}");

        // Another thread may not reopen (and so unassign) the owner's task.
        let err = update(
            &paths,
            None,
            t.id,
            Actor::Agent {
                thread_id: Some("t-other".into()),
            },
            TaskPatch {
                reopen: true,
                ..TaskPatch::default()
            },
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("belongs to thread t-owner"), "{err}");
    }

    #[test]
    fn store_files_are_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, _) = fx("perms");
        let p = dir.join("x/tasks.json");
        save_json(&p, &serde_json::json!({"a": 1})).unwrap();
        assert_eq!(
            fs::metadata(&p).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let q = dir.join("x/notes.md");
        save_text(&q, "hi").unwrap();
        assert_eq!(
            fs::metadata(&q).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn close_needs_hex_sha_and_query_rejects_unknown_scope() {
        let (_dir, paths) = fx("hex-sha");
        let (t, _) = add(
            &paths,
            None,
            NewTask {
                title: "Ship".into(),
                project: Some("agentdeck".into()),
                owner_thread: Some("t-1".into()),
                ..NewTask::default()
            },
        )
        .unwrap();
        let close = |sha: &str| {
            update(
                &paths,
                None,
                t.id,
                Actor::Owner,
                TaskPatch {
                    close: Some(ClosePatch {
                        pr: "PR #1".into(),
                        sha: sha.into(),
                    }),
                    ..TaskPatch::default()
                },
            )
        };
        assert!(close("zzzzzzz").is_err());
        assert!(close("abc1234").is_ok());

        let all = load(&paths, None).unwrap().tasks;
        assert!(query(&all, "bogus", None, None, None).is_err());
        assert_eq!(query(&all, "closed", None, None, None).unwrap().len(), 1);
        assert!(query(&all, "backlog", None, None, None).unwrap().is_empty());
    }

    #[test]
    fn duplicate_ids_do_not_panic_or_double_count() {
        let (_dir, paths) = fx("dup-ids");
        let (t, _) = add(
            &paths,
            None,
            NewTask {
                title: "Dup".into(),
                project: Some("agentdeck".into()),
                ..NewTask::default()
            },
        )
        .unwrap();
        let (got, _, prog) = claim(&paths, None, "t-1", &[t.id, t.id], None, false).unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(prog, (0, 1));
        let (got, _, _) =
            return_to_backlog(&paths, None, Actor::Owner, &[t.id, t.id], None).unwrap();
        assert_eq!(got.len(), 1);
        assert!(got[0].is_backlog());
    }

    #[test]
    fn malformed_thread_alone_blocks_first_store_write() {
        let (_dir, paths) = fx("lone-bad-thread");
        let th = paths.state_dir.join("threads");
        fs::create_dir_all(&th).unwrap();
        fs::write(th.join("t-bad.json"), b"{oops").unwrap();
        let err = format!("{:#}", ensure_migrated(&paths, None).unwrap_err());
        assert!(err.contains("t-bad.json"), "{err}");
        let err = add(
            &paths,
            None,
            NewTask {
                title: "x".into(),
                project: Some("agentdeck".into()),
                ..NewTask::default()
            },
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("t-bad.json"), "{err:#}");
        assert!(!store_file(&paths).exists());

        // A malformed (non-array) checklist is detected too.
        fs::write(th.join("t-bad.json"), br#"{"checklist": "nope"}"#).unwrap();
        assert!(ensure_migrated(&paths, None).is_err());
        assert!(!store_file(&paths).exists());

        // An empty checklist is not legacy data.
        fs::write(th.join("t-bad.json"), br#"{"checklist": []}"#).unwrap();
        assert!(!migration_pending(&paths));
    }

    #[test]
    fn migration_pending_until_tasks_json_exists() {
        let (_dir, paths) = fx("pending");
        assert!(!migration_pending(&paths));
        let bl = paths.state_dir.join("coordinator/backlog");
        fs::create_dir_all(&bl).unwrap();
        fs::write(bl.join("x.json"), b"{bad").unwrap();
        assert!(migration_pending(&paths));
        assert!(ensure_migrated(&paths, None).is_err());
        assert!(migration_pending(&paths));
        fs::write(bl.join("x.json"), br#"{"next_id": 1, "items": []}"#).unwrap();
        ensure_migrated(&paths, None).unwrap();
        assert!(!migration_pending(&paths));
    }

    #[test]
    fn reclaim_without_status_keeps_progress() {
        let (_dir, paths) = fx("reclaim-status");
        let (t, _) = add(
            &paths,
            None,
            NewTask {
                title: "Owned".into(),
                project: Some("agentdeck".into()),
                owner_thread: Some("t-owner".into()),
                ..NewTask::default()
            },
        )
        .unwrap();
        claim(&paths, None, "t-owner", &[t.id], Some("running"), false).unwrap();
        let (got, _, _) = claim(&paths, None, "t-owner", &[t.id], None, false).unwrap();
        assert_eq!(got[0].status, "running");
        let (got, _, _) = claim(&paths, None, "t-owner", &[t.id], Some("review"), false).unwrap();
        assert_eq!(got[0].status, "review");
    }
}
