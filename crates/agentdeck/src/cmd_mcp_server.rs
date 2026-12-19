//! `agentdeck mcp-server`: stdio MCP server (plugin `mcp-server`) so a model
//! manages skills, the shared instructions and drift for every harness at
//! once instead of patching only its own, and keeps per-T3-thread working
//! state that survives provider switches. Newline-delimited JSON-RPC 2.0.

use std::collections::HashSet;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};

use agentdeck_coordinator::checkpoint::{
    CheckpointInput, CheckpointJudge, CheckpointVerdict, HeuristicCheckpointJudge,
    HttpCheckpointJudge, record_outcome,
};
use agentdeck_coordinator::hygiene::{check_disk_ok, find_stale_worktrees};
use agentdeck_coordinator::pool::{PoolSelection, select_coordinator};
use agentdeck_coordinator::t3_control::observe_thread_sqlite;
use agentdeck_core::shared::InstructionChoice;
use agentdeck_core::{Change, Paths, Registry, manage, plugins, sync, tasks, thread_state};
use serde_json::{Value, json};

use crate::cmd_coordinator;

const PROTOCOL: &str = "2025-06-18";

fn task_tools(project_name: &Value, task_id: &Value, thread: &Value) -> Vec<Value> {
    vec![
        json!({
            "name": "task_list",
            "description": "List tasks in the unified project backlog and thread checklists. Without `id`: compact rows (`ref` T-<n>, `project`, `status`, `owner_thread`, `pr`, `labels`, `note`). With `id`: full task including body, close_when, closed proof and history. `scope`: backlog (default: open tasks not in any checklist), checklist (tasks owned by this thread), closed, or all. `project` filters by T3 project name/id; `label` filters by label.",
            "inputSchema": {"type": "object", "properties": {
                "project": project_name,
                "id": task_id,
                "scope": {"type": "string", "enum": ["backlog", "checklist", "closed", "all"]},
                "label": {"type": "string"},
                "thread": thread
            }}
        }),
        json!({
            "name": "task_add",
            "description": "Create a task (`T-<n>`). Defaults to the current thread's T3 project backlog; pass `project` for another T3 project, or `in_checklist: true` to place it directly in this thread's checklist. Pass `pr` (e.g. \"PR #70\") when linked to a pull request.",
            "inputSchema": {"type": "object", "required": ["title"], "properties": {
                "title": {"type": "string"},
                "project": project_name,
                "body": {"type": "string", "description": "Report, evidence paths, repo@sha"},
                "close_when": {"type": "string", "description": "Closing criterion"},
                "pr": {"type": "string", "description": "Optional linked PR (e.g. PR #70 or owner/repo#70)"},
                "note": {"type": "string", "description": "One-line current status note"},
                "labels": {"type": "array", "items": {"type": "string"}},
                "links": {"type": "array", "items": {"type": "string"}},
                "in_checklist": {"type": "boolean", "description": "True to add directly to this thread's checklist instead of the backlog"},
                "status": {"type": "string", "enum": ["todo", "running", "review", "blocked"], "description": "Initial checklist status (only with in_checklist: true)"},
                "thread": thread
            }}
        }),
        json!({
            "name": "task_claim",
            "description": "Move one or more open tasks from the backlog into this thread's checklist (removing them from the backlog). Refuses tasks already in another live thread's checklist unless `steal: true`.",
            "inputSchema": {"type": "object", "required": ["ids"], "properties": {
                "ids": {"type": "array", "items": task_id},
                "status": {"type": "string", "enum": ["todo", "running", "review", "blocked"]},
                "steal": {"type": "boolean", "description": "Take over a task currently in another thread's checklist"},
                "thread": thread
            }}
        }),
        json!({
            "name": "task_return",
            "description": "Return one or more open tasks from this thread's checklist back to the backlog (for deferred or unstarted work). Appends optional `note` to history.",
            "inputSchema": {"type": "object", "required": ["ids"], "properties": {
                "ids": {"type": "array", "items": task_id},
                "note": {"type": "string", "description": "Why the task is returning to the backlog"},
                "thread": thread
            }}
        }),
        json!({
            "name": "task_update",
            "description": "Update a task (`T-<n>`): replace metadata (`title`, `body`, `close_when`, `pr`, `project`, `labels`, `links`, `note`), append `history_note`, change checklist `status` (todo/running/review/blocked), or close with proof: `close` ({pr, sha}) after merge+green CI, `done` (evidence) for work without a PR, `reject` (reason) to close without a fix, or `reopen: true` on a closed task (always returns to backlog). Owner-side tasks without a PR can also be closed directly by the owner in agentdeck GUI.",
            "inputSchema": {"type": "object", "required": ["id"], "properties": {
                "id": task_id,
                "title": {"type": "string"},
                "body": {"type": "string"},
                "close_when": {"type": "string"},
                "pr": {"type": "string"},
                "project": project_name,
                "labels": {"type": "array", "items": {"type": "string"}},
                "links": {"type": "array", "items": {"type": "string"}},
                "note": {"type": "string"},
                "history_note": {"type": "string", "description": "Append a dated line to task history"},
                "status": {"type": "string", "enum": ["todo", "running", "review", "blocked"]},
                "close": {"type": "object", "required": ["pr", "sha"], "properties": {"pr": {"type": "string"}, "sha": {"type": "string"}}},
                "reject": {"type": "string", "description": "Close without a fix: the reason (obsolete, duplicate, declined)"},
                "done": {"type": "string", "description": "Close work that has no PR: what was done and how it was verified"},
                "reopen": {"type": "boolean"},
                "thread": thread
            }}
        }),
    ]
}

