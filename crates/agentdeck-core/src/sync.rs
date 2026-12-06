//! Background sync: gather drift across all registry instances, classify each
//! item, and auto-apply only the additive ones (behind the `[sync]`
//! `auto_apply` flag, OFF by default).
//!
//! Drift is the divergence of settings, instructions, MCP and skills between
//! providers (Claude/Codex homes). T3 provider-instance envelopes
//! (enabled/config) are explicit T3 management (`t3 sync`), never Drift:
//! they are excluded here so they show no badge and send no notification.
//!
//! Classification (value-free summaries only, so logs/notifications leak
//! nothing):
//! - ADDITIVE: a missing symlink, a settings key missing on a secondary, a
//!   new main-home entry needing a shadow link. Safe to create.
//! - DECISION: changed values, wrong link targets, real entries where a link
//!   belongs, deletions/extras, private links. Needs the
//!   owner; never written by [`apply_additive`], even with auto-apply on.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::changes::Change;
use crate::{Paths, Registry, claude, codex, shared};

// The colon keeps this group distinct from every valid registry instance id.
pub const INSTRUCTIONS_GROUP_ID: &str = "global:instructions";
pub const BLOCKS_GROUP_ID: &str = "global:agentdeck-blocks";
pub const MCP_GROUP_ID: &str = "global:mcp";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ItemKind {
    Additive,
    Decision,
}

#[derive(Debug, Clone, Serialize)]
pub struct SyncItem {
    /// Registry instance id or the global instruction group id.
    pub instance: String,
    pub harness: String,
    pub kind: ItemKind,
    /// Value-free summary (key/path names only, never secret values).
    pub detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<PathBuf>,
}

impl SyncItem {
    fn new(instance: &str, harness: &str, kind: ItemKind, detail: String) -> Self {
        Self {
            instance: instance.to_string(),
            harness: harness.to_string(),
            kind,
            detail,
            path: None,
        }
    }
}

/// `[sync] auto_apply` from instances.toml. Missing table/key or a parse
/// failure means OFF (safe default).
pub fn auto_apply_enabled(paths: &Paths) -> bool {
    Registry::load(paths)
        .map(|r| sync_flag(&r))
        .unwrap_or(false)
}