fn tools() -> Value {
    let project = json!({
        "type": "string",
        "description": "Absolute path of a repository for a project-only skill (<project>/.agents/skills, linked into .claude/skills). Omit for every harness."
    });
    let project_name = json!({
        "type": "string",
        "description": "T3 Code project name or project_id (e.g. blockfield, Blockfield Launcher). Omit to default to this thread's T3 project."
    });
    let task_id = json!({
        "oneOf": [{"type": "integer"}, {"type": "string"}],
        "description": "Task id (integer or T-<n>, e.g. 42 or \"T-42\")"
    });
    let thread = json!({
        "type": "string",
        "description": "T3 thread id. Omit to use this session's thread (T3CODE_THREAD_ID)."
    });
    let mut list = match json!([
        {
            "name": "skills_list",
            "description": "Every skill the harnesses see: name, origin (own, installed, plugin, project, harness, system), description, whether the model may invoke it, per-harness problems, and conflicts (shadowed copies, a shared skill shadowing a Codex system skill, a harness keeping its own copy, a project skill overriding a global one).",
            "inputSchema": {"type": "object", "properties": {"project": project}}
        },
        {
            "name": "skill_install",
            "description": "Install a skill for every harness (or one project). Source: a local dir, owner/repo, owner/repo/sub/dir or a github.com URL; pass `skill` when the source holds several. Refuses names that would shadow a Codex system or plugin skill, and an existing skill unless replace is true.",
            "inputSchema": {"type": "object", "required": ["source"], "properties": {
                "source": {"type": "string"},
                "skill": {"type": "string", "description": "Skill name to pick from a multi-skill source"},
                "project": project,
                "replace": {"type": "boolean"}
            }}
        },
        {
            "name": "skill_remove",
            "description": "Remove a shared or project skill from every harness (backed up first). Plugin, harness-managed and system skills are refused with how to remove them.",
            "inputSchema": {"type": "object", "required": ["name"], "properties": {"name": {"type": "string"}, "project": project}}
        },
        {
            "name": "skill_invocation",
            "description": "Let the model invoke a skill on its own (model=true) or only when the user calls it (model=false). Sets Claude's disable-model-invocation and Codex's implicit-invocation policy.",
            "inputSchema": {"type": "object", "required": ["name", "model"], "properties": {"name": {"type": "string"}, "model": {"type": "boolean"}, "project": project}}
        },
        {
            "name": "instructions_read",
            "description": "The shared global instructions every harness links to, with agentdeck's managed blocks shown as one-line notes, and the link state of each harness file.",
            "inputSchema": {"type": "object", "properties": {}}
        },
        {
            "name": "instructions_edit",
            "description": "Edit the shared global instructions for every harness: replace the exact, unique `old` text with `new` (empty `new` deletes it), or with `old` empty append `new` as new rules. Managed agentdeck blocks cannot be edited. Returns the diff.",
            "inputSchema": {"type": "object", "required": ["old", "new"], "properties": {"old": {"type": "string"}, "new": {"type": "string"}}}
        },
        {
            "name": "drift_list",
            "description": "Drift between harnesses and agentdeck's shared state: additive items (safe to apply) and decisions (need a choice).",
            "inputSchema": {"type": "object", "properties": {}}
        },
        {
            "name": "drift_apply",
            "description": "Apply every additive drift item (relink skills and instructions, restore agentdeck blocks). Decisions stay.",
            "inputSchema": {"type": "object", "properties": {}}
        },
        {
            "name": "state_read",
            "description": "Saved working state of this T3 thread (or the thread it was forked from): the snapshot (goal, scope, done, next), the owner's verbatim decisions, run phase/mandate, Owner Inbox and Assumptions. Read it first after a handoff, compaction, limit pause or \"continue\". Returns `state_stale` (true when the snapshot lags checklist movement) and `checklist_updates_since_state`.",
            "inputSchema": {"type": "object", "properties": {"thread": thread}}
        },
        {
            "name": "state_write",
            "description": "Save this T3 thread's working state. `state` replaces the snapshot (first line = the goal; cite issues and files instead of copying them; max 16 KiB) and resets freshness tracking. `decision` appends one owner decision or consent verbatim with a timestamp; decisions are never removed. `phase` sets the run phase (intake, running, sleeping_for_quota, completed), `mandate` the structured Run Mandate, `sleep_until` an RFC3339 deadline (null clears it), `record_checkpoint` records a Checkpoint (refused while `state_stale`).",
            "inputSchema": {"type": "object", "properties": {
                "state": {"type": "string"},
                "decision": {"type": "string"},
                "phase": {"type": "string", "enum": ["intake", "running", "sleeping_for_quota", "completed"]},
                "mandate": {"type": "object", "description": "Structured Run Mandate (project, allowed_hosts, allowed_apps, allow_releases, fix_forward_max, review_rounds_max, notes)"},
                "sleep_until": {"type": ["string", "null"], "description": "RFC3339 UTC deadline while sleeping_for_quota; null clears it"},
                "record_checkpoint": {"type": "boolean"},
                "thread": thread
            }}
        },
        {
            "name": "owner_inbox_add",
            "description": "Park one branch in the Owner Inbox: work that physically needs the owner (credentials, manual external actions) or exceeds the Run Mandate. Only that branch parks; the rest of the backlog continues. `action` is the ready command, script path or link for the owner.",
            "inputSchema": {"type": "object", "required": ["title", "reason", "action"], "properties": {
                "title": {"type": "string"},
                "reason": {"type": "string"},
                "action": {"type": "string"},
                "id": {"type": "string", "description": "Caller-provided slug; generated as inbox-N when omitted"},
                "blocked_items": {"type": "array", "items": {"type": "string"}},
                "thread": thread
            }}
        },
        {
            "name": "owner_inbox_resolve",
            "description": "Mark one Owner Inbox item resolved (the owner handled it or it lapsed).",
            "inputSchema": {"type": "object", "required": ["id"], "properties": {
                "id": {"type": "string"},
                "thread": thread
            }}
        },
        {
            "name": "owner_inbox_list",
            "description": "List this thread's Owner Inbox items, open ones first. Pass `include_resolved: true` to also see resolved items.",
            "inputSchema": {"type": "object", "properties": {
                "include_resolved": {"type": "boolean"},
                "thread": thread
            }}
        },
        {
            "name": "assumption_add",
            "description": "Record one reversible autonomous decision (product or technical detail) with a revert hint, so the owner can review or override it in the Run Summary.",
            "inputSchema": {"type": "object", "required": ["decision", "rationale", "revert_hint"], "properties": {
                "decision": {"type": "string"},
                "rationale": {"type": "string"},
                "revert_hint": {"type": "string"},
                "id": {"type": "string", "description": "Caller-provided slug; generated as asm-N when omitted"},
                "thread": thread
            }}
        },
        {
            "name": "assumption_list",
            "description": "List this thread's recorded Assumptions.",
            "inputSchema": {"type": "object", "properties": {"thread": thread}}
        },
        {
            "name": "coordinator_next_target",
            "description": "Select the best Coordinator Pool target from live T3 usage caches (fullest 5h window while guarding weekly reserve), or return sleeping_for_quota with wake_at when all entries are exhausted, plus whether proactive rotation is recommended.",
            "inputSchema": {"type": "object", "properties": {
                "current_instance": {"type": "string", "description": "Current T3 provider instance id (defaults to the thread's observed instance)"},
                "current_model": {"type": "string", "description": "Current model id (defaults to the thread's observed model)"},
                "thread": thread
            }}
        },
        {
            "name": "coordinator_checkpoint_check",
            "description": "Check whether this Coordinator thread is at a clean Checkpoint boundary. Refuses immediately if `state_stale` is true; otherwise checks soft thresholds / milestone / active children / hazards and returns { should_checkpoint, state_stale, confidence, reason, recommended_target }.",
            "inputSchema": {"type": "object", "properties": {
                "milestone_just_completed": {"type": "boolean"},
                "run_count_since_checkpoint": {"type": "integer"},
                "item_count_since_checkpoint": {"type": "integer"},
                "active_children": {"type": "integer"},
                "recent_events_tail": {"type": "array", "items": {"type": "string"}},
                "current_instance": {"type": "string"},
                "current_model": {"type": "string"},
                "thread": thread
            }}
        },
        {
            "name": "coordinator_hygiene_check",
            "description": "Check free disk space on the workspace partition against [coordinator] min_free_disk_gb and optionally list clean merged git worktrees under `work_dir`.",
            "inputSchema": {"type": "object", "properties": {
                "path": {"type": "string", "description": "Directory to inspect; defaults to the server's current working directory"},
                "work_dir": {"type": "string", "description": "Optional directory containing git worktrees/clones to scan for clean merged checkouts"}
            }}
        },
        {
            "name": "drift_resolve",
            "description": "Resolve one instruction-file decision from drift_list: `shared` makes the file a link to the shared instructions (its local text is backed up), `local` makes the file's text the shared instructions.",
            "inputSchema": {"type": "object", "required": ["path", "choice"], "properties": {
                "path": {"type": "string"},
                "choice": {"type": "string", "enum": ["shared", "local"]}
            }}
        },
        {
            "name": "quota_check",
            "description": "Live 5-hour and weekly quota left on T3 provider instances, from T3 usage caches. Without the router, consider checking before `delegate_task`. Unhealthy targets or those under 1% in a window report `available: false`. A missing cache reports unknown windows as available. A window past its reset time counts as full. `stale: true` means T3 has not refreshed the cache within the usage stale threshold (see `checked_at`, `age_seconds`), so the numbers may be outdated.",
            "inputSchema": {
                "type": "object",
                "required": ["targets"],
                "properties": {
                    "targets": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "required": ["instance", "model"],
                            "properties": {
                                "instance": {"type": "string", "description": "T3 providerInstanceId"},
                                "model": {"type": "string", "description": "Model slug; picks the per-model window where a provider has several"}
                            }
                        }
                    }
                }
            }
        },
        {
            "name": "route_batch",
            "description": "Pre-route a wave of 2 or more delegate launches in batched judge requests and warm the 10-minute routing cache. Call before launching 2+ delegates in one turn with the exact tool names and input payloads you will launch, then launch with the same payloads (a changed payload misses the cache). Returns compact per-launch results (target, source, jevChannel, jevCache, confidence, briefHintIndex, warnings/confidenceWarning messages, validation, or truncated error) plus deduplicated top-level briefHints in input order; append briefHints[briefHintIndex] verbatim to the task when present. A null target has a summary in `reason`. Pass `verbose: true` for the full `agentdeck route` JSON, including `exclusionReason` for each ineligible candidate.",
            "inputSchema": {
                "type": "object",
                "required": ["launches"],
                "properties": {
                    "launches": {
                        "type": "array",
                        "description": "Planned delegation tool calls in launch order",
                        "items": {
                            "type": "object",
                            "required": ["tool", "input"],
                            "properties": {
                                "tool": {
                                    "type": "string",
                                    "description": "Launch tool name as the hook sees it (e.g. mcp__t3-code__delegate_task, delegate_task, Agent)"
                                },
                                "input": {
                                    "type": "object",
                                    "description": "Exact tool input payload to launch"
                                },
                                "effort": {
                                    "type": "string",
                                    "enum": ["medium", "high", "xhigh"],
                                    "description": "Optional reasoning effort override"
                                }
                            }
                        }
                    },
                    "harness": {
                        "type": "string",
                        "description": "Optional caller harness (claude, codex, agy, opencode, shell) used to resolve source when source is omitted"
                    },
                    "source": {
                        "type": "string",
                        "description": "Optional caller T3 provider instance id (overrides harness/process detection)"
                    },
                    "verbose": {
                        "type": "boolean",
                        "description": "Return the full `agentdeck route` JSON per launch (rankings, candidate tables, brief hints). Defaults to false (compact output)."
                    }
                }
            }
        }
    ]) {
        Value::Array(arr) => arr,
        _ => Vec::new(),
    };
    list.extend(task_tools(&project_name, &task_id, &thread));
    Value::Array(list)
}

fn home() -> anyhow::Result<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| anyhow::anyhow!("HOME is not set"))
}

fn str_arg<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

fn project_arg(args: &Value) -> anyhow::Result<Option<PathBuf>> {
    match str_arg(args, "project") {
        None => Ok(None),
        Some(p) => {
            let p = PathBuf::from(p);
            if !p.is_absolute() || !p.is_dir() {
                anyhow::bail!("project must be an existing absolute dir");
            }
            Ok(Some(p))
        }
    }
}

// Tasks (backlog + checklists) stay with mcp-server; only these need the coordinator plugin.
const COORDINATOR_TOOLS: [&str; 8] = [
    "owner_inbox_add",
    "owner_inbox_resolve",
    "owner_inbox_list",
    "assumption_add",
    "assumption_list",
    "coordinator_next_target",
    "coordinator_checkpoint_check",
    "coordinator_hygiene_check",
];

fn coordinator_enabled(paths: &Paths) -> bool {
    Registry::load(paths).is_ok_and(|r| plugins::plugin_enabled(&r, plugins::PLUGIN_COORDINATOR))
}

fn router_enabled(paths: &Paths) -> bool {
    Registry::load(paths).is_ok_and(|r| plugins::plugin_enabled(&r, plugins::PLUGIN_ROUTER))
}

fn session_thread() -> Option<String> {
    std::env::var(thread_state::THREAD_ENV)
        .ok()
        .filter(|s| !s.is_empty())
}

fn thread_arg(args: &Value) -> anyhow::Result<String> {
    str_arg(args, "thread")
        .map(str::to_string)
        .or_else(session_thread)
        .ok_or_else(|| {
            anyhow::anyhow!("no T3 thread: pass `thread` (this session has no T3CODE_THREAD_ID)")
        })
}

/// Resolve a thread ID for mutating task tools: when this MCP session is bound
/// to `T3CODE_THREAD_ID`, reject any explicit `thread` that differs from it.
fn write_thread_arg(args: &Value) -> anyhow::Result<String> {
    if let (Some(req), Some(own)) = (str_arg(args, "thread"), session_thread())
        && req != own
    {
        anyhow::bail!("cannot mutate tasks for thread {req:?} from session thread {own:?}");
    }
    thread_arg(args)
}

/// Optional variant of `write_thread_arg` for task mutations where an unbound
/// session may omit `thread`.
fn optional_write_thread_arg(args: &Value) -> anyhow::Result<Option<String>> {
    let explicit = str_arg(args, "thread");
    let own = session_thread();
    if let (Some(req), Some(own_tid)) = (explicit, &own)
        && req != own_tid
    {
        anyhow::bail!("cannot mutate tasks for thread {req:?} from session thread {own_tid:?}");
    }
    Ok(explicit.map(str::to_string).or(own))
}

/// Resolve `(current_instance, current_model)` for pool hysteresis/proactive rotation:
/// explicit `current_model` wins, else prefer the thread's observed model whenever the
/// observed instance matches `current_instance`, else fall back to the first pool entry.
fn resolve_current_pool_key(
    cfg: &agentdeck_coordinator::CoordinatorConfig,
    args: &Value,
    observed_inst: Option<&str>,
    observed_model: Option<&str>,
) -> Option<(String, String)> {
    let current_instance = str_arg(args, "current_instance").or(observed_inst)?;
    let current_model = str_arg(args, "current_model")
        .or_else(|| {
            (observed_inst == Some(current_instance))
                .then_some(observed_model)
                .flatten()
        })
        .or_else(|| {
            cfg.pool
                .iter()
                .find(|e| e.instance_id == current_instance)
                .map(|e| e.model.as_str())
        })?;
    Some((current_instance.to_string(), current_model.to_string()))
}

fn describe(changes: &[Change]) -> Vec<String> {
    changes
        .iter()
        .map(agentdeck_core::shared::describe_mcp_change)
        .collect()
}

fn skill_dir(
    paths: &Paths,
    home: &Path,
    name: &str,
    project: Option<&Path>,
) -> anyhow::Result<PathBuf> {
    let candidates: Vec<PathBuf> = match project {
        Some(p) => vec![manage::project_skills_dir(p).join(name)],
        None => agentdeck_core::shared::configured_sources(paths, home)
            .into_iter()
            .rev()
            .map(|d| d.join(name))
            .collect(),
    };
    candidates
        .into_iter()
        .find(|d| d.join("SKILL.md").is_file() && !d.is_symlink())
        .ok_or_else(|| {
            anyhow::anyhow!(
                "no editable skill named {name} (plugin and harness skills are managed elsewhere)"
            )
        })
}