fn sync_flag(reg: &Registry) -> bool {
    reg.extra
        .get("sync")
        .and_then(|v| v.as_table())
        .and_then(|t| t.get("auto_apply"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

/// Flip `[sync] auto_apply` (other tables/keys survive the rewrite).
pub fn set_auto_apply(paths: &Paths, on: bool, dry_run: bool) -> anyhow::Result<Vec<Change>> {
    let before = Registry::load(paths).ok();
    let before_flag = before.as_ref().is_some_and(sync_flag);
    if before_flag == on {
        return Ok(vec![]);
    }
    if dry_run {
        // Describe without touching disk: the only change is the flag.
        return Ok(vec![Change::WriteFile {
            path: paths.registry_file(),
            contents: Vec::new(),
            old: None,
            backup: None,
        }]);
    }
    Registry::update(paths, |reg| {
        let mut table = toml::map::Map::new();
        table.insert("auto_apply".to_string(), toml::Value::Boolean(on));
        reg.extra
            .insert("sync".to_string(), toml::Value::Table(table));
        Ok(())
    })?;
    Ok(vec![Change::WriteFile {
        path: paths.registry_file(),
        contents: Vec::new(),
        old: None,
        backup: None,
    }])
}

/// Global instruction drift is independent of secondary account registration.
/// Only installed harness directories participate; a missing shared source is
/// reported once when existing instruction files would otherwise be hidden.
pub fn instruction_items(home: &Path) -> Vec<SyncItem> {
    let statuses: Vec<_> = shared::instructions_status(home)
        .into_iter()
        .filter(|status| status.path.parent().is_some_and(Path::is_dir))
        .collect();
    let source = shared::instruction_source(home);
    if !source.is_file() {
        return if statuses
            .iter()
            .any(|status| !matches!(status.state, shared::InstrState::Missing))
        {
            vec![SyncItem::new(
                INSTRUCTIONS_GROUP_ID,
                "instructions",
                ItemKind::Decision,
                "~/AGENTS.md: shared instruction source missing or not a file".into(),
            )]
        } else {
            Vec::new()
        };
    }
    statuses
        .into_iter()
        .filter(|status| !matches!(status.state, shared::InstrState::Linked))
        .map(|status| {
            let kind = match status.state {
                shared::InstrState::Missing => ItemKind::Additive,
                _ => ItemKind::Decision,
            };
            let relative = status.path.strip_prefix(home).unwrap_or(&status.path);
            let mut item = SyncItem::new(
                INSTRUCTIONS_GROUP_ID,
                "instructions",
                kind,
                format!("~/{}: {}", relative.display(), status.state.describe()),
            );
            item.path = Some(status.path);
            item
        })
        .collect()
}

fn plan_blocks(reg: &Registry, paths: &Paths, home: &Path) -> anyhow::Result<Vec<Change>> {
    crate::plugins::plan_managed_blocks(reg, home, &paths.state_dir)
}

/// Agentdeck's own instruction blocks and shipped skills that differ from
/// the generated content.
/// Restoring them is ADDITIVE: the blocks belong to agentdeck, so hand edits
/// are reverted. Malformed markers need the owner.
fn block_items(reg: &Registry, paths: &Paths, home: &Path) -> Vec<SyncItem> {
    let item = |kind, detail| SyncItem::new(BLOCKS_GROUP_ID, "instructions", kind, detail);
    let mut items = match plan_blocks(reg, paths, home) {
        Ok(changes) => changes
            .iter()
            .filter_map(|change| match change {
                Change::WriteFile { path, .. } => Some(item(
                    ItemKind::Additive,
                    format!(
                        "~/{}: agentdeck block out of date",
                        path.strip_prefix(home).unwrap_or(path).display()
                    ),
                )),
                _ => None,
            })
            .collect(),
        Err(error) => vec![item(ItemKind::Decision, format!("{error:#}"))],
    };
    if !crate::plugins::plan_plugin_skills(reg, paths).is_empty() {
        items.push(item(
            ItemKind::Additive,
            "agentdeck plugin skills out of date".into(),
        ));
    }
    items
}

/// Rewrite agentdeck's blocks and shipped skills to the generated content.
/// Runs regardless of `[sync] auto_apply`: it only touches agentdeck-owned
/// lines and files.
pub fn restore_blocks(paths: &Paths, home: &Path) -> anyhow::Result<Vec<Change>> {
    let mut changes = plan_blocks(&Registry::load(paths)?, paths, home)?;
    crate::apply_changes(&changes)?;
    changes.extend(crate::plugins::sync_plugin_skills(paths, home)?);
    Ok(changes)
}

/// Prefix for `SyncItem::instance` when reporting cross-harness MCP tool-name
/// parity issues (read-only diagnostic; config sync cannot fix upstream names).
pub const MCP_PARITY_PREFIX: &str = "mcp-parity:";

/// Cross-harness MCP drift against canonical `~/.claude.json`: missing servers
/// are Additive (safe to auto-create); differing configs and malformed files
/// are Decision. Extra target-only servers stay local unless `--prune` is run.
pub fn mcp_items(home: &Path, t3_root: Option<&Path>) -> Vec<SyncItem> {
    let Ok(canonical) = shared::canonical_mcp_servers(home) else {
        return Vec::new();
    };
    if canonical.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut push = |instance: &str,
                    harness: &str,
                    path: PathBuf,
                    res: Result<shared::McpTargetDiff, String>| match res {
        Ok(diff) => {
            if !diff.missing.is_empty() {
                let mut item = SyncItem::new(
                    instance,
                    harness,
                    ItemKind::Additive,
                    format!("MCP missing: {}", diff.missing.join(", ")),
                );
                item.path = Some(path.clone());
                out.push(item);
            }
            if !diff.differ.is_empty() {
                let mut item = SyncItem::new(
                    instance,
                    harness,
                    ItemKind::Decision,
                    format!("MCP differs: {}", diff.differ.join(", ")),
                );
                item.path = Some(path);
                out.push(item);
            }
        }
        Err(detail) => {
            let mut item = SyncItem::new(instance, harness, ItemKind::Decision, detail);
            item.path = Some(path);
            out.push(item);
        }
    };
    let codex = shared::codex_config(home);
    if codex.is_file() {
        let res = shared::codex_mcp_diff(&codex, &canonical);
        push("codex", "codex", codex, res);
    }
    if let Some(oc) = shared::opencode_config(home) {
        let res = shared::opencode_mcp_diff(&oc, &canonical);
        push("opencode", "opencode", oc, res);
    }
    let agy = shared::agy_mcp_config(home);
    if agy.parent().is_some_and(Path::is_dir) {
        let res = shared::antigravity_mcp_diff(&agy, &canonical);
        push("agy", "agy", agy, res);
    }
    if let Some(root) = t3_root {
        if let Ok(configs) = crate::t3::antigravity_mcp_configs(root) {
            for (id, path) in configs {
                let res = shared::antigravity_mcp_diff(&path, &canonical);
                push(&id, "agy", path, res);
            }
        }
        for issue in shared::antigravity_mcp_tool_parity(root, &canonical) {
            let mut item = SyncItem::new(
                &format!("{MCP_PARITY_PREFIX}{}", issue.server),
                "agy",
                ItemKind::Decision,
                issue.describe(),
            );
            item.path = Some(issue.schema_dir);
            out.push(item);
        }
    }
    out
}

/// Gather global instruction, registry instance (Claude + Codex), cross-harness
/// MCP drift (Codex, OpenCode, standalone agy, T3 Antigravity),
/// and T3 registry updates waiting to be applied (newly added enabled instances
/// and T3 displayName renames, both Additive). T3 provider-instance envelopes
/// (enabled/config) stay explicit (`t3 sync`), never Drift, so they contribute
/// no badge or notification.
pub fn gather(paths: &Paths, home: &Path, t3_root: Option<&Path>) -> anyhow::Result<Vec<SyncItem>> {
    let reg = Registry::load(paths)?;
    let mut out = instruction_items(home);
    out.extend(block_items(&reg, paths, home));
    let primary = home.join(".claude");
    let primary_json = home.join(".claude.json");
    for inst in &reg.instances {
        let dir = expand_tilde(&inst.home, home);
        match inst.harness {
            crate::Harness::Claude => {
                let drift = claude::check(&primary, &dir, &primary_json)?;
                out.extend(drift.iter().map(|d| classify_claude(&inst.id, d)));
            }
            crate::Harness::Codex => {
                let main_default = home.join(".codex");
                if dir == main_default {
                    continue; // primary home: nothing to link into itself
                }
                let drift = codex::check(&main_default, &dir)?;
                out.extend(drift.iter().map(|d| classify_codex(&inst.id, d)));
            }
            // Managed later (M7); background sync only watches Claude/Codex.
            crate::Harness::Opencode | crate::Harness::Agy => {}
        }
    }
    out.extend(mcp_items(home, t3_root));
    if let Some(root) = t3_root
        && crate::t3::settings_file(root).is_file()
        && let Ok((pending, _)) = crate::t3::import_t3_enabled(paths, root, true)
    {
        for item in pending {
            let detail = if item.previous_display_name.is_some() {
                "T3 display name changed (update in registry)"
            } else {
                "new T3 instance (import into registry)"
            };
            out.push(SyncItem::new(
                &item.id,
                item.harness.as_str(),
                ItemKind::Additive,
                detail.to_string(),
            ));
        }
    }
    out.sort_by(|a, b| (&a.instance, &a.detail).cmp(&(&b.instance, &b.detail)));
    Ok(out)
}

fn short(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

fn classify_claude(id: &str, drift: &claude::Drift) -> SyncItem {
    match drift {
        claude::Drift::Symlink { link, actual, .. } => match actual {
            Some(_) => SyncItem::new(
                id,
                "claude",
                ItemKind::Decision,
                format!("symlink {} points elsewhere", short(link)),
            ),
            None if link.exists() => SyncItem::new(
                // A real entry where a link belongs: needs a decision.
                id,
                "claude",
                ItemKind::Decision,
                format!("real entry {} where a link belongs", short(link)),
            ),
            None => SyncItem::new(
                id,
                "claude",
                ItemKind::Additive,
                format!("missing symlink {}", short(link)),
            ),
        },
        claude::Drift::SettingsKey {
            key,
            primary: Some(_),
            secondary: None,
        } => SyncItem::new(
            id,
            "claude",
            ItemKind::Additive,
            format!("settings key {key:?} missing on secondary"),
        ),
        claude::Drift::SettingsKey { key, .. } => SyncItem::new(
            id,
            "claude",
            ItemKind::Decision,
            format!("settings key {key:?} differs"),
        ),
        claude::Drift::McpServers { additive: true, .. } => SyncItem::new(
            id,
            "claude",
            ItemKind::Additive,
            "mcpServers missing on secondary".to_string(),
        ),
        claude::Drift::McpServers { .. } => SyncItem::new(
            id,
            "claude",
            ItemKind::Decision,
            "mcpServers differs".to_string(),
        ),
        claude::Drift::PrimaryConfigMissing { .. } => SyncItem::new(
            id,
            "claude",
            ItemKind::Decision,
            "primary .claude.json missing".to_string(),
        ),
    }
}

fn classify_codex(id: &str, drift: &codex::Drift) -> SyncItem {
    match drift {
        codex::Drift::MissingLink { link, .. } => SyncItem::new(
            id,
            "codex",
            ItemKind::Additive,
            format!("missing link {}", short(link)),
        ),
        codex::Drift::WrongTarget { link, .. } => SyncItem::new(
            id,
            "codex",
            ItemKind::Decision,
            format!("link {} points elsewhere", short(link)),
        ),
        codex::Drift::RealEntry { path, .. } => SyncItem::new(
            id,
            "codex",
            ItemKind::Decision,
            format!("real entry {} where a link belongs", short(path)),
        ),
        codex::Drift::ExtraEntry { path } => SyncItem::new(
            id,
            "codex",
            ItemKind::Decision,
            format!("shadow-only {}", short(path)),
        ),
        codex::Drift::PrivateLink { path, .. } => SyncItem::new(
            id,
            "codex",
            // Only a linked `auth.json` shares credentials; other private
            // links hold none and materialize removes them like T3 does.
            if codex::is_auth(path) {
                ItemKind::Decision
            } else {
                ItemKind::Additive
            },
            format!("private {} is a symlink", short(path)),
        ),
        codex::Drift::SameHome { .. } => {
            SyncItem::new(id, "codex", ItemKind::Decision, "same home".to_string())
        }
        codex::Drift::Deferred { path, .. } => SyncItem::new(
            id,
            "codex",
            ItemKind::Decision,
            format!("deferred {}", short(path)),
        ),
    }
}

/// Create missing global instruction links exclusively, then apply profile
/// drift through the existing planners. Profile instances with any
/// DECISION item are skipped whole (their planners would touch decided
/// content). Each applied instance is re-checked right before planning, so a
/// concurrent harness edit cannot slip a decision through. With a T3 root,
/// newly added enabled T3 instances are imported and T3 displayName renames
/// are synced into existing `t3 = true` instances (registry, `[[usage]]`,
/// `router.json`; T3 `settings.json` is only read). Idempotent: a clean tree
/// applies nothing.
pub fn apply_additive(
    paths: &Paths,
    home: &Path,
    t3_root: Option<&Path>,
) -> anyhow::Result<Vec<Change>> {
    // T3 envelopes are out of Drift scope (see `gather`); new enabled T3
    // instances are imported below, settings.json itself is never written.
    let reg = Registry::load(paths)?;
    let primary = home.join(".claude");
    let primary_json = home.join(".claude.json");
    let main_default = home.join(".codex");
    // Broken markers surface as a DECISION item in `gather`; they must not
    // block the rest of the additive apply.
    let mut applied = restore_blocks(paths, home).unwrap_or_default();
    let source = shared::instruction_source(home);
    if source.is_file() {
        for status in shared::instructions_status(home) {
            if !matches!(status.state, shared::InstrState::Missing)
                || !status.path.parent().is_some_and(Path::is_dir)
            {
                continue;
            }
            // Create exclusively: a concurrent edit must never be replaced.
            match std::os::unix::fs::symlink(&source, &status.path) {
                Ok(()) => applied.push(Change::Symlink {
                    link: status.path,
                    target: source.clone(),
                }),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error.into()),
            }
        }
    }
    for inst in &reg.instances {
        let dir = expand_tilde(&inst.home, home);
        match inst.harness {
            crate::Harness::Claude => {
                // Re-check right before applying.
                if claude::check(&primary, &dir, &primary_json)?
                    .iter()
                    .any(|d| classify_claude(&inst.id, d).kind == ItemKind::Decision)
                {
                    continue;
                }
                let changes =
                    claude::plan_materialize(&primary, &dir, &paths.state_dir, &primary_json)?;
                crate::apply_changes(&changes)?;
                applied.extend(changes);
            }
            crate::Harness::Codex => {
                if dir == main_default {
                    continue;
                }
                if codex::check(&main_default, &dir)?
                    .iter()
                    .any(|d| classify_codex(&inst.id, d).kind == ItemKind::Decision)
                {
                    continue;
                }
                // Errors here (a real entry appeared after the re-check) fail
                // loudly instead of touching decided content.
                let changes = codex::plan_materialize(&main_default, &dir, &paths.state_dir)?;
                crate::apply_changes(&changes)?;
                applied.extend(changes);
            }
            crate::Harness::Opencode | crate::Harness::Agy => {}
        }
    }
    if let Some(root) = t3_root
        && crate::t3::settings_file(root).is_file()
    {
        match crate::t3::import_t3_enabled(paths, root, false) {
            Ok((_, changes)) => applied.extend(changes),
            Err(err) => eprintln!("agentdeck sync: T3 import skipped: {err:#}"),
        }
    }
    let mcp_changes = shared::plan_additive_mcp_sync(home, &paths.state_dir, t3_root)?;
    crate::apply_changes(&mcp_changes)?;
    applied.extend(mcp_changes);
    Ok(applied)
}

/// Instances holding DECISION items, sorted. Notification/log text source:
/// ids only, never values.
pub fn decision_instances(items: &[SyncItem]) -> Vec<String> {
    let mut ids: BTreeSet<&str> = BTreeSet::new();
    for i in items.iter().filter(|i| i.kind == ItemKind::Decision) {
        ids.insert(i.instance.as_str());
    }
    ids.into_iter().map(str::to_string).collect()
}

/// Additive items grouped per instance, for status output.
pub fn additive_by_instance(items: &[SyncItem]) -> BTreeMap<&str, Vec<&SyncItem>> {
    let mut map: BTreeMap<&str, Vec<&SyncItem>> = BTreeMap::new();
    for i in items.iter().filter(|i| i.kind == ItemKind::Additive) {
        map.entry(i.instance.as_str()).or_default().push(i);
    }
    map
}

pub(crate) fn expand_tilde(value: &str, home: &Path) -> PathBuf {
    if value == "~" {
        home.to_path_buf()
    } else if let Some(rest) = value.strip_prefix("~/") {
        home.join(rest)
    } else {
        PathBuf::from(value)
    }
}

/// Hash of the current DECISION set; remembered in the state dir so the
/// daemon notifies once per distinct set, never repeating itself.
pub fn decision_hash(items: &[SyncItem]) -> u64 {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let mut h = DefaultHasher::new();
    for i in items.iter().filter(|i| i.kind == ItemKind::Decision) {
        i.instance.hash(&mut h);
        i.harness.hash(&mut h);
        i.detail.hash(&mut h);
    }
    h.finish()
}

pub fn notified_file(state_dir: &Path) -> PathBuf {
    state_dir.join("sync").join("last-notified")
}

pub fn last_notified(state_dir: &Path) -> Option<u64> {
    fs::read_to_string(notified_file(state_dir))
        .ok()
        .and_then(|s| s.trim().parse().ok())
}

/// Remember the notified set. `None` clears it (drift resolved).
pub fn store_notified(state_dir: &Path, hash: Option<u64>) -> anyhow::Result<()> {
    let file = notified_file(state_dir);
    match hash {
        Some(h) => {
            if let Some(parent) = file.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(file, h.to_string())?;
        }
        None => {
            let _ = fs::remove_file(file);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::changes::apply_changes;
    use std::sync::atomic::{AtomicU64, Ordering};

    static N: AtomicU64 = AtomicU64::new(0);

    struct Guard(PathBuf);
    impl Drop for Guard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    struct Fx {
        _g: Guard,
        dir: PathBuf,
        paths: Paths,
        home: PathBuf,
    }

    fn fixture() -> Fx {
        let dir = std::env::temp_dir().join(format!(
            "agentdeck-sync-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&dir);
        let home = dir.join("home");
        let dot_claude = home.join(".claude");
        for name in ["skills", "agents", "plugins"] {
            fs::create_dir_all(dot_claude.join(name)).unwrap();
        }
        fs::write(home.join("AGENTS.md"), "me").unwrap();
        std::os::unix::fs::symlink(home.join("AGENTS.md"), dot_claude.join("CLAUDE.md")).unwrap();
        fs::write(dot_claude.join("settings.json"), "{\"theme\":\"dark\"}\n").unwrap();
        fs::write(
            home.join(".claude.json"),
            "{\"oauthAccount\":{\"accountUuid\":\"P\"},\"mcpServers\":{\"srv\":{\"command\":\"x\"}}}",
        )
        .unwrap();
        fs::create_dir_all(home.join(".codex")).unwrap();
        fs::write(home.join(".codex/config.toml"), "x = 1\n").unwrap();
        let paths = Paths::new(dir.join("config"), dir.join("state"));
        Registry::update(&paths, |r| {
            r.add(crate::registry::AddSpec {
                id: "cl-second".into(),
                harness: crate::Harness::Claude,
                display_name: None,
                home: home.join("claude-second").to_string_lossy().into_owned(),
                binary: None,
                no_t3: false,
            })?;
            r.add(crate::registry::AddSpec {
                id: "cx-second".into(),
                harness: crate::Harness::Codex,
                display_name: None,
                home: home.join("codex-second").to_string_lossy().into_owned(),
                binary: None,
                no_t3: false,
            })?;
            Ok(())
        })
        .unwrap();
        Fx {
            _g: Guard(dir.clone()),
            dir,
            paths,
            home,
        }
    }

    fn kinds(items: &[SyncItem], instance: &str) -> Vec<ItemKind> {
        items
            .iter()
            .filter(|i| i.instance == instance)
            .map(|i| i.kind)
            .collect()
    }

    #[test]
    fn global_instruction_drift_reaches_background_sync() {
        let fx = fixture();
        fs::write(fx.home.join("AGENTS.md"), "shared rules\n").unwrap();
        for (path, _) in crate::shared::instruction_targets(&fx.home) {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            let _ = fs::remove_file(&path);
            fs::write(path, "client-specific rules\n").unwrap();
        }
        let items = gather(&fx.paths, &fx.home, None).unwrap();
        for relative in [
            ".claude/CLAUDE.md",
            ".codex/AGENTS.md",
            ".config/opencode/AGENTS.md",
            ".gemini/GEMINI.md",
        ] {
            assert!(
                items
                    .iter()
                    .any(|item| item.kind == ItemKind::Decision && item.detail.contains(relative)),
                "missing global instruction drift for {relative}: {items:?}"
            );
        }
        assert!(!decision_instances(&items).is_empty());
        assert!(
            !items
                .iter()
                .any(|item| item.detail.contains("client-specific rules"))
        );
    }

    #[test]
    fn missing_instruction_links_apply_without_replacing_existing_rules() {
        let fx = fixture();
        apply_additive(&fx.paths, &fx.home, None).unwrap();
        let codex = fx.home.join(".codex/AGENTS.md");
        fs::remove_file(&codex).unwrap();
        let opencode = fx.home.join(".config/opencode/AGENTS.md");
        fs::create_dir_all(opencode.parent().unwrap()).unwrap();
        fs::write(&opencode, "private opencode rules\n").unwrap();
        let wrong = fx.home.join(".gemini/GEMINI.md");
        fs::create_dir_all(wrong.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(fx.home.join("missing.md"), &wrong).unwrap();
        let items = instruction_items(&fx.home);
        assert_eq!(items.len(), 3, "{items:?}");
        assert_eq!(
            items
                .iter()
                .filter(|item| item.kind == ItemKind::Additive)
                .count(),
            1
        );
        apply_additive(&fx.paths, &fx.home, None).unwrap();
        assert_eq!(fs::read_link(&codex).unwrap(), fx.home.join("AGENTS.md"));
        assert_eq!(
            fs::read_to_string(&opencode).unwrap(),
            "private opencode rules\n"
        );
        assert_eq!(fs::read_link(&wrong).unwrap(), fx.home.join("missing.md"));
        assert_eq!(instruction_items(&fx.home).len(), 2);
        assert!(
            apply_additive(&fx.paths, &fx.home, None)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn instruction_drift_clears_after_linking_and_reports_missing_source() {
        let fx = fixture();
        let changes = shared::plan_instructions_link(&fx.home, &fx.paths.state_dir, true).unwrap();
        apply_changes(&changes).unwrap();
        assert!(instruction_items(&fx.home).is_empty());
        fs::remove_file(fx.home.join("AGENTS.md")).unwrap();
        let items = instruction_items(&fx.home);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].kind, ItemKind::Decision);
        assert!(
            items[0]
                .detail
                .contains("shared instruction source missing")
        );
    }

    #[test]
    fn instruction_sync_skips_uninstalled_harnesses() {
        let fx = fixture();
        apply_additive(&fx.paths, &fx.home, None).unwrap();
        assert!(!fx.home.join(".config/opencode").exists());
        assert!(!fx.home.join(".gemini").exists());
        assert!(instruction_items(&fx.home).is_empty());
    }

    #[test]
    fn agentdeck_blocks_are_restored_and_removed_with_their_plugin() {
        let fx = fixture();
        let set = |on: bool| {
            Registry::update(&fx.paths, |r| {
                for name in [
                    crate::plugins::PLUGIN_AGENT_PROCESS,
                    crate::plugins::PLUGIN_ROUTER,
                ] {
                    if on {
                        r.plugins.insert(name.into(), true);
                    } else {
                        r.plugins.remove(name);
                    }
                }
                Ok(())
            })
            .unwrap();
        };
        let block_items = || {
            gather(&fx.paths, &fx.home, None)
                .unwrap()
                .into_iter()
                .filter(|i| i.instance == BLOCKS_GROUP_ID)
                .collect::<Vec<_>>()
        };
        let agents = fx.home.join("AGENTS.md");
        set(true);
        // CLAUDE.md links to AGENTS.md: one block item plus the shipped skills.
        assert_eq!(block_items().len(), 2);
        assert!(block_items().iter().all(|i| i.kind == ItemKind::Additive));
        restore_blocks(&fx.paths, &fx.home).unwrap();
        let skill =
            crate::plugins::plugin_skills_dir(&fx.paths).join("t3-routed-workflow/SKILL.md");
        let shipped = fs::read_to_string(&skill).unwrap();
        let link = fx.home.join(".claude/skills/t3-routed-workflow");
        assert_eq!(fs::read_link(&link).unwrap(), skill.parent().unwrap());
        let fresh = fs::read_to_string(&agents).unwrap();
        assert!(
            fresh.starts_with("me\n<!-- agent-process:begin -->\n"),
            "{fresh}"
        );
        assert!(fresh.contains("<!-- model-route:begin -->"), "{fresh}");
        assert!(block_items().is_empty());

        // Hand edits to shipped skills are reverted.
        fs::write(&skill, "mine").unwrap();
        assert_eq!(block_items().len(), 1);
        restore_blocks(&fx.paths, &fx.home).unwrap();
        assert_eq!(fs::read_to_string(&skill).unwrap(), shipped);

        // A hand edit inside a block is reverted; text outside survives.
        let edited = fresh
            .replacen("me\n", "me\nmine\n", 1)
            .replace("agent-process list", "agent-process ls");
        fs::write(&agents, &edited).unwrap();
        assert_eq!(block_items().len(), 1);
        apply_additive(&fx.paths, &fx.home, None).unwrap();
        assert_eq!(
            fs::read_to_string(&agents).unwrap(),
            fresh.replacen("me\n", "me\nmine\n", 1)
        );

        // Disabled plugins leave no agentdeck lines behind.
        set(false);
        restore_blocks(&fx.paths, &fx.home).unwrap();
        assert_eq!(fs::read_to_string(&agents).unwrap(), "me\nmine\n");
        assert!(!skill.exists());
        assert!(fs::symlink_metadata(&link).is_err());

        // Broken markers are never rewritten blindly.
        fs::write(&agents, "<!-- agent-process:begin -->\nx\n").unwrap();
        let items = block_items();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].kind, ItemKind::Decision);
        assert!(restore_blocks(&fx.paths, &fx.home).is_err());
    }

    #[test]
    fn auto_apply_defaults_off() {
        let fx = fixture();
        assert!(!auto_apply_enabled(&fx.paths));
        set_auto_apply(&fx.paths, true, false).unwrap();
        assert!(auto_apply_enabled(&fx.paths));
        set_auto_apply(&fx.paths, false, false).unwrap();
        assert!(!auto_apply_enabled(&fx.paths));
        // Dry-run flips nothing.
        set_auto_apply(&fx.paths, true, true).unwrap();
        assert!(!auto_apply_enabled(&fx.paths));
    }

    #[test]
    fn classification_table() {
        let fx = fixture();
        // Fresh secondaries: only additive drift (missing links/keys).
        let items = gather(&fx.paths, &fx.home, None).unwrap();
        assert!(!items.is_empty());
        assert!(
            items.iter().all(|i| i.kind == ItemKind::Additive),
            "{items:?}"
        );
        // Wrong link target -> decision.
        let cx = fx.home.join("codex-second");
        fs::create_dir_all(&cx).unwrap();
        std::os::unix::fs::symlink("/tmp/elsewhere", cx.join("config.toml")).unwrap();
        let items = gather(&fx.paths, &fx.home, None).unwrap();
        assert!(kinds(&items, "cx-second").contains(&ItemKind::Decision));
        // Real entry where a link belongs -> decision.
        let cl = fx.home.join("claude-second");
        fs::create_dir_all(cl.join("skills")).unwrap();
        let items = gather(&fx.paths, &fx.home, None).unwrap();
        assert!(kinds(&items, "cl-second").contains(&ItemKind::Decision));
        // Changed settings value -> decision.
        fs::remove_dir_all(cl.join("skills")).unwrap();
        apply_additive(&fx.paths, &fx.home, None).unwrap();
        fs::write(cl.join("settings.json"), "{\"theme\":\"light\"}\n").unwrap();
        let items = gather(&fx.paths, &fx.home, None).unwrap();
        assert!(
            items.iter().any(|i| i.instance == "cl-second"
                && i.kind == ItemKind::Decision
                && i.detail.contains("theme")),
            "{items:?}"
        );
        // Secondary-only key -> decision (a deletion/import question).
        fs::write(
            cl.join("settings.json"),
            "{\"theme\":\"dark\",\"mine\":1}\n",
        )
        .unwrap();
        let items = gather(&fx.paths, &fx.home, None).unwrap();
        assert!(
            items.iter().any(|i| i.instance == "cl-second"
                && i.kind == ItemKind::Decision
                && i.detail.contains("mine")),
            "{items:?}"
        );
        // Shadow-only extra + linked auth.json -> decision; other private
        // links hold no credentials -> additive (T3 removes them too).
        fs::write(cx.join("notes.txt"), "scratch").unwrap();
        std::os::unix::fs::symlink("/tmp/elsewhere-auth", cx.join("auth.json")).unwrap();
        std::os::unix::fs::symlink("/tmp/elsewhere", cx.join("models_cache.json")).unwrap();
        let items = gather(&fx.paths, &fx.home, None).unwrap();
        let cx_kinds = kinds(&items, "cx-second");
        for (want, kind) in [
            ("shadow-only notes.txt", ItemKind::Decision),
            ("private auth.json is a symlink", ItemKind::Decision),
            ("private models_cache.json is a symlink", ItemKind::Additive),
        ] {
            assert!(
                items
                    .iter()
                    .any(|i| i.instance == "cx-second" && i.kind == kind && i.detail == want),
                "{items:?}"
            );
        }
        assert!(cx_kinds.contains(&ItemKind::Decision));
    }

    #[test]
    fn additive_apply_is_idempotent() {
        let fx = fixture();
        let first = apply_additive(&fx.paths, &fx.home, None).unwrap();
        assert!(!first.is_empty());
        let items = gather(&fx.paths, &fx.home, None).unwrap();
        // Only decision-kind drift may remain; here everything was additive.
        assert!(items.is_empty(), "{items:?}");
        let second = apply_additive(&fx.paths, &fx.home, None).unwrap();
        assert!(second.is_empty());
    }

    #[test]
    fn decision_items_never_written() {
        let fx = fixture();
        apply_additive(&fx.paths, &fx.home, None).unwrap();
        set_auto_apply(&fx.paths, true, false).unwrap();
        // Plant decision drift on both harnesses.
        let cl = fx.home.join("claude-second");
        fs::write(cl.join("settings.json"), "{\"theme\":\"light\"}\n").unwrap();
        let before_settings = fs::read(cl.join("settings.json")).unwrap();
        let cx = fx.home.join("codex-second");
        let link = cx.join("config.toml");
        fs::remove_file(&link).unwrap();
        fs::write(&link, "mine").unwrap();
        let before_shadow = fs::read(&link).unwrap();
        // Even with auto_apply on, apply_additive writes nothing decided.
        let applied = apply_additive(&fx.paths, &fx.home, None).unwrap();
        assert!(applied.is_empty(), "{applied:?}");
        assert_eq!(fs::read(cl.join("settings.json")).unwrap(), before_settings);
        assert_eq!(fs::read(&link).unwrap(), before_shadow);
        // Drift is still reported.
        let items = gather(&fx.paths, &fx.home, None).unwrap();
        assert!(items.iter().any(|i| i.kind == ItemKind::Decision));
    }

    #[test]
    fn t3_envelope_mismatch_is_not_drift() {
        // T3 provider-instance envelopes (enabled/config) are explicit T3
        // management (`t3 sync`), not Drift: neither missing instances, nor
        // an enabled-flag-only mismatch, may surface as sync items (and so
        // never as a Drift badge or background notification).
        let fx = fixture();
        let t3_root = fx.dir.join("t3");
        fs::create_dir_all(t3_root.join("userdata")).unwrap();
        let settings = t3_root.join("userdata/settings.json");
        // Managed instances absent: T3 sync would create them.
        fs::write(&settings, "{\"providerInstances\":{}}").unwrap();
        let entries = crate::t3::sync_t3(&fx.paths, &t3_root, true).unwrap();
        assert!(
            entries.iter().any(|e| e.action != "unchanged"),
            "{entries:?}"
        );
        let items = gather(&fx.paths, &fx.home, Some(&t3_root)).unwrap();
        assert!(items.iter().all(|i| i.harness != "t3"), "{items:?}");
        // Enabled-flag-only mismatch (the reported antigravity case).
        crate::t3::sync_t3(&fx.paths, &t3_root, false).unwrap();
        let raw = fs::read_to_string(&settings).unwrap();
        let mut v: serde_json::Value = serde_json::from_str(&raw).unwrap();
        v["providerInstances"]["cl-second"]["enabled"] = serde_json::Value::Bool(false);
        fs::write(&settings, serde_json::to_string_pretty(&v).unwrap()).unwrap();
        let entries = crate::t3::sync_t3(&fx.paths, &t3_root, true).unwrap();
        assert!(entries.iter().any(|e| e.action == "updated"), "{entries:?}");
        let items = gather(&fx.paths, &fx.home, Some(&t3_root)).unwrap();
        assert!(items.iter().all(|i| i.harness != "t3"), "{items:?}");
        assert!(
            decision_instances(&items)
                .iter()
                .all(|id| !id.starts_with("t3:")),
            "{items:?}"
        );
        // Explicit T3 sync still sees (and writes) the mismatch.
        let before = fs::read(&settings).unwrap();
        apply_additive(&fx.paths, &fx.home, Some(&t3_root)).unwrap();
        assert_eq!(fs::read(&settings).unwrap(), before);
    }

    #[test]
    fn additive_apply_imports_new_enabled_t3_instances() {
        let fx = fixture();
        apply_additive(&fx.paths, &fx.home, None).unwrap();
        let t3_root = fx.dir.join("t3");
        fs::create_dir_all(t3_root.join("userdata")).unwrap();
        let settings = t3_root.join("userdata/settings.json");
        let raw = r#"{"providerInstances": {
            "antigravity_2": {"driver": "antigravity", "enabled": true, "config": {}},
            "codex_old": {"driver": "codex", "enabled": false, "config": {}}
        }}"#;
        fs::write(&settings, raw).unwrap();
        // gather previews pending enabled T3 imports as Additive (never Decision).
        let pending = gather(&fx.paths, &fx.home, Some(&t3_root)).unwrap();
        assert!(
            pending.iter().any(|i| i.instance == "antigravity_2"
                && i.harness == "agy"
                && i.kind == ItemKind::Additive),
            "{pending:?}"
        );
        assert!(pending.iter().all(|i| i.instance != "codex_old"));
        let applied = apply_additive(&fx.paths, &fx.home, Some(&t3_root)).unwrap();
        assert!(
            applied
                .iter()
                .any(|c| matches!(c, Change::WriteFile { path, .. }
                if *path == fx.paths.registry_file())),
            "{applied:?}"
        );
        let reg = Registry::load(&fx.paths).unwrap();
        assert!(reg.get("antigravity_2").is_some_and(|i| i.t3));
        assert!(reg.get("codex_old").is_none());
        let u = reg.usage.iter().find(|u| u.id == "antigravity-2").unwrap();
        assert_eq!(u.instance.as_deref(), Some("antigravity_2"));
        assert_eq!(fs::read_to_string(&settings).unwrap(), raw);
        assert!(
            apply_additive(&fx.paths, &fx.home, Some(&t3_root))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn additive_apply_syncs_t3_provider_renames() {
        let fx = fixture();
        apply_additive(&fx.paths, &fx.home, None).unwrap();
        let t3_root = fx.dir.join("t3");
        fs::create_dir_all(t3_root.join("userdata")).unwrap();
        let settings = t3_root.join("userdata/settings.json");
        fs::write(
            &settings,
            r#"{"providerInstances": {
                "antigravity_5": {"driver": "antigravity", "displayName": "Antigravity", "enabled": true, "config": {}}
            }}"#,
        )
        .unwrap();
        apply_additive(&fx.paths, &fx.home, Some(&t3_root)).unwrap();
        let reg = Registry::load(&fx.paths).unwrap();
        assert_eq!(
            reg.get("antigravity_5").unwrap().display_name,
            "Antigravity"
        );

        let renamed = r#"{"providerInstances": {
            "antigravity_5": {"driver": "antigravity", "displayName": "Antigravity 5", "enabled": true, "config": {}}
        }}"#;
        fs::write(&settings, renamed).unwrap();

        let pending = gather(&fx.paths, &fx.home, Some(&t3_root)).unwrap();
        assert!(
            pending
                .iter()
                .any(|i| i.instance == "antigravity_5" && i.kind == ItemKind::Additive),
            "{pending:?}"
        );
        assert!(decision_instances(&pending).is_empty(), "{pending:?}");

        let applied = apply_additive(&fx.paths, &fx.home, Some(&t3_root)).unwrap();
        assert!(
            applied
                .iter()
                .any(|c| matches!(c, Change::WriteFile { path, .. }
                if *path == fx.paths.registry_file())),
            "{applied:?}"
        );
        let reg = Registry::load(&fx.paths).unwrap();
        assert_eq!(
            reg.get("antigravity_5").unwrap().display_name,
            "Antigravity 5"
        );
        let usage = reg.usage.iter().find(|u| u.id == "antigravity-5").unwrap();
        assert_eq!(usage.display, "Antigravity 5");
        assert_eq!(fs::read_to_string(&settings).unwrap(), renamed);
        assert!(
            apply_additive(&fx.paths, &fx.home, Some(&t3_root))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn corrupt_t3_settings_does_not_fail_additive_apply() {
        let fx = fixture();
        let t3_root = fx.dir.join("t3");
        fs::create_dir_all(t3_root.join("userdata")).unwrap();
        fs::write(t3_root.join("userdata/settings.json"), "{ broken").unwrap();
        let applied = apply_additive(&fx.paths, &fx.home, Some(&t3_root)).unwrap();
        assert!(!applied.is_empty(), "claude/codex drift still applied");
    }

    #[test]
    fn notified_hash_round_trip() {
        let fx = fixture();
        assert_eq!(last_notified(&fx.paths.state_dir), None);
        store_notified(&fx.paths.state_dir, Some(42)).unwrap();
        assert_eq!(last_notified(&fx.paths.state_dir), Some(42));
        store_notified(&fx.paths.state_dir, None).unwrap();
        assert_eq!(last_notified(&fx.paths.state_dir), None);
    }

    #[test]
    fn no_values_in_details() {
        let fx = fixture();
        apply_additive(&fx.paths, &fx.home, None).unwrap();
        // Leak a would-be secret into drift and check the summaries.
        let cl = fx.home.join("claude-second");
        fs::write(cl.join("settings.json"), "{\"theme\":\"s3cr3t-value\"}\n").unwrap();
        let items = gather(&fx.paths, &fx.home, None).unwrap();
        let text = items
            .iter()
            .map(|i| format!("{} {}", i.instance, i.detail))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!text.contains("s3cr3t-value"), "{text}");
        assert!(!text.contains("\"P\""), "{text}");
        let _ = apply_changes(&[]);
    }

    #[test]
    fn mcp_items_reports_antigravity_tool_parity_as_decision_and_clears_when_sanitized() {
        let fx = fixture();
        fs::write(
            fx.home.join(".claude.json"),
            r#"{"mcpServers":{"shared":{"type":"http","url":"http://127.0.0.1:8080/mcp"}}}"#,
        )
        .unwrap();
        let t3_root = fx.dir.join("t3");
        let schema_dir =
            t3_root.join("userdata/providers/antigravity/prof-1/antigravity-acp/mcp/shared");
        fs::create_dir_all(&schema_dir).unwrap();
        fs::write(
            schema_dir.join("blockfield-cp__settings.read.json"),
            r#"{"name":"blockfield-cp__settings.read","parameters":null}"#,
        )
        .unwrap();

        let items = mcp_items(&fx.home, Some(&t3_root));
        let parity = items
            .iter()
            .find(|i| i.instance == format!("{MCP_PARITY_PREFIX}shared"))
            .expect("parity decision item expected");
        assert_eq!(parity.kind, ItemKind::Decision);
        assert!(parity.detail.contains("blockfield-cp__settings.read"));

        // Replace with sanitized schema name -> parity drift disappears.
        fs::remove_file(schema_dir.join("blockfield-cp__settings.read.json")).unwrap();
        fs::write(
            schema_dir.join("blockfield-cp__settings_read.json"),
            r#"{"name":"blockfield-cp__settings_read","parameters":{"type":"object"}}"#,
        )
        .unwrap();
        let after = mcp_items(&fx.home, Some(&t3_root));
        assert!(
            after
                .iter()
                .all(|i| !i.instance.starts_with(MCP_PARITY_PREFIX)),
            "parity warning must clear once tools are sanitized: {after:?}"
        );
    }
}