async fn call(paths: &Paths, name: &str, args: &Value) -> anyhow::Result<Value> {
    let home = home()?;
    match name {
        "skills_list" => {
            let project = project_arg(args)?;
            let (skills, conflicts) = manage::list_skills(paths, &home, project.as_deref());
            Ok(json!({ "skills": skills, "conflicts": conflicts }))
        }
        "skill_install" => {
            let source =
                str_arg(args, "source").ok_or_else(|| anyhow::anyhow!("source is required"))?;
            let project = project_arg(args)?;
            let root = manage::fetch(source, &paths.state_dir)?;
            let found = manage::find_skills(&root);
            let pick = str_arg(args, "skill");
            let src = match (pick, found.as_slice()) {
                (Some(n), _) => found
                    .iter()
                    .find(|d| d.file_name().is_some_and(|f| f == n))
                    .cloned()
                    .ok_or_else(|| anyhow::anyhow!("{source} has no skill {n}"))?,
                (None, [one]) => one.clone(),
                (None, []) => anyhow::bail!("{source} has no SKILL.md"),
                (None, many) => anyhow::bail!(
                    "{source} holds several skills, pass `skill`: {}",
                    many.iter()
                        .filter_map(|d| d.file_name().map(|f| f.to_string_lossy().into_owned()))
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            };
            let replace = args
                .get("replace")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let (skill, changes) =
                manage::plan_install(paths, &home, &src, source, project.as_deref(), replace)?;
            match &project {
                Some(_) => agentdeck_core::apply_changes(&changes)?,
                None => manage::apply_skills(paths, &home, &changes)?,
            }
            Ok(json!({ "installed": skill, "changes": describe(&changes) }))
        }
        "skill_remove" => {
            let skill = str_arg(args, "name").ok_or_else(|| anyhow::anyhow!("name is required"))?;
            let project = project_arg(args)?;
            let changes = manage::plan_remove(paths, &home, skill, project.as_deref())?;
            match &project {
                Some(_) => agentdeck_core::apply_changes(&changes)?,
                None => manage::apply_skills(paths, &home, &changes)?,
            }
            Ok(json!({ "removed": skill, "changes": describe(&changes) }))
        }
        "skill_invocation" => {
            let skill = str_arg(args, "name").ok_or_else(|| anyhow::anyhow!("name is required"))?;
            let model = args
                .get("model")
                .and_then(Value::as_bool)
                .ok_or_else(|| anyhow::anyhow!("model must be true or false"))?;
            let project = project_arg(args)?;
            let dir = skill_dir(paths, &home, skill, project.as_deref())?;
            let changes = manage::plan_invocation(&dir, model)?;
            match &project {
                Some(_) => agentdeck_core::apply_changes(&changes)?,
                // Antigravity gets copies, so they must be refreshed too.
                None => manage::apply_skills(paths, &home, &changes)?,
            }
            Ok(json!({ "skill": skill, "model_invocable": model, "changes": describe(&changes) }))
        }
        "instructions_read" => Ok(serde_json::to_value(manage::read_instructions(&home)?)?),
        "instructions_edit" => {
            let old = args.get("old").and_then(Value::as_str).unwrap_or("");
            let new = args.get("new").and_then(Value::as_str).unwrap_or("");
            let changes = manage::plan_instructions_edit(&home, &paths.state_dir, old, new)?;
            agentdeck_core::apply_changes(&changes)?;
            Ok(json!({ "changes": describe(&changes) }))
        }
        "drift_list" => {
            let t3 = agentdeck_core::t3::t3_root().ok();
            Ok(json!({ "items": sync::gather(paths, &home, t3.as_deref())? }))
        }
        "drift_apply" => {
            let t3 = agentdeck_core::t3::t3_root().ok();
            let changes = sync::apply_additive(paths, &home, t3.as_deref())?;
            Ok(json!({ "changes": describe(&changes) }))
        }
        "drift_resolve" => {
            let path = str_arg(args, "path").ok_or_else(|| anyhow::anyhow!("path is required"))?;
            let choice = match str_arg(args, "choice") {
                Some("shared") => InstructionChoice::UseShared,
                Some("local") => InstructionChoice::UseLocal,
                _ => anyhow::bail!("choice must be shared or local"),
            };
            let plan = agentdeck_core::shared::plan_instruction_resolution(
                &home,
                &paths.state_dir,
                Path::new(path),
                choice,
            )?;
            agentdeck_core::shared::apply_instruction_resolution(&home, &plan)?;
            Ok(json!({ "diff": plan.diff, "changes": describe(&plan.changes) }))
        }
        "quota_check" => {
            let targets = args
                .get("targets")
                .and_then(Value::as_array)
                .ok_or_else(|| anyhow::anyhow!("targets must be an array"))?;
            let root = agentdeck_core::t3::t3_root()?;
            let at = |t: Option<i64>| t.map(cmd_coordinator::format_utc_rfc3339);
            let stale_seconds = agentdeck_core::registry::Registry::load(paths)
                .ok()
                .map_or(agentdeck_core::settings::DEFAULT_STALE_SECONDS, |reg| {
                    agentdeck_core::settings::usage_poll(&reg).1
                }) as i64;
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs() as i64);
            let results: Vec<Value> = targets
                .iter()
                .map(|t| {
                    let instance = t["instance"].as_str().unwrap_or("");
                    let model = t["model"].as_str().unwrap_or("");
                    let q = agentdeck_coordinator::pool::quota_from_t3_cache_at(&root, instance, model, now);
                    let age_seconds = q.checked_at.map(|c| now.saturating_sub(c));
                    let stale = q.healthy && age_seconds.is_none_or(|a| a > stale_seconds);
                    let left = |p: Option<f64>| p.is_none_or(|p| p >= 1.0);
                    json!({
                        "instance": instance,
                        "model": model,
                        "available": q.healthy && left(q.five_hour_remaining_pct) && left(q.weekly_remaining_pct),
                        "healthy": q.healthy,
                        "five_hour_remaining_pct": q.five_hour_remaining_pct,
                        "five_hour_resets_at": at(q.five_hour_resets_at),
                        "weekly_remaining_pct": q.weekly_remaining_pct,
                        "weekly_resets_at": at(q.weekly_resets_at),
                        "checked_at": at(q.checked_at),
                        "age_seconds": age_seconds,
                        "stale": stale,
                    })
                })
                .collect();
            Ok(json!({ "results": results }))
        }
        "route_batch" if !router_enabled(paths) => {
            anyhow::bail!("the agentdeck router plugin is disabled")
        }
        "route_batch" => {
            let launches = args
                .get("launches")
                .and_then(Value::as_array)
                .ok_or_else(|| anyhow::anyhow!("launches must be an array"))?;
            let verbose = args
                .get("verbose")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let env = agentdeck_router::route::Env::from_env()?;
            let opts = agentdeck_router::route::BatchOptions {
                harness: str_arg(args, "harness").map(str::to_string),
                source: str_arg(args, "source").map(str::to_string),
                budget: agentdeck_router::route::BATCH_BUDGET,
            };
            let results = agentdeck_router::route::route_batch(&env, launches, opts).await?;
            if verbose {
                Ok(json!({ "results": results }))
            } else {
                Ok(compact_route_batch(results))
            }
        }
        "state_read" => {
            let id = thread_arg(args)?;
            let t3 = agentdeck_core::t3::t3_root().ok();
            // An unreadable store must not look like an empty checklist.
            let thread_tasks = tasks::tasks_for_thread(paths, t3.as_deref(), &id)?;
            let open_tasks = thread_tasks.iter().filter(|t| t.is_open()).count();
            let checklist_rows: Vec<Value> = thread_tasks
                .iter()
                .map(|t| {
                    json!({
                        "id": t.id,
                        "ref": t.code(),
                        "project_id": t.project_id,
                        "project": t.project_name,
                        "title": t.title,
                        "status": t.status,
                        "pr": t.pr,
                        "note": t.note,
                        "links": t.links,
                    })
                })
                .collect();
            match thread_state::read(paths, t3.as_deref(), &id)? {
                Some(f) => {
                    let stale = f.data.state_stale();
                    let mut v = serde_json::to_value(f)?;
                    v["state_stale"] = json!(stale);
                    v["checklist"] = json!(checklist_rows);
                    v["open_tasks"] = json!(open_tasks);
                    Ok(v)
                }
                None => Ok(json!({
                    "thread": id,
                    "state": null,
                    "state_stale": false,
                    "checklist_updates_since_state": 0,
                    "checklist": checklist_rows,
                    "open_tasks": open_tasks,
                })),
            }
        }
        "state_write" => {
            let id = thread_arg(args)?;
            let t3 = agentdeck_core::t3::t3_root().ok();
            let t3r = t3.as_deref();
            let state = args.get("state").and_then(Value::as_str);
            let decision = str_arg(args, "decision");
            let has_snapshot = state.is_some() || decision.is_some_and(|s| !s.is_empty());
            let phase: Option<thread_state::RunPhase> = match args.get("phase") {
                None | Some(Value::Null) => None,
                Some(v) => Some(serde_json::from_value(v.clone())?),
            };
            // The MCP can never self-grant an owner mandate: any `mandate`
            // written here lands with `owner_granted = false` (only the owner
            // via GUI or `grant-mandate` sets a trusted grant). A call that
            // does NOT touch `mandate` preserves the existing grant.
            let mandate: Option<thread_state::RunMandate> = match args.get("mandate") {
                None | Some(Value::Null) => None,
                Some(v) => {
                    let mut m: thread_state::RunMandate = serde_json::from_value(v.clone())?;
                    m.owner_granted = false;
                    // Core keeps an owner revoke when the scope is unchanged.
                    m.revoked = false;
                    Some(m)
                }
            };
            let sleep_until: Option<Option<String>> = match args.get("sleep_until") {
                None => None,
                Some(Value::Null) => Some(None),
                Some(v) => match v.as_str() {
                    Some("") => Some(None),
                    Some(s) => Some(Some(s.to_string())),
                    None => anyhow::bail!("sleep_until must be an RFC3339 string or null"),
                },
            };
            let record_checkpoint = args
                .get("record_checkpoint")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            // Cross-thread protection: a session bound to T3CODE_THREAD_ID must
            // not mutate another thread's run phase or mandate.
            if (phase.is_some() || mandate.is_some())
                && let Some(own_thread) = session_thread()
                && own_thread != id
            {
                anyhow::bail!(
                    "cannot mutate phase or mandate on thread {id:?} from session thread {own_thread:?}"
                );
            }
            let meta_requested =
                phase.is_some() || mandate.is_some() || sleep_until.is_some() || record_checkpoint;
            if !has_snapshot && !meta_requested {
                anyhow::bail!(
                    "pass state, decision, phase, mandate, sleep_until or record_checkpoint"
                );
            }
            let (checkpoint_run_count, checkpoint_item_count) = if record_checkpoint {
                t3r.and_then(|root| observe_thread_sqlite(root, &id).ok().flatten())
                    .map(|o| (Some(o.run_count), Some(o.item_count)))
                    .unwrap_or((None, None))
            } else {
                (None, None)
            };
            // ONE atomic locked transaction: snapshot, decision, phase,
            // mandate, sleep_until and checkpoint baselines commit together.
            let current = thread_state::apply_state_update(
                paths,
                t3r,
                &id,
                thread_state::StateUpdate {
                    state,
                    decision,
                    phase,
                    mandate,
                    sleep_until,
                    record_checkpoint,
                    checkpoint_run_count,
                    checkpoint_item_count,
                },
            )?;
            let stale = current.state_stale();
            let mut out = json!({
                "thread": id,
                "updated": current.updated,
                "decisions": current.decisions.len(),
                "phase": current.phase,
                "state_stale": stale,
                "checklist_updates_since_state": current.checklist_updates_since_state,
                "checkpoint_count": current.checkpoint_count,
            });
            if stale {
                out["warning"] =
                    json!("state is stale: rewrite the snapshot before the next Checkpoint");
            }
            Ok(out)
        }
        "owner_inbox_add"
        | "owner_inbox_resolve"
        | "owner_inbox_list"
        | "assumption_add"
        | "assumption_list"
        | "coordinator_next_target"
        | "coordinator_checkpoint_check"
        | "coordinator_hygiene_check"
            if !coordinator_enabled(paths) =>
        {
            anyhow::bail!("the agentdeck coordinator plugin is disabled")
        }
        "task_list" => {
            let t3 = agentdeck_core::t3::t3_root().ok();
            let store = tasks::load_and_reconcile(paths, t3.as_deref())?;
            if let Some(id_val) = args.get("id").filter(|v| !v.is_null()) {
                let id = tasks::parse_task_id(id_val)?;
                let t = store
                    .tasks
                    .into_iter()
                    .find(|t| t.id == id)
                    .ok_or_else(|| anyhow::anyhow!("no task T-{id}"))?;
                let mut v = serde_json::to_value(&t)?;
                v["ref"] = json!(t.code());
                return Ok(v);
            }
            let scope = str_arg(args, "scope").unwrap_or("backlog");
            let label = str_arg(args, "label");
            let project_filter = match str_arg(args, "project") {
                Some(p) => Some(tasks::resolve_project(t3.as_deref(), Some(p), None)?.0),
                None => None,
            };
            let thread_filter = if scope == "checklist" {
                Some(thread_arg(args)?)
            } else {
                str_arg(args, "thread").map(str::to_string)
            };
            let rows: Vec<Value> = tasks::query(
                &store.tasks,
                scope,
                thread_filter.as_deref(),
                project_filter.as_deref(),
                label,
            )?
            .into_iter()
            .map(|t| {
                json!({
                    "id": t.id,
                    "ref": t.code(),
                    "project_id": t.project_id,
                    "project": t.project_name,
                    "title": t.title,
                    "status": t.status,
                    "owner_thread": t.owner_thread,
                    "pr": t.pr,
                    "labels": t.labels,
                    "links": t.links,
                    "note": t.note,
                    "updated": t.updated,
                })
            })
            .collect();
            Ok(json!({ "scope": scope, "items": rows }))
        }
        "task_add" => {
            let t3 = agentdeck_core::t3::t3_root().ok();
            let in_checklist = args
                .get("in_checklist")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let tid = if in_checklist {
                Some(write_thread_arg(args)?)
            } else {
                optional_write_thread_arg(args)?
            };
            let mut new: tasks::NewTask = serde_json::from_value(args.clone())?;
            // Resolve project from session thread when omitted, but only assign
            // `owner_thread` when `in_checklist: true`.
            if new.project.is_none()
                && !in_checklist
                && let Some(ref session_tid) = tid
            {
                let (pid, _) = tasks::resolve_project(t3.as_deref(), None, Some(session_tid))?;
                new.project = Some(pid);
            }
            new.owner_thread = if in_checklist { tid } else { None };
            let (t, report) = tasks::add(paths, t3.as_deref(), new)?;
            if let Some(r) = report {
                crate::sync_watch::notify_send("Координатор".into(), r.text());
            }
            Ok(json!({
                "id": t.id,
                "ref": t.code(),
                "project_id": t.project_id,
                "project": t.project_name,
                "status": t.status,
                "owner_thread": t.owner_thread,
            }))
        }
        "task_claim" => {
            let tid = write_thread_arg(args)?;
            let t3 = agentdeck_core::t3::t3_root().ok();
            let ids_val = args
                .get("ids")
                .ok_or_else(|| anyhow::anyhow!("ids is required"))?;
            let ids = tasks::parse_task_ids(ids_val)?;
            let status = str_arg(args, "status");
            let steal = args.get("steal").and_then(Value::as_bool).unwrap_or(false);
            let (claimed, report, (done, total)) =
                tasks::claim(paths, t3.as_deref(), &tid, &ids, status, steal)?;
            if let Some(r) = report {
                crate::sync_watch::notify_send("Координатор".into(), r.text());
            }
            let refs: Vec<String> = claimed.iter().map(tasks::Task::code).collect();
            Ok(json!({
                "thread": tid,
                "claimed": refs,
                "done": done,
                "total": total,
            }))
        }
        "task_return" => {
            let tid = write_thread_arg(args)?;
            let t3 = agentdeck_core::t3::t3_root().ok();
            let ids_val = args
                .get("ids")
                .ok_or_else(|| anyhow::anyhow!("ids is required"))?;
            let ids = tasks::parse_task_ids(ids_val)?;
            let note = str_arg(args, "note");
            let (returned, report, (done, total)) = tasks::return_to_backlog(
                paths,
                t3.as_deref(),
                tasks::Actor::Agent {
                    thread_id: Some(tid.clone()),
                },
                &ids,
                note,
            )?;
            if let Some(r) = report {
                crate::sync_watch::notify_send("Координатор".into(), r.text());
            }
            let refs: Vec<String> = returned.iter().map(tasks::Task::code).collect();
            Ok(json!({
                "thread": tid,
                "returned": refs,
                "done": done,
                "total": total,
            }))
        }
        "task_update" => {
            let t3 = agentdeck_core::t3::t3_root().ok();
            let id_val = args
                .get("id")
                .ok_or_else(|| anyhow::anyhow!("id is required"))?;
            let id = tasks::parse_task_id(id_val)?;
            let mut patch: tasks::TaskPatch = serde_json::from_value(args.clone())?;
            patch.owner_close = None; // MCP agents cannot forge owner_close
            let tid = optional_write_thread_arg(args)?;
            let (t, report) = tasks::update(
                paths,
                t3.as_deref(),
                id,
                tasks::Actor::Agent { thread_id: tid },
                patch,
            )?;
            if let Some(r) = report {
                crate::sync_watch::notify_send("Координатор".into(), r.text());
            }
            Ok(json!({
                "id": t.id,
                "ref": t.code(),
                "project_id": t.project_id,
                "project": t.project_name,
                "status": t.status,
                "owner_thread": t.owner_thread,
                "updated": t.updated,
            }))
        }
        "owner_inbox_add" => {
            let id = thread_arg(args)?;
            let t3 = agentdeck_core::t3::t3_root().ok();
            let blocked: Vec<String> =
                serde_json::from_value(args.get("blocked_items").cloned().unwrap_or(json!([])))?;
            let item = thread_state::inbox_add(
                paths,
                t3.as_deref(),
                &id,
                thread_state::NewInboxItem {
                    id: args.get("id").and_then(Value::as_str).map(str::to_string),
                    title: str_arg(args, "title")
                        .ok_or_else(|| anyhow::anyhow!("title is required"))?
                        .to_string(),
                    reason: str_arg(args, "reason")
                        .ok_or_else(|| anyhow::anyhow!("reason is required"))?
                        .to_string(),
                    action: str_arg(args, "action")
                        .ok_or_else(|| anyhow::anyhow!("action is required"))?
                        .to_string(),
                    blocked_items: blocked,
                },
            )?;
            Ok(serde_json::to_value(item)?)
        }
        "owner_inbox_resolve" => {
            let thread = thread_arg(args)?;
            let t3 = agentdeck_core::t3::t3_root().ok();
            let item_id = str_arg(args, "id").ok_or_else(|| anyhow::anyhow!("id is required"))?;
            let item = thread_state::inbox_resolve(paths, t3.as_deref(), &thread, item_id)?;
            Ok(serde_json::to_value(item)?)
        }
        "owner_inbox_list" => {
            let thread = thread_arg(args)?;
            let t3 = agentdeck_core::t3::t3_root().ok();
            let found = thread_state::read(paths, t3.as_deref(), &thread)?;
            let include_resolved = args
                .get("include_resolved")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let items: Vec<Value> = found
                .map(|f| f.data.owner_inbox)
                .unwrap_or_default()
                .into_iter()
                .filter(|i| include_resolved || !i.resolved)
                .map(|i| serde_json::to_value(i).unwrap_or(Value::Null))
                .collect();
            Ok(json!({ "thread": thread, "items": items }))
        }
        "assumption_add" => {
            let thread = thread_arg(args)?;
            let t3 = agentdeck_core::t3::t3_root().ok();
            let item = thread_state::assumption_add(
                paths,
                t3.as_deref(),
                &thread,
                thread_state::NewAssumption {
                    id: args.get("id").and_then(Value::as_str).map(str::to_string),
                    decision: str_arg(args, "decision")
                        .ok_or_else(|| anyhow::anyhow!("decision is required"))?
                        .to_string(),
                    rationale: str_arg(args, "rationale")
                        .ok_or_else(|| anyhow::anyhow!("rationale is required"))?
                        .to_string(),
                    revert_hint: str_arg(args, "revert_hint")
                        .ok_or_else(|| anyhow::anyhow!("revert_hint is required"))?
                        .to_string(),
                },
            )?;
            Ok(serde_json::to_value(item)?)
        }
        "assumption_list" => {
            let thread = thread_arg(args)?;
            let t3 = agentdeck_core::t3::t3_root().ok();
            let items = thread_state::read(paths, t3.as_deref(), &thread)?
                .map(|f| f.data.assumptions)
                .unwrap_or_default();
            Ok(json!({ "thread": thread, "items": items }))
        }
        "coordinator_next_target" => {
            let reg = Registry::load(paths)?;
            let cfg = cmd_coordinator::coordinator_config(&reg)?;
            let t3_root = agentdeck_core::t3::t3_root().ok();
            let observed = (|| {
                let tid = str_arg(args, "thread")
                    .map(str::to_string)
                    .or_else(session_thread)?;
                let root = t3_root.as_deref()?;
                observe_thread_sqlite(root, &tid).ok().flatten()
            })();
            let current_pair = resolve_current_pool_key(
                &cfg,
                args,
                observed
                    .as_ref()
                    .and_then(|o| o.provider_instance_id.as_deref()),
                observed.as_ref().and_then(|o| o.model.as_deref()),
            );
            let current = current_pair.as_ref().map(|(i, m)| (i.as_str(), m.as_str()));
            let quotas = cmd_coordinator::collect_pool_quotas(&cfg, Some(&reg), t3_root.as_deref());
            let now = cmd_coordinator::now_epoch_secs();
            let selection = select_coordinator(&cfg, &quotas, now, current);
            let proactive = cmd_coordinator::proactive_rotate_recommended(&cfg, &quotas, current);
            match selection {
                PoolSelection::Selected {
                    entry,
                    five_hour_pct,
                    weekly_pct,
                    reason,
                } => Ok(json!({
                    "status": "selected",
                    "target": entry,
                    "five_hour_remaining_pct": five_hour_pct,
                    "weekly_remaining_pct": weekly_pct,
                    "proactive_rotate": proactive,
                    "reason": reason,
                })),
                PoolSelection::SleepForQuota {
                    wake_at_epoch_secs,
                    earliest_reset_epoch_secs,
                    next_candidate,
                    reason,
                } => Ok(json!({
                    "status": "sleeping_for_quota",
                    "wake_at": cmd_coordinator::format_utc_rfc3339(wake_at_epoch_secs),
                    "wake_at_epoch_secs": wake_at_epoch_secs,
                    "earliest_reset_epoch_secs": earliest_reset_epoch_secs,
                    "next_candidate": next_candidate,
                    "proactive_rotate": false,
                    "reason": reason,
                })),
                PoolSelection::NoPoolConfigured => Ok(json!({
                    "status": "no_pool_configured",
                    "proactive_rotate": false,
                    "reason": "no Coordinator Pool entries configured in [coordinator]",
                })),
            }
        }
        "coordinator_checkpoint_check" => {
            let thread = thread_arg(args)?;
            let reg = Registry::load(paths)?;
            let cfg = cmd_coordinator::coordinator_config(&reg)?;
            let t3_root = agentdeck_core::t3::t3_root().ok();
            let found = thread_state::read(paths, t3_root.as_deref(), &thread)?;
            let state_stale = found.as_ref().is_some_and(|f| f.data.state_stale());
            let observed = t3_root
                .as_deref()
                .and_then(|root| observe_thread_sqlite(root, &thread).ok().flatten());
            let current_pair = resolve_current_pool_key(
                &cfg,
                args,
                observed
                    .as_ref()
                    .and_then(|o| o.provider_instance_id.as_deref()),
                observed.as_ref().and_then(|o| o.model.as_deref()),
            );
            let current = current_pair.as_ref().map(|(i, m)| (i.as_str(), m.as_str()));
            let quotas = cmd_coordinator::collect_pool_quotas(&cfg, Some(&reg), t3_root.as_deref());
            let recommended_target =
                match select_coordinator(&cfg, &quotas, cmd_coordinator::now_epoch_secs(), current)
                {
                    PoolSelection::Selected { entry, .. } => Some(entry),
                    _ => None,
                };
            if state_stale {
                return Ok(json!({
                    "should_checkpoint": false,
                    "state_stale": true,
                    "confidence": 1.0,
                    "reason": "state snapshot is stale; rewrite state before checkpoint",
                    "recommended_target": recommended_target,
                }));
            }
            let recent_events_tail: Vec<String> = match args.get("recent_events_tail") {
                Some(v) => serde_json::from_value(v.clone())?,
                None => observed
                    .as_ref()
                    .filter(|o| !o.last_message_text.is_empty())
                    .map(|o| vec![o.last_message_text.clone()])
                    .unwrap_or_default(),
            };
            let (base_runs, base_items) = found
                .as_ref()
                .map(|f| (f.data.checkpoint_run_count, f.data.checkpoint_item_count))
                .unwrap_or((0, 0));
            let input = CheckpointInput {
                run_count_since_checkpoint: args
                    .get("run_count_since_checkpoint")
                    .and_then(Value::as_u64)
                    .map(|v| u32::try_from(v).unwrap_or(u32::MAX))
                    .unwrap_or_else(|| {
                        observed
                            .as_ref()
                            .map(|o| {
                                u32::try_from(o.run_count.saturating_sub(base_runs))
                                    .unwrap_or(u32::MAX)
                            })
                            .unwrap_or(0)
                    }),
                item_count_since_checkpoint: args
                    .get("item_count_since_checkpoint")
                    .and_then(Value::as_u64)
                    .map(|v| u32::try_from(v).unwrap_or(u32::MAX))
                    .unwrap_or_else(|| {
                        observed
                            .as_ref()
                            .map(|o| {
                                u32::try_from(o.item_count.saturating_sub(base_items))
                                    .unwrap_or(u32::MAX)
                            })
                            .unwrap_or(0)
                    }),
                milestone_just_completed: args
                    .get("milestone_just_completed")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                state_stale,
                active_children: args
                    .get("active_children")
                    .and_then(Value::as_u64)
                    .map(|v| v as usize)
                    .unwrap_or_else(|| {
                        observed
                            .as_ref()
                            .map(|o| o.pending_background_tasks as usize)
                            .unwrap_or(0)
                    }),
                recent_events_tail,
            };
            let verdict = match HttpCheckpointJudge::from_env(&cfg) {
                Ok(http) => match http.judge(&input, &cfg).await {
                    Ok(v) => v,
                    Err(e) => CheckpointVerdict::refuse(&format!("checkpoint judge error: {e}")),
                },
                Err(_) => HeuristicCheckpointJudge.judge(&input, &cfg).await?,
            };
            let _ = record_outcome(&paths.state_dir, &input, &verdict);
            let should_checkpoint = verdict.should_checkpoint
                && verdict.confidence >= cfg.checkpoint_confidence_threshold;
            Ok(json!({
                "should_checkpoint": should_checkpoint,
                "state_stale": state_stale,
                "confidence": verdict.confidence,
                "reason": verdict.reason,
                "recommended_target": recommended_target,
            }))
        }
        "coordinator_hygiene_check" => {
            let reg = Registry::load(paths)?;
            let cfg = cmd_coordinator::coordinator_config(&reg)?;
            let dir = match str_arg(args, "path") {
                Some(p) => PathBuf::from(p),
                None => std::env::current_dir()?,
            };
            let check = check_disk_ok(&dir, cfg.min_free_disk_gb);
            let mut out = json!({
                "ok": check.ok,
                "free_gb": check.free_gb,
                "min_gb": check.min_gb,
                "path": dir,
            });
            if let Some(wd) = str_arg(args, "work_dir") {
                let wd_path = Path::new(wd);
                if !wd_path.is_dir() {
                    anyhow::bail!("work_dir must be an existing directory: {wd}");
                }
                let stale = find_stale_worktrees(wd_path, &HashSet::new());
                out["stale_worktrees"] = json!(stale);
            }
            Ok(out)
        }
        other => anyhow::bail!("unknown tool {other}"),
    }
}

/// Sent once per session start, so a new provider session after a T3
/// handoff learns the goal even when the handoff summary dropped it.
fn init_instructions(paths: &Paths) -> String {
    let enabled = Registry::load(paths)
        .is_ok_and(|r| plugins::plugin_enabled(&r, plugins::PLUGIN_MCP_SERVER));
    let t3 = agentdeck_core::t3::t3_root().ok();
    let tid = session_thread().filter(|_| enabled);
    let found = tid
        .as_deref()
        .and_then(|id| thread_state::read(paths, t3.as_deref(), id).ok().flatten());
    let thread_tasks = tid
        .as_deref()
        .and_then(|id| tasks::tasks_for_thread(paths, t3.as_deref(), id).ok())
        .unwrap_or_default();
    thread_state::instructions(found.as_ref(), &thread_tasks, coordinator_enabled(paths))
}

async fn handle(paths: &Paths, msg: &Value) -> Option<Value> {
    let id = msg.get("id").cloned()?; // notifications get no reply
    let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
    let result = match method {
        "initialize" => json!({
            "protocolVersion": msg.pointer("/params/protocolVersion").and_then(Value::as_str).unwrap_or(PROTOCOL),
            "capabilities": { "tools": {} },
            "serverInfo": { "name": "agentdeck", "version": env!("CARGO_PKG_VERSION") },
            "instructions": init_instructions(paths),
        }),
        "ping" => json!({}),
        "tools/list" => {
            let coord = coordinator_enabled(paths);
            let router = router_enabled(paths);
            let list: Vec<Value> = tools()
                .as_array()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .filter(|t| {
                    let name = t["name"].as_str().unwrap_or("");
                    (coord || !COORDINATOR_TOOLS.contains(&name))
                        && (router || name != "route_batch")
                })
                .collect();
            json!({ "tools": list })
        }
        "tools/call" => {
            let name = msg
                .pointer("/params/name")
                .and_then(Value::as_str)
                .unwrap_or("");
            let args = msg
                .pointer("/params/arguments")
                .cloned()
                .unwrap_or(json!({}));
            // A disabled plugin must not keep acting through a stale registration.
            let enabled = Registry::load(paths)
                .is_ok_and(|r| plugins::plugin_enabled(&r, plugins::PLUGIN_MCP_SERVER));
            let out = if enabled {
                call(paths, name, &args).await
            } else {
                Err(anyhow::anyhow!(
                    "the agentdeck mcp-server plugin is disabled"
                ))
            };
            match out {
                Ok(v) => {
                    json!({ "content": [{ "type": "text", "text": serde_json::to_string_pretty(&v).unwrap_or_default() }] })
                }
                Err(e) => {
                    json!({ "content": [{ "type": "text", "text": format!("{e:#}") }], "isError": true })
                }
            }
        }
        _ => {
            return Some(json!({
                "jsonrpc": "2.0", "id": id,
                "error": { "code": -32601, "message": format!("method not found: {method}") }
            }));
        }
    };
    Some(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
}

const COMPACT_TEXT_LIMIT: usize = 240;

fn truncate_compact_text(s: &str, max_chars: usize) -> String {
    // Control characters serialize as six-character escapes; replace them so
    // the character limit also bounds the serialized size.
    let mut chars = s.chars().map(|c| if c.is_control() { '?' } else { c });
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{prefix}…")
    } else {
        prefix
    }
}

fn truncate_compact_value(v: &Value) -> Value {
    match v.as_str() {
        Some(s) => Value::from(truncate_compact_text(s, COMPACT_TEXT_LIMIT)),
        None => v.clone(),
    }
}

fn compact_route_result(v: Value, brief_hints: &mut Vec<String>) -> Value {
    if let Some(err) = v.get("error") {
        return json!({ "error": truncate_compact_value(err) });
    }
    let mut out = serde_json::Map::new();
    if let Some(src) = v.get("source").filter(|val| !val.is_null()) {
        out.insert("source".into(), truncate_compact_value(src));
    }
    for key in [
        "target",
        "jevChannel",
        "jevCache",
        "confidence",
        "validation",
    ] {
        if let Some(val) = v.get(key)
            && (key == "target" || !val.is_null())
        {
            out.insert(key.into(), val.clone());
        }
    }
    if let Some(hint) = v
        .get("briefHint")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        let idx = match brief_hints.iter().position(|existing| existing == hint) {
            Some(i) => i,
            None => {
                brief_hints.push(hint.to_string());
                brief_hints.len() - 1
            }
        };
        out.insert("briefHintIndex".into(), Value::from(idx));
    }
    if let Some(sw) = v.get("sourceWarning").filter(|val| !val.is_null()) {
        out.insert("sourceWarning".into(), truncate_compact_value(sw));
    }
    if let Some(warnings) = v.get("warnings").and_then(Value::as_array) {
        let truncated: Vec<Value> = warnings.iter().map(truncate_compact_value).collect();
        out.insert("warnings".into(), Value::Array(truncated));
    }
    if v.get("target").is_some_and(Value::is_null)
        && let Some(reason) = v.get("reason")
    {
        out.insert("reason".into(), truncate_compact_value(reason));
    }
    if let Some(cw) = v.get("confidenceWarning") {
        let msg = cw
            .get("message")
            .and_then(Value::as_str)
            .or_else(|| cw.as_str());
        if let Some(msg) = msg {
            out.insert(
                "confidenceWarning".into(),
                Value::from(truncate_compact_text(msg, COMPACT_TEXT_LIMIT)),
            );
        }
    }
    Value::Object(out)
}

fn compact_route_batch(results: Vec<Value>) -> Value {
    let mut brief_hints = Vec::new();
    let compact: Vec<Value> = results
        .into_iter()
        .map(|r| compact_route_result(r, &mut brief_hints))
        .collect();
    if brief_hints.is_empty() {
        json!({ "results": compact })
    } else {
        json!({ "results": compact, "briefHints": brief_hints })
    }
}

/// Only network-bound MCP tools run concurrently on spawned tasks; local tools
/// (including `initialize`, notifications, and shared-file mutations like
/// `instructions_edit`, `skill_*`, `state_write`, `backlog_*`) stay strictly
/// ordered inline so concurrent edits never race on shared files or `.tmp`
/// paths.
fn is_concurrent_request(msg: &Value) -> bool {
    msg.get("method").and_then(Value::as_str) == Some("tools/call")
        && matches!(
            msg.pointer("/params/name").and_then(Value::as_str),
            Some("route_batch" | "coordinator_checkpoint_check")
        )
}

async fn write_reply<W: AsyncWrite + Unpin>(
    writer: &tokio::sync::Mutex<W>,
    reply: &Value,
) -> std::io::Result<()> {
    let mut line = serde_json::to_vec(reply)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    line.push(b'\n');
    let mut out = writer.lock().await;
    out.write_all(&line).await?;
    out.flush().await
}

async fn serve_with<R, W, F, Fut, P>(
    mut reader: R,
    writer: W,
    is_concurrent: P,
    handler: F,
) -> anyhow::Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
    F: Fn(Value) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Option<Value>> + Send + 'static,
    P: Fn(&Value) -> bool,
{
    let writer = Arc::new(tokio::sync::Mutex::new(writer));
    let handler = Arc::new(handler);
    let mut buf = Vec::new();
    let mut tasks: tokio::task::JoinSet<std::io::Result<()>> = tokio::task::JoinSet::new();
    let mut read_err: Option<std::io::Error> = None;
    loop {
        let read_res = tokio::select! {
            biased;
            Some(res) = tasks.join_next(), if !tasks.is_empty() => {
                match res {
                    Ok(Ok(())) => continue,
                    Ok(Err(e)) => {
                        tasks.abort_all();
                        return Err(e.into());
                    }
                    Err(e) => {
                        tasks.abort_all();
                        return Err(e.into());
                    }
                }
            }
            res = reader.read_until(b'\n', &mut buf) => res,
        };
        let raw = match read_res {
            Ok(0) if buf.is_empty() => break,
            Ok(_) => std::mem::take(&mut buf),
            Err(e) => {
                // Drain already-accepted in-flight requests before reporting the read error.
                read_err = Some(e);
                break;
            }
        };
        let mut raw = raw;
        while matches!(raw.last(), Some(b'\n' | b'\r')) {
            raw.pop();
        }
        let line = match std::str::from_utf8(&raw) {
            Ok(line) => line,
            Err(e) => {
                let err = json!({
                    "jsonrpc": "2.0", "id": null,
                    "error": { "code": -32700, "message": format!("parse error: {e}") }
                });
                if let Err(io_err) = write_reply(&writer, &err).await {
                    tasks.abort_all();
                    return Err(io_err.into());
                }
                continue;
            }
        };
        if line.trim().is_empty() {
            continue;
        }
        let msg = match serde_json::from_str::<Value>(line) {
            Ok(msg) => msg,
            Err(e) => {
                let err = json!({
                    "jsonrpc": "2.0", "id": null,
                    "error": { "code": -32700, "message": format!("parse error: {e}") }
                });
                if let Err(io_err) = write_reply(&writer, &err).await {
                    tasks.abort_all();
                    return Err(io_err.into());
                }
                continue;
            }
        };
        // Notifications carry no id and get no reply; keep them ordered inline.
        if msg.get("id").is_none() {
            continue;
        }
        if !is_concurrent(&msg) {
            if let Some(reply) = handler(msg).await
                && let Err(io_err) = write_reply(&writer, &reply).await
            {
                tasks.abort_all();
                return Err(io_err.into());
            }
            continue;
        }
        let writer = Arc::clone(&writer);
        let handler = Arc::clone(&handler);
        tasks.spawn(async move {
            if let Some(reply) = handler(msg).await {
                write_reply(&writer, &reply).await?;
            }
            Ok(())
        });
    }
    while let Some(res) = tasks.join_next().await {
        match res {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                tasks.abort_all();
                return Err(e.into());
            }
            Err(e) => {
                tasks.abort_all();
                return Err(e.into());
            }
        }
    }
    if let Some(e) = read_err {
        return Err(e.into());
    }
    Ok(())
}

pub async fn run(paths: &Paths) -> anyhow::Result<()> {
    let paths = paths.clone();
    serve_with(
        tokio::io::BufReader::new(tokio::io::stdin()),
        tokio::io::stdout(),
        is_concurrent_request,
        move |msg| {
            let paths = paths.clone();
            async move { handle(&paths, &msg).await }
        },
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::{Mutex, oneshot};

    #[test]
    fn compact_output_stays_bounded_for_control_character_source() {
        let source = "\u{1}".repeat(2000);
        let full = json!({
            "target": {"providerInstanceId": "codex", "model": "m"},
            "source": source,
            "sourceWarning": format!("unknown source instance \"{source}\": no shared-quota protection"),
        });
        let mut hints = Vec::new();
        let rows: Vec<Value> = (0..3)
            .map(|_| compact_route_result(full.clone(), &mut hints))
            .collect();
        let len = Value::from(rows).to_string().len();
        assert!(
            len < 4000,
            "compact output must stay under 4000 chars, got {len}"
        );
    }

    #[tokio::test]
    async fn serve_with_dispatches_concurrently_preserves_init_and_serializes_stdout() {
        let (mut client_in, server_in) = tokio::io::duplex(64 * 1024);
        let (server_out, client_out) = tokio::io::duplex(256 * 1024);

        let (entered_tx, entered_rx) = oneshot::channel::<()>();
        let (release_tx, release_rx) = oneshot::channel::<()>();
        let entered = Arc::new(Mutex::new(Some(entered_tx)));
        let release = Arc::new(Mutex::new(Some(release_rx)));

        let server = tokio::spawn(serve_with(
            tokio::io::BufReader::new(server_in),
            server_out,
            |msg| {
                matches!(
                    msg.pointer("/params/name").and_then(Value::as_str),
                    Some("slow" | "bulk")
                )
            },
            move |msg| {
                let entered = Arc::clone(&entered);
                let release = Arc::clone(&release);
                async move {
                    let id = msg.get("id")?.clone();
                    let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
                    match method {
                        "initialize" => {
                            Some(json!({"jsonrpc": "2.0", "id": id, "result": {"ok": "init"}}))
                        }
                        "ping" => Some(json!({"jsonrpc": "2.0", "id": id, "result": {}})),
                        "tools/call" => {
                            let name = msg
                                .pointer("/params/name")
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            if name == "slow" {
                                if let Some(tx) = entered.lock().await.take() {
                                    let _ = tx.send(());
                                }
                                if let Some(rx) = release.lock().await.take() {
                                    let _ = rx.await;
                                }
                                Some(
                                    json!({"jsonrpc": "2.0", "id": id, "result": {"done": "slow"}}),
                                )
                            } else {
                                let payload = "x".repeat(4096);
                                Some(
                                    json!({"jsonrpc": "2.0", "id": id, "result": {"pad": payload}}),
                                )
                            }
                        }
                        _ => Some(
                            json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "not found"}}),
                        ),
                    }
                }
            },
        ));

        let mut reader = tokio::io::BufReader::new(client_out).lines();

        // Send initialize + notification + slow call + ping together.
        let batch = format!(
            "{}\n{}\n{}\n{}\n",
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize"}),
            json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
            json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "slow"}}),
            json!({"jsonrpc": "2.0", "id": 3, "method": "ping"}),
        );
        client_in.write_all(batch.as_bytes()).await.unwrap();
        client_in.flush().await.unwrap();

        let r1: Value = serde_json::from_str(&reader.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(r1["id"], 1);
        assert_eq!(r1["result"]["ok"], "init");

        // Wait until slow handler is in flight, then verify ping answers while slow is still blocked.
        tokio::time::timeout(std::time::Duration::from_secs(2), entered_rx)
            .await
            .unwrap()
            .unwrap();
        let r2: Value = serde_json::from_str(
            &tokio::time::timeout(std::time::Duration::from_secs(2), reader.next_line())
                .await
                .unwrap()
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(r2["id"], 3, "ping must answer before slow call: {r2}");
        assert_eq!(r2["result"], json!({}));

        // Burst 8 large concurrent replies while releasing the slow call to check serialized writes.
        let mut burst = String::new();
        for id in 10..18 {
            burst.push_str(&format!(
                "{}\n",
                json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {"name": "bulk"}})
            ));
        }
        client_in.write_all(burst.as_bytes()).await.unwrap();
        client_in.flush().await.unwrap();
        let _ = release_tx.send(());
        drop(client_in);

        let mut seen = HashSet::new();
        while let Some(line) = reader.next_line().await.unwrap() {
            let v: Value = serde_json::from_str(&line).expect("each reply must be whole JSON");
            seen.insert(v["id"].as_u64().unwrap());
        }
        server.await.unwrap().unwrap();
        let expected: HashSet<u64> = std::iter::once(2).chain(10..18).collect();
        assert_eq!(seen, expected);
    }
}
