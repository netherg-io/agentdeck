//! Shared cross-harness management: skills, global instruction files and MCP
//! servers. Every function takes an explicit `home` (plus [`Paths`] for
//! state), so tests run on temp dirs and production passes the real `$HOME`.
//!
//! Behaviour mirrors `~/.general/scripts/sync-skills`: harness skill dirs get
//! one symlink per shared skill, while agy dirs get real copies (its file tool
//! refuses symlinks pointing outside its own dirs) carrying a
//! `.sync-skills-source` marker. Entries this tool owns are tracked in a
//! manifest in the state dir; foreign entries are reported, never deleted.

use std::collections::BTreeSet;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::Context;
use serde_json::{Map, Value};

use crate::changes::{Change, backup_dest, describe_diff, plan_write_file};
use crate::paths::Paths;
use crate::registry::Registry;

/// Marker inside a copied skill dir, same name sync-skills uses so both tools
/// agree on which copies are managed.
pub const SKILL_MARKER: &str = ".sync-skills-source";
/// Skills that live per-harness and are never synced (sync-skills rule).
/// Per-harness variants kept by their own installers, never synced.
pub const SKIP_SKILLS: [&str; 2] = ["impeccable", "synced"];
/// Ponytail plugin skills the owner does not want shared to other harnesses.
const SKIP_PONYTAIL: [&str; 2] = ["ponytail-gain", "ponytail-help"];
/// Owned-entry manifest in the state dir.
const MANIFEST: &str = "shared-skills.json";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkillMode {
    Link,
    Copy,
}

pub struct SkillTarget {
    pub dir: PathBuf,
    pub mode: SkillMode,
    pub plugin: bool,
}

/// Per-harness skill dirs, mirroring the sync-skills target list
/// (`dir:plugin:mode`). Only existing dirs are managed; missing ones are
/// skipped, never created.
pub fn skill_targets(home: &Path) -> Vec<SkillTarget> {
    let mut out = Vec::new();
    // (relative dir, gets ponytail plugin skills, link or copy)
    let fixed: &[(&str, bool, SkillMode)] = &[
        (".claude/skills", false, SkillMode::Link),
        (".claude-second/skills", false, SkillMode::Link),
        (".claude-third/skills", false, SkillMode::Link),
        (".claude-fourth/skills", false, SkillMode::Link),
        (".codex/skills", false, SkillMode::Link),
        (".codex-t3/second/skills", false, SkillMode::Link),
        (".agents/skills", true, SkillMode::Link),
        (".config/opencode/skills", true, SkillMode::Link),
        (".gemini/skills", true, SkillMode::Copy),
        (".gemini/config/skills", true, SkillMode::Copy),
    ];
    for (rel, plugin, mode) in fixed {
        out.push(SkillTarget {
            dir: home.join(rel),
            mode: *mode,
            plugin: *plugin,
        });
    }
    // One T3 antigravity profile dir per hash dir, like sync-skills.
    if let Ok(rd) = fs::read_dir(home.join(".t3/userdata/providers/antigravity")) {
        let mut subs: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path().join("config/skills"))
            .collect();
        subs.sort();
        for dir in subs {
            out.push(SkillTarget {
                dir,
                mode: SkillMode::Copy,
                plugin: true,
            });
        }
    }
    out
}

/// Skills source dirs: `[shared] skills_source` in instances.toml, a single
/// dir or a list (default `~/.general/skills` then `~/.agents/skills`, the
/// sync-skills sources in its order; later entries win on a name clash).
pub fn skills_source(paths: &Paths, home: &Path) -> Vec<PathBuf> {
    // Plugin-shipped skills come last so they win over stale hand copies.
    let mut dirs = configured_sources(paths, home);
    dirs.push(crate::plugins::plugin_skills_dir(paths));
    dirs
}

/// The configured (non-plugin) skill sources, in sync order.
pub fn configured_sources(paths: &Paths, home: &Path) -> Vec<PathBuf> {
    if let Ok(reg) = Registry::load(paths)
        && let Some(table) = reg.extra.get("shared").and_then(|v| v.as_table())
        && let Some(value) = table.get("skills_source")
    {
        let mut dirs = Vec::new();
        if let Some(dir) = value.as_str() {
            dirs.push(expand_home(dir, home));
        } else if let Some(list) = value.as_array() {
            dirs.extend(
                list.iter()
                    .filter_map(|v| v.as_str())
                    .map(|dir| expand_home(dir, home)),
            );
        }
        if !dirs.is_empty() {
            return dirs;
        }
    }
    vec![home.join(".general/skills"), home.join(".agents/skills")]
}

pub(crate) fn expand_home(value: &str, home: &Path) -> PathBuf {
    if value == "~" {
        home.to_path_buf()
    } else if let Some(rest) = value.strip_prefix("~/") {
        home.join(rest)
    } else {
        PathBuf::from(value)
    }
}

struct SkillSrc {
    name: String,
    path: PathBuf,
}

/// Source skills merged over every source dir: entries with a `SKILL.md`
/// that are not symlinks and not per-harness names. On a name clash the
/// later source wins (sync-skills order). Plugin targets additionally get
/// the ponytail skills (harnesses that load the plugin themselves must not).
fn skill_sources(sources: &[PathBuf], home: &Path, plugin: bool) -> Vec<SkillSrc> {
    let mut out = Vec::new();
    for source in sources {
        collect_skills(source, &mut out);
    }
    if plugin {
        let mut ponytail = Vec::new();
        collect_skills(
            &home.join(".claude/plugins/marketplaces/ponytail/skills"),
            &mut ponytail,
        );
        ponytail.retain(|s| !SKIP_PONYTAIL.contains(&s.name.as_str()));
        out.extend(ponytail);
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    // Stable sort keeps the later source last in each name group; keep that one.
    let mut seen = BTreeSet::new();
    let mut deduped: Vec<SkillSrc> = out
        .into_iter()
        .rev()
        .filter(|s| seen.insert(s.name.clone()))
        .collect();
    deduped.sort_by(|a, b| a.name.cmp(&b.name));
    deduped
}

fn collect_skills(dir: &Path, out: &mut Vec<SkillSrc>) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if SKIP_SKILLS.contains(&name.as_str()) {
            continue;
        }
        let path = entry.path();
        if fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_symlink()) {
            continue;
        }
        if !path.join("SKILL.md").is_file() {
            continue;
        }
        out.push(SkillSrc { name, path });
    }
}

#[derive(Debug, Clone)]
pub enum SkillState {
    Ok,
    /// Target dir does not exist; skipped like sync-skills.
    NoDir,
    Missing,
    /// Symlink points elsewhere (or entry is unreadable).
    WrongLink {
        actual: Option<PathBuf>,
    },
    /// Copy content differs from the source.
    StaleCopy,
    /// Real entry this tool does not own; kept.
    Foreign,
    /// Owned entry whose source is gone; sync would remove it.
    StaleOwned,
}

impl SkillState {
    pub fn describe(&self) -> &'static str {
        match self {
            SkillState::Ok => "ok",
            SkillState::NoDir => "target dir missing, skipped",
            SkillState::Missing => "missing",
            SkillState::WrongLink { .. } => "points elsewhere",
            SkillState::StaleCopy => "copy outdated",
            SkillState::Foreign => "foreign entry, kept",
            SkillState::StaleOwned => "source gone, owned (sync removes)",
        }
    }
}

pub struct SkillStatus {
    pub target: PathBuf,
    pub skill: String,
    pub state: SkillState,
}

/// Read-only status across every target dir. Never writes.
pub fn skills_status(home: &Path, paths: &Paths) -> Vec<SkillStatus> {
    let source_dirs = skills_source(paths, home);
    let owned = read_manifest(&manifest_path(paths));
    let mut out = Vec::new();
    for target in skill_targets(home) {
        if !target.dir.is_dir() {
            out.push(SkillStatus {
                target: target.dir,
                skill: String::new(),
                state: SkillState::NoDir,
            });
            continue;
        }
        let sources = skill_sources(&source_dirs, home, target.plugin);
        let names: BTreeSet<&str> = sources.iter().map(|s| s.name.as_str()).collect();
        for src in &sources {
            let dst = target.dir.join(&src.name);
            // The source dir itself is never linked into itself.
            if dst == src.path {
                continue;
            }
            out.push(SkillStatus {
                target: target.dir.clone(),
                skill: src.name.clone(),
                state: link_state(&dst, &src.path, target.mode),
            });
        }
        // Stale owned entries and foreign entries.
        if let Ok(rd) = fs::read_dir(&target.dir) {
            for entry in rd.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if names.contains(name.as_str()) || name == ".DS_Store" {
                    continue;
                }
                let dst = entry.path();
                if source_dirs.contains(&dst) {
                    continue;
                }
                let state = if owned.contains(&dst) || managed_copy_of_gone_source(&dst) {
                    SkillState::StaleOwned
                } else {
                    SkillState::Foreign
                };
                out.push(SkillStatus {
                    target: target.dir.clone(),
                    skill: name,
                    state,
                });
            }
        }
    }
    out
}

fn link_state(dst: &Path, src: &Path, mode: SkillMode) -> SkillState {
    match fs::symlink_metadata(dst) {
        Err(e) if e.kind() == ErrorKind::NotFound => SkillState::Missing,
        Err(_) => SkillState::WrongLink { actual: None },
        Ok(m) if m.file_type().is_symlink() => {
            if mode == SkillMode::Copy {
                // A link where a copy belongs is replaced on sync.
                SkillState::StaleCopy
            } else if fs::read_link(dst).ok().as_deref() == Some(src) {
                SkillState::Ok
            } else {
                SkillState::WrongLink {
                    actual: fs::read_link(dst).ok(),
                }
            }
        }
        Ok(_) => {
            if mode == SkillMode::Copy {
                if copy_is_current(src, dst) {
                    SkillState::Ok
                } else if fs::read(dst.join(SKILL_MARKER)).is_ok() {
                    SkillState::StaleCopy
                } else {
                    SkillState::Foreign
                }
            } else {
                SkillState::Foreign
            }
        }
    }
}

/// A managed copy whose marker points at a source that no longer exists.
fn managed_copy_of_gone_source(dst: &Path) -> bool {
    match fs::read(dst.join(SKILL_MARKER)) {
        Ok(bytes) => {
            let src = PathBuf::from(String::from_utf8_lossy(&bytes).trim());
            !src.as_os_str().is_empty() && !src.join("SKILL.md").is_file()
        }
        Err(_) => false,
    }
}

/// Plan the full sync. Idempotent: a second run over applied state is `[]`
/// apart from no manifest write. Removes only manifest-owned entries (plus
/// managed copies of vanished sources); foreign entries are left alone.
pub fn plan_skills_sync(home: &Path, paths: &Paths) -> anyhow::Result<Vec<Change>> {
    let source_dirs = skills_source(paths, home);
    let manifest = manifest_path(paths);
    let owned = read_manifest(&manifest);
    let mut owned: BTreeSet<PathBuf> = owned.into_iter().collect();
    let mut changes = Vec::new();
    let mut seen = BTreeSet::new();
    for target in skill_targets(home) {
        if !target.dir.is_dir() {
            continue;
        }
        // Profile skill dirs are often links to one shared dir; planning it twice
        // would queue the same removal again and fail on the missing entry.
        if !seen.insert(fs::canonicalize(&target.dir).unwrap_or_else(|_| target.dir.clone())) {
            owned.retain(|p| !p.starts_with(&target.dir));
            continue;
        }
        let sources = skill_sources(&source_dirs, home, target.plugin);
        let names: BTreeSet<&str> = sources.iter().map(|s| s.name.as_str()).collect();
        for src in &sources {
            let dst = target.dir.join(&src.name);
            if dst == src.path {
                continue;
            }
            match target.mode {
                SkillMode::Link => match fs::symlink_metadata(&dst) {
                    Err(e) if e.kind() == ErrorKind::NotFound => {
                        changes.push(Change::Symlink {
                            link: dst.clone(),
                            target: src.path.clone(),
                        });
                        owned.insert(dst);
                    }
                    Err(e) => return Err(e.into()),
                    Ok(m) if m.file_type().is_symlink() => {
                        if fs::read_link(&dst).ok().as_deref() != Some(src.path.as_path()) {
                            changes.push(Change::Symlink {
                                link: dst.clone(),
                                target: src.path.clone(),
                            });
                            owned.insert(dst);
                        } else {
                            owned.insert(dst);
                        }
                    }
                    // A real entry where a link belongs is foreign: keep it.
                    Ok(_) => {}
                },
                SkillMode::Copy => {
                    if copy_is_current(&src.path, &dst) {
                        owned.insert(dst);
                        continue;
                    }
                    let managed = fs::read_link(&dst).is_ok()
                        || fs::read(dst.join(SKILL_MARKER)).is_ok()
                        || fs::symlink_metadata(&dst).is_err()
                        || owned.contains(&dst);
                    if !managed {
                        continue; // foreign real dir: report, never touch
                    }
                    if fs::symlink_metadata(&dst).is_ok() {
                        changes.push(Change::BackupRemove {
                            path: dst.clone(),
                            backup: backup_dest(&paths.state_dir, &src.name),
                        });
                    }
                    changes.extend(plan_copy(&src.path, &dst)?);
                    owned.insert(dst);
                }
            }
        }
        if let Ok(rd) = fs::read_dir(&target.dir) {
            for entry in rd.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if names.contains(name.as_str()) || name == ".DS_Store" {
                    continue;
                }
                let dst = entry.path();
                if source_dirs.contains(&dst) {
                    continue;
                }
                if owned.contains(&dst) || managed_copy_of_gone_source(&dst) {
                    changes.push(Change::BackupRemove {
                        path: dst.clone(),
                        backup: backup_dest(&paths.state_dir, &name),
                    });
                    owned.remove(&dst);
                }
                // Foreign entries are never removed.
            }
        }
    }
    let new_manifest = render_manifest(&owned);
    let old_manifest = fs::read(&manifest).ok();
    changes.extend(plan_write_file(
        manifest,
        old_manifest.as_deref(),
        &new_manifest,
    ));
    Ok(changes)
}

/// True when `dst` is a copy of `src`: marker names this source and every
/// file matches (the content-hash skip).
fn copy_is_current(src: &Path, dst: &Path) -> bool {
    if !dst.is_dir() || dst.is_symlink() {
        return false;
    }
    let marker = fs::read(dst.join(SKILL_MARKER));
    if marker.map(|b| b != marker_bytes(src)).unwrap_or(true) {
        return false;
    }
    let Some(src_files) = copy_files(src) else {
        return false;
    };
    for (rel, bytes) in &src_files {
        if fs::read(dst.join(rel)).ok().as_deref() != Some(bytes.as_slice()) {
            return false;
        }
    }
    // No extra files in the copy (sync-skills replaces the whole dir).
    let mut dst_files = Vec::new();
    if !collect_files(dst, dst, &mut dst_files) {
        return false;
    }
    let src_names: BTreeSet<&Path> = src_files.iter().map(|(r, _)| r.as_path()).collect();
    dst_files
        .iter()
        .all(|(r, _)| r == Path::new(SKILL_MARKER) || src_names.contains(r.as_path()))
}

/// Prepended to the agy description of a user-invoked skill.
const USER_INVOKED: &str = "User-invoked only (load only when explicitly named by the user). ";

/// Source files as an agy copy holds them. Copy targets are all agy, which
/// hides `disable-model-invocation: true` skills from its skill list, so the
/// copy drops that flag and marks the description user-invoked instead.
fn copy_files(src: &Path) -> Option<Vec<(PathBuf, Vec<u8>)>> {
    let mut files = Vec::new();
    if !collect_files(src, src, &mut files) {
        return None;
    }
    for (rel, bytes) in &mut files {
        if rel == Path::new("SKILL.md") {
            *bytes = agy_skill_md(std::mem::take(bytes));
        }
    }
    Some(files)
}

/// Top-level `key: value` of a frontmatter line, value trimmed.
fn top_key(line: &str) -> Option<(&str, &str)> {
    if line.starts_with([' ', '\t']) {
        return None;
    }
    line.split_once(':').map(|(k, v)| (k.trim(), v.trim()))
}

/// Trailing YAML `#` comment outside quotes: `true # why` is boolean true.
/// A `#` without preceding whitespace is not a comment (`true#x` stays as is).
pub(crate) fn strip_yaml_comment(v: &str) -> &str {
    if v.starts_with(['"', '\'']) {
        return v;
    }
    match v.find('#') {
        Some(i) if i == 0 || v.as_bytes()[i - 1].is_ascii_whitespace() => v[..i].trim_end(),
        _ => v,
    }
}

/// `SKILL.md` rewritten for agy; byte-for-byte unchanged unless its
/// frontmatter has `disable-model-invocation: true`. Idempotent.
fn agy_skill_md(bytes: Vec<u8>) -> Vec<u8> {
    let Ok(text) = std::str::from_utf8(&bytes) else {
        return bytes;
    };
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    if lines.first().map(|l| l.trim_end()) != Some("---") {
        return bytes;
    }
    let Some(end) = (1..lines.len()).find(|&i| lines[i].trim_end() == "---") else {
        return bytes;
    };
    let is_key =
        |i: usize, key: &str| top_key(lines[i]).is_some_and(|(k, _)| k.eq_ignore_ascii_case(key));
    let Some(flag) = (1..end).find(|&i| {
        is_key(i, "disable-model-invocation")
            && top_key(lines[i])
                .is_some_and(|(_, v)| strip_yaml_comment(v).eq_ignore_ascii_case("true"))
    }) else {
        return bytes;
    };
    let eol = if lines[flag].ends_with("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let plain = format!("description: {}{eol}", USER_INVOKED.trim_end());
    let mut out: Vec<String> = lines.iter().map(|l| l.to_string()).collect();
    out[flag].clear();
    let Some(d) = (1..end).find(|&i| is_key(i, "description")) else {
        out[flag] = plain;
        return out.concat().into_bytes();
    };
    let line = lines[d];
    let value = line[line.find(':').unwrap() + 1..].trim_start();
    // (line, byte offset) where the description text starts.
    let at = if value.starts_with(['"', '\'']) {
        Some((d, line.len() - value.len() + 1))
    } else if value.is_empty() || value.starts_with(['>', '|']) {
        // Block or multi-line scalar: its first indented content line.
        (d + 1..end)
            .take_while(|&i| lines[i].starts_with([' ', '\t']) || lines[i].trim().is_empty())
            .find(|&i| !lines[i].trim().is_empty())
            .map(|i| (i, lines[i].len() - lines[i].trim_start().len()))
    } else {
        Some((d, line.len() - value.len()))
    };
    match at {
        Some((i, pos)) if lines[i][pos..].starts_with(USER_INVOKED) => {}
        Some((i, pos)) => out[i].insert_str(pos, USER_INVOKED),
        None => out[d] = plain,
    }
    out.concat().into_bytes()
}

fn marker_bytes(src: &Path) -> Vec<u8> {
    format!("{}\n", src.display()).into_bytes()
}

fn collect_files(root: &Path, dir: &Path, out: &mut Vec<(PathBuf, Vec<u8>)>) -> bool {
    let Ok(rd) = fs::read_dir(dir) else {
        return false;
    };
    for entry in rd.flatten() {
        let path = entry.path();
        let Ok(ft) = entry.file_type() else {
            return false;
        };
        if ft.is_symlink() {
            return false;
        }
        if ft.is_dir() {
            if !collect_files(root, &path, out) {
                return false;
            }
        } else if let Ok(bytes) = fs::read(&path) {
            out.push((path.strip_prefix(root).unwrap().to_path_buf(), bytes));
        } else {
            return false;
        }
    }
    true
}

/// `Mkdir` + one `WriteFile` per file plus the marker. Copies never carry a
/// per-file backup (they are generated); the replaced dir is backed up first.
fn plan_copy(src: &Path, dst: &Path) -> anyhow::Result<Vec<Change>> {
    let Some(mut files) = copy_files(src) else {
        anyhow::bail!("cannot read skill source {}", src.display());
    };
    let mut changes = vec![Change::Mkdir {
        path: dst.to_path_buf(),
    }];
    files.sort_by(|a, b| a.0.cmp(&b.0));
    // The old dir is removed before these writes, so every file is new:
    // diffing against it would skip unchanged files and leave them missing.
    for (rel, bytes) in files {
        changes.extend(plan_write_file(dst.join(rel), None, &bytes));
    }
    changes.extend(plan_write_file(
        dst.join(SKILL_MARKER),
        None,
        &marker_bytes(src),
    ));
    Ok(changes)
}

fn manifest_path(paths: &Paths) -> PathBuf {
    paths.state_dir.join(MANIFEST)
}

fn read_manifest(path: &Path) -> Vec<PathBuf> {
    fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .and_then(|v| v.get("owned")?.as_array().cloned())
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(PathBuf::from))
                .collect()
        })
        .unwrap_or_default()
}

fn render_manifest(owned: &BTreeSet<PathBuf>) -> Vec<u8> {
    let list: Vec<&str> = owned.iter().filter_map(|p| p.to_str()).collect();
    format!(
        "{}\n",
        serde_json::to_string_pretty(&serde_json::json!({"owned": list})).unwrap_or_default()
    )
    .into_bytes()
}

// ---- instruction files ---------------------------------------------------

/// The shared instruction source every harness file links to.
pub fn instruction_source(home: &Path) -> PathBuf {
    home.join("AGENTS.md")
}

/// Global instruction files per harness and the shared source they link to:
/// Claude `CLAUDE.md`, Codex/OpenCode `AGENTS.md`, agy `GEMINI.md`.
pub fn instruction_targets(home: &Path) -> Vec<(PathBuf, PathBuf)> {
    let src = instruction_source(home);
    vec![
        (home.join(".claude/CLAUDE.md"), src.clone()),
        (home.join(".codex/AGENTS.md"), src.clone()),
        (home.join(".config/opencode/AGENTS.md"), src.clone()),
        (home.join(".gemini/GEMINI.md"), src),
    ]
}

#[derive(Debug, Clone)]
pub enum InstrState {
    Linked,
    Missing,
    WrongLink { actual: Option<PathBuf> },
    RealSame,
    RealDiff,
}

impl InstrState {
    pub fn describe(&self) -> String {
        match self {
            InstrState::Linked => "symlink to shared source".to_string(),
            InstrState::Missing => "missing".to_string(),
            InstrState::WrongLink { actual } => match actual {
                Some(a) => format!("symlink to {}, expected shared source", a.display()),
                None => "unreadable symlink".to_string(),
            },
            InstrState::RealSame => "real file, same content (link would back it up)".to_string(),
            InstrState::RealDiff => "real file, different content (needs --replace)".to_string(),
        }
    }
}

pub struct InstrStatus {
    pub path: PathBuf,
    pub state: InstrState,
}

/// Read-only status. Never writes.
pub fn instructions_status(home: &Path) -> Vec<InstrStatus> {
    instruction_targets(home)
        .into_iter()
        .map(|(path, src)| {
            let state = match fs::symlink_metadata(&path) {
                Err(e) if e.kind() == ErrorKind::NotFound => InstrState::Missing,
                Err(_) => InstrState::WrongLink { actual: None },
                Ok(m) if m.file_type().is_symlink() => {
                    if fs::read_link(&path).ok().as_deref() == Some(src.as_path()) {
                        InstrState::Linked
                    } else {
                        InstrState::WrongLink {
                            actual: fs::read_link(&path).ok(),
                        }
                    }
                }
                Ok(_) => {
                    let same = fs::read(&path)
                        .ok()
                        .zip(fs::read(&src).ok())
                        .is_some_and(|(a, b)| a == b);
                    if same {
                        InstrState::RealSame
                    } else {
                        InstrState::RealDiff
                    }
                }
            };
            InstrStatus { path, state }
        })
        .collect()
}

/// Plan linking every target at the shared source. A real file is replaced
/// only after a backup, and only when its contents match the source or
/// `replace` is given. Marker-block edits stay in [`crate::plugins`]; this
/// only manages the links.
pub fn plan_instructions_link(
    home: &Path,
    state_dir: &Path,
    replace: bool,
) -> anyhow::Result<Vec<Change>> {
    let src = instruction_source(home);
    if !src.is_file() {
        anyhow::bail!("shared source {} missing, cannot link", src.display());
    }
    let contents = fs::read(&src)?;
    let mut changes = Vec::new();
    for (path, _) in instruction_targets(home) {
        changes.extend(plan_instruction_link(
            home, state_dir, &path, &contents, replace,
        )?);
    }
    Ok(changes)
}

fn plan_instruction_link(
    home: &Path,
    state_dir: &Path,
    path: &Path,
    shared_contents: &[u8],
    replace: bool,
) -> anyhow::Result<Vec<Change>> {
    if !instruction_targets(home)
        .iter()
        .any(|(target, _)| target == path)
    {
        anyhow::bail!("{} is not a global instruction target", path.display());
    }
    let src = instruction_source(home);
    let mut changes = Vec::new();
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
        Ok(metadata) => {
            if metadata.file_type().is_symlink() && fs::read_link(path)? == src {
                return Ok(changes);
            }
            if !metadata.file_type().is_symlink() && !replace && fs::read(path)? != shared_contents
            {
                anyhow::bail!(
                    "{} is a real file with different content; remove it by hand or retry with --replace",
                    path.display()
                );
            }
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            changes.push(Change::BackupRemove {
                path: path.to_path_buf(),
                backup: backup_dest(state_dir, &name),
            });
        }
    }
    changes.push(Change::Symlink {
        link: path.to_path_buf(),
        target: src,
    });
    Ok(changes)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstructionChoice {
    UseShared,
    UseLocal,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct InstructionFile {
    link: Option<PathBuf>,
    contents: Option<Vec<u8>>,
}

fn read_instruction_file(path: &Path) -> anyhow::Result<InstructionFile> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == ErrorKind::NotFound => {
            return Ok(InstructionFile {
                link: None,
                contents: None,
            });
        }
        Err(error) => return Err(error.into()),
    };
    if !metadata.is_file() && !metadata.file_type().is_symlink() {
        anyhow::bail!("{} is not an instruction file", path.display());
    }
    let link = if metadata.file_type().is_symlink() {
        Some(fs::read_link(path)?)
    } else {
        None
    };
    let contents = match fs::read(path) {
        Ok(contents) => Some(contents),
        Err(error) if error.kind() == ErrorKind::NotFound && link.is_some() => None,
        Err(error) => return Err(error.into()),
    };
    Ok(InstructionFile { link, contents })
}

#[derive(Debug, Clone)]
pub struct InstructionResolution {
    pub source: PathBuf,
    pub target: PathBuf,
    pub choice: InstructionChoice,
    pub diff: Vec<String>,
    pub changes: Vec<Change>,
    source_before: InstructionFile,
    target_before: InstructionFile,
}

/// Plan one selected file. Previewing never changes either file or creates a backup.
pub fn plan_instruction_resolution(
    home: &Path,
    state_dir: &Path,
    target: &Path,
    choice: InstructionChoice,
) -> anyhow::Result<InstructionResolution> {
    if !instruction_targets(home)
        .iter()
        .any(|(path, _)| path == target)
    {
        anyhow::bail!("{} is not a global instruction target", target.display());
    }
    let source = instruction_source(home);
    let source_before = read_instruction_file(&source)?;
    let target_before = read_instruction_file(target)?;
    let (before, after) = match choice {
        InstructionChoice::UseShared => (
            target_before.contents.as_deref().unwrap_or_default(),
            source_before.contents.as_deref().ok_or_else(|| {
                anyhow::anyhow!("shared instructions {} missing", source.display())
            })?,
        ),
        InstructionChoice::UseLocal => (
            source_before.contents.as_deref().unwrap_or_default(),
            target_before
                .contents
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("instructions {} missing", target.display()))?,
        ),
    };
    let diff = instruction_diff(before, after)?;
    let mut changes = Vec::new();
    if choice == InstructionChoice::UseLocal && source_before.contents.as_deref() != Some(after) {
        let mut backup = None;
        if source_before.link.is_some() {
            changes.push(Change::BackupRemove {
                path: source.clone(),
                backup: backup_dest(state_dir, "AGENTS.md"),
            });
        } else if source_before.contents.is_some() {
            backup = Some(backup_dest(state_dir, "AGENTS.md"));
        }
        changes.push(Change::WriteFile {
            path: source.clone(),
            contents: after.to_vec(),
            old: source_before.contents.clone(),
            backup,
        });
    }
    changes.extend(plan_instruction_link(home, state_dir, target, after, true)?);
    Ok(InstructionResolution {
        source,
        target: target.to_path_buf(),
        choice,
        diff,
        changes,
        source_before,
        target_before,
    })
}

/// Reject edits made after preview instead of silently replacing newly edited rules.
pub fn apply_instruction_resolution(
    home: &Path,
    resolution: &InstructionResolution,
) -> anyhow::Result<()> {
    if instruction_source(home) != resolution.source
        || !instruction_targets(home)
            .iter()
            .any(|(path, _)| path == &resolution.target)
    {
        anyhow::bail!("instruction preview belongs to another home");
    }
    if read_instruction_file(&resolution.source)? != resolution.source_before
        || read_instruction_file(&resolution.target)? != resolution.target_before
    {
        anyhow::bail!("instruction files changed after preview; compare them again");
    }
    crate::apply_changes(&resolution.changes)
}

// One ordered hunk preserves every change, including repeated or reordered lines.
fn instruction_diff(before: &[u8], after: &[u8]) -> anyhow::Result<Vec<String>> {
    let old: Vec<_> = std::str::from_utf8(before)?.split_inclusive('\n').collect();
    let new: Vec<_> = std::str::from_utf8(after)?.split_inclusive('\n').collect();
    let prefix = old
        .iter()
        .zip(&new)
        .take_while(|(left, right)| left == right)
        .count();
    let suffix = old[prefix..]
        .iter()
        .rev()
        .zip(new[prefix..].iter().rev())
        .take_while(|(left, right)| left == right)
        .count();
    if before == after {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    let mut append = |marker: char, line: &str| {
        out.push(format!(
            "{marker}{}",
            line.strip_suffix('\n').unwrap_or(line)
        ));
        if !line.ends_with('\n') {
            out.push("\\ No newline at end of file".into());
        }
    };
    for line in &old[prefix.saturating_sub(3)..prefix] {
        append(' ', line);
    }
    for line in &old[prefix..old.len() - suffix] {
        append('-', line);
    }
    for line in &new[prefix..new.len() - suffix] {
        append('+', line);
    }
    for line in &old[old.len() - suffix..old.len() - suffix + suffix.min(3)] {
        append(' ', line);
    }
    Ok(out)
}

// ---- MCP -----------------------------------------------------------------

/// Canonical MCP list: the primary Claude's `mcpServers` (key names only are
/// never enough here; values are needed for sync but redacted in all output).
pub fn canonical_mcp_servers(home: &Path) -> anyhow::Result<Map<String, Value>> {
    let path = home.join(".claude.json");
    let bytes = fs::read(&path)
        .map_err(|_| anyhow::anyhow!("primary {} missing, cannot sync MCP", path.display()))?;
    let doc: Value = serde_json::from_slice(&bytes)
        .map_err(|e| anyhow::anyhow!("cannot parse {}: {e}", path.display()))?;
    match doc.get("mcpServers") {
        None => anyhow::bail!("primary {} has no mcpServers", path.display()),
        Some(Value::Object(servers)) => Ok(servers.clone()),
        Some(_) => anyhow::bail!("primary {} mcpServers is not an object", path.display()),
    }
}

/// Codex MCP config (`[mcp_servers.*]`), or `$AGENTDECK_CODEX_CONFIG` in tests.
pub fn codex_config(home: &Path) -> PathBuf {
    std::env::var_os("AGENTDECK_CODEX_CONFIG")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".codex/config.toml"))
}

/// Standalone Antigravity MCP config (`~/.gemini/config/mcp_config.json`).
pub fn agy_mcp_config(home: &Path) -> PathBuf {
    home.join(".gemini/config/mcp_config.json")
}

/// Existing OpenCode config file (`opencode.jsonc` preferred over `opencode.json`).
pub fn opencode_config(home: &Path) -> Option<PathBuf> {
    let dir = home.join(".config/opencode");
    ["opencode.jsonc", "opencode.json"]
        .iter()
        .map(|f| dir.join(f))
        .find(|p| p.is_file())
}

/// Extra directories the background sync watcher should observe for MCP edits
/// (standalone Antigravity and T3 Antigravity profile config dirs).
pub fn mcp_watch_dirs(home: &Path, t3_root: Option<&Path>) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let agy_dir = home.join(".gemini/config");
    if agy_dir.is_dir() {
        dirs.push(agy_dir);
    }
    if let Some(root) = t3_root
        && let Ok(configs) = crate::t3::antigravity_mcp_configs(root)
    {
        for (_, path) in configs {
            if let Some(parent) = path.parent().filter(|p| p.is_dir()) {
                dirs.push(parent.to_path_buf());
            }
        }
    }
    dirs
}

pub struct McpTargetStatus {
    pub name: String,
    pub detail: String,
}

fn is_allowed_cross_harness_tool_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_' || ch == '-'
}

/// Cross-harness MCP tool-name rule: Antigravity drops tools containing any
/// character outside `[A-Za-z0-9_-]` (for example literal `.` in upstream names
/// like `blockfield-cp__settings.read`).
pub fn is_valid_cross_harness_tool_name(name: &str) -> bool {
    !name.is_empty() && name.chars().all(is_allowed_cross_harness_tool_char)
}

/// An MCP server whose cached Antigravity tool schemas include tool names that
/// Antigravity refuses to enable, creating a tool-availability gap vs harnesses
/// that sanitize names client-side (e.g. Codex).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpToolParityIssue {
    pub server: String,
    pub invalid_tools: Vec<String>,
    pub disallowed_chars: Vec<char>,
    pub schema_dir: PathBuf,
}

impl McpToolParityIssue {
    pub fn describe(&self) -> String {
        let chars: String = self.disallowed_chars.iter().copied().collect();
        let shown: Vec<&str> = self
            .invalid_tools
            .iter()
            .take(3)
            .map(String::as_str)
            .collect();
        let more = if self.invalid_tools.len() > shown.len() {
            ", ..."
        } else {
            ""
        };
        format!(
            "MCP tool parity (agy): {} exposes {} tool(s) with disallowed chars [{}] (e.g. {}{}) — Antigravity drops tools outside [A-Za-z0-9_-]",
            self.server,
            self.invalid_tools.len(),
            chars,
            shown.join(", "),
            more
        )
    }
}

fn latest_schema_mtime(dir: &Path) -> Option<std::time::SystemTime> {
    let Ok(rd) = fs::read_dir(dir) else {
        return None;
    };
    let mut best: Option<std::time::SystemTime> = None;
    for entry in rd.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        if let Some(m) = entry.metadata().ok().and_then(|m| m.modified().ok()) {
            best = Some(best.map_or(m, |cur| cur.max(m)));
        }
    }
    best
}

/// Inspect Antigravity's on-disk MCP tool schemas
/// (`<profile>/antigravity-acp/mcp/<server>/*.json`) for canonical servers
/// configured for Antigravity, reporting any server whose most recently
/// refreshed profile exposes tool names outside `[A-Za-z0-9_-]`.
pub fn antigravity_mcp_tool_parity(
    t3_root: &Path,
    canonical: &Map<String, Value>,
) -> Vec<McpToolParityIssue> {
    let agy_root = t3_root.join("userdata/providers/antigravity");
    let Ok(rd) = fs::read_dir(&agy_root) else {
        return Vec::new();
    };
    let mut profiles: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    profiles.sort();
    if profiles.is_empty() {
        return Vec::new();
    }
    let mut servers: Vec<&String> = canonical.keys().collect();
    servers.sort();
    let mut issues = Vec::new();
    for server in servers {
        if antigravity_mcp_spec(&canonical[server]).is_none() {
            continue;
        }
        // Pick the most recently refreshed profile with JSON schemas for this
        // server so idle profiles with stale pre-fix schemas do not cause false
        // positives, while an empty newer dir cannot mask an active issue.
        let best_dir = profiles
            .iter()
            .map(|p| p.join("antigravity-acp/mcp").join(server))
            .filter_map(|d| latest_schema_mtime(&d).map(|m| (m, d)))
            .max_by(|(ma, da), (mb, db)| ma.cmp(mb).then_with(|| da.cmp(db)))
            .map(|(_, d)| d);
        let Some(schema_dir) = best_dir else {
            continue;
        };
        let Ok(files) = fs::read_dir(&schema_dir) else {
            continue;
        };
        let mut invalid_tools = BTreeSet::new();
        let mut disallowed_chars = BTreeSet::new();
        for entry in files.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let Ok(bytes) = fs::read(&path) else {
                continue;
            };
            let Ok(doc) = serde_json::from_slice::<Value>(&bytes) else {
                continue;
            };
            let Some(name) = doc.get("name").and_then(Value::as_str) else {
                continue;
            };
            if !is_valid_cross_harness_tool_name(name) {
                for ch in name.chars() {
                    if !is_allowed_cross_harness_tool_char(ch) {
                        disallowed_chars.insert(ch);
                    }
                }
                invalid_tools.insert(name.to_string());
            }
        }
        if !invalid_tools.is_empty() {
            issues.push(McpToolParityIssue {
                server: server.clone(),
                invalid_tools: invalid_tools.into_iter().collect(),
                disallowed_chars: disallowed_chars.into_iter().collect(),
                schema_dir,
            });
        }
    }
    issues
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct McpTargetDiff {
    pub missing: Vec<String>,
    pub differ: Vec<String>,
    pub extra: Vec<String>,
}

impl McpTargetDiff {
    pub(crate) fn status_detail(&self) -> String {
        if self.missing.is_empty() && self.differ.is_empty() && self.extra.is_empty() {
            return "in sync".to_string();
        }
        let mut parts = Vec::new();
        if !self.missing.is_empty() {
            parts.push(format!("missing {}", self.missing.join(",")));
        }
        if !self.differ.is_empty() {
            parts.push(format!("differ {}", self.differ.join(",")));
        }
        if !self.extra.is_empty() {
            parts.push(format!(
                "extra {} (needs --prune to remove)",
                self.extra.join(",")
            ));
        }
        parts.join("; ")
    }
}

/// Read-only MCP overview: redacted canonical list plus per-target state
/// across Claude secondaries, Codex, OpenCode, standalone agy, and T3
/// Antigravity profiles.
pub fn mcp_status(
    home: &Path,
    paths: &Paths,
    secondaries: &[PathBuf],
) -> (Value, Vec<McpTargetStatus>) {
    let canonical = canonical_mcp_servers(home).unwrap_or_default();
    let redacted = crate::claude::redact_mcp_servers(&Value::Object(canonical.clone()));
    let mut targets = Vec::new();
    for secondary in secondaries {
        let path = secondary.join(".claude.json");
        let detail = match fs::read(&path) {
            Err(_) => "secondary .claude.json missing".to_string(),
            Ok(bytes) => {
                let current: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
                let current = current.get("mcpServers").cloned().unwrap_or(Value::Null);
                let want = Value::Object(canonical.clone());
                if current == want {
                    "in sync".to_string()
                } else {
                    "differs".to_string()
                }
            }
        };
        targets.push(McpTargetStatus {
            name: format!("claude:{}", secondary.display()),
            detail,
        });
    }
    let config = codex_config(home);
    targets.push(McpTargetStatus {
        name: format!("codex:{}", config.display()),
        detail: codex_mcp_diff(&config, &canonical)
            .map(|d| d.status_detail())
            .unwrap_or_else(|e| e),
    });
    let _ = paths;
    match opencode_config(home) {
        Some(path) => targets.push(McpTargetStatus {
            name: format!("opencode:{}", path.display()),
            detail: opencode_mcp_diff(&path, &canonical)
                .map(|d| d.status_detail())
                .unwrap_or_else(|e| e),
        }),
        None => targets.push(McpTargetStatus {
            name: "opencode".to_string(),
            detail: "config missing".to_string(),
        }),
    }
    let agy_path = agy_mcp_config(home);
    if agy_path.parent().is_some_and(Path::is_dir) {
        targets.push(McpTargetStatus {
            name: format!("agy:{}", agy_path.display()),
            detail: antigravity_mcp_diff(&agy_path, &canonical)
                .map(|d| d.status_detail())
                .unwrap_or_else(|e| e),
        });
    } else {
        targets.push(McpTargetStatus {
            name: "agy".to_string(),
            detail: "config dir missing".to_string(),
        });
    }
    match crate::t3::antigravity_mcp_configs(&crate::t3::t3_root_for_home(home)) {
        Ok(configs) => targets.extend(configs.into_iter().map(|(name, path)| {
            McpTargetStatus {
                name,
                detail: antigravity_mcp_diff(&path, &canonical)
                    .map(|d| d.status_detail())
                    .unwrap_or_else(|e| e),
            }
        })),
        Err(error) => targets.push(McpTargetStatus {
            name: "T3 Antigravity".into(),
            detail: error.to_string(),
        }),
    }
    (redacted, targets)
}

fn non_empty_str<'a>(spec: &'a Value, key: &str) -> Option<&'a str> {
    spec.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
}

fn string_vec(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

fn string_map(value: Option<&Value>) -> Map<String, Value> {
    let mut out = Map::new();
    let Some(obj) = value.and_then(Value::as_object) else {
        return out;
    };
    let mut keys: Vec<&String> = obj.keys().collect();
    keys.sort();
    for key in keys {
        let v = match &obj[key] {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        out.insert(key.clone(), Value::String(v));
    }
    out
}

fn is_legacy_sse(spec: &Value, url: &str) -> bool {
    spec.get("type").and_then(Value::as_str) == Some("sse")
        || url.trim_end_matches('/').ends_with("/sse")
}

/// Convert one canonical Claude `mcpServers` entry into Antigravity's
/// `mcp_config.json` managed fields (Streamable HTTP or Stdio; legacy SSE is
/// unsupported by Antigravity and returns `None`).
pub(crate) fn antigravity_mcp_spec(spec: &Value) -> Option<Value> {
    let ty = spec.get("type").and_then(Value::as_str);
    if let Some(url) = non_empty_str(spec, "url") {
        if !matches!(ty, None | Some("http" | "streamable-http")) || is_legacy_sse(spec, url) {
            return None;
        }
        let mut out = Map::new();
        out.insert("url".into(), Value::String(url.to_string()));
        let headers = string_map(spec.get("headers"));
        if !headers.is_empty() {
            out.insert("headers".into(), Value::Object(headers));
        }
        return Some(Value::Object(out));
    }
    if let Some(cmd) = non_empty_str(spec, "command") {
        if !matches!(ty, None | Some("stdio")) {
            return None;
        }
        let mut out = Map::new();
        out.insert("command".into(), Value::String(cmd.to_string()));
        let args = string_vec(spec.get("args"));
        if !args.is_empty() {
            out.insert(
                "args".into(),
                Value::Array(args.into_iter().map(Value::String).collect()),
            );
        }
        let env = string_map(spec.get("env"));
        if !env.is_empty() {
            out.insert("env".into(), Value::Object(env));
        }
        if let Some(cwd) = non_empty_str(spec, "cwd") {
            out.insert("cwd".into(), Value::String(cwd.to_string()));
        }
        return Some(Value::Object(out));
    }
    None
}

fn antigravity_entry_matches(have_val: &Value, want_val: &Value) -> bool {
    let (Some(have), Some(want)) = (have_val.as_object(), want_val.as_object()) else {
        return false;
    };
    if have.contains_key("serverUrl") || have.contains_key("type") {
        return false;
    }
    if want.contains_key("url") {
        have.get("url") == want.get("url")
            && string_map(have.get("headers")) == string_map(want.get("headers"))
            && !have.contains_key("command")
            && !have.contains_key("args")
            && !have.contains_key("env")
            && !have.contains_key("cwd")
    } else {
        have.get("command") == want.get("command")
            && string_vec(have.get("args")) == string_vec(want.get("args"))
            && string_map(have.get("env")) == string_map(want.get("env"))
            && non_empty_str(have_val, "cwd") == non_empty_str(want_val, "cwd")
            && !have.contains_key("url")
            && !have.contains_key("headers")
    }
}

/// Merge managed Antigravity fields onto an existing entry while keeping
/// unmanaged Antigravity-only keys (e.g. `disabled`, `variables`).
fn merge_antigravity_entry(existing: Option<&Value>, want: &Value) -> Value {
    let mut out = existing
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    for key in [
        "type",
        "command",
        "args",
        "env",
        "cwd",
        "url",
        "serverUrl",
        "headers",
    ] {
        out.shift_remove(key);
    }
    if let Some(want_obj) = want.as_object() {
        for (k, v) in want_obj {
            out.insert(k.clone(), v.clone());
        }
    }
    Value::Object(out)
}

pub(crate) fn antigravity_mcp_diff(
    path: &Path,
    canonical: &Map<String, Value>,
) -> Result<McpTargetDiff, String> {
    let (_, config) = crate::agy::read_mcp_config(path).map_err(|e| e.to_string())?;
    let servers = config.get("mcpServers").and_then(Value::as_object);
    let mut diff = McpTargetDiff::default();
    let mut names: Vec<&String> = canonical.keys().collect();
    names.sort();
    for name in names {
        let Some(want) = antigravity_mcp_spec(&canonical[name]) else {
            continue;
        };
        match servers.and_then(|m| m.get(name)) {
            None => diff.missing.push(name.clone()),
            Some(have) if !antigravity_entry_matches(have, &want) => diff.differ.push(name.clone()),
            Some(_) => {}
        }
    }
    if let Some(servers) = servers {
        let mut extras: Vec<String> = servers
            .keys()
            .filter(|k| !canonical.contains_key(*k))
            .cloned()
            .collect();
        extras.sort();
        diff.extra = extras;
    }
    Ok(diff)
}

fn plan_antigravity_mcp(
    label: &str,
    path: &Path,
    canonical: &Map<String, Value>,
    state_dir: &Path,
    prune: bool,
    additive_only: bool,
) -> anyhow::Result<(Option<Change>, Vec<String>)> {
    let (old, mut config) = crate::agy::read_mcp_config(path)?;
    let root = config
        .as_object_mut()
        .ok_or_else(|| anyhow::anyhow!("invalid MCP config {}", path.display()))?;
    let servers = root
        .entry("mcpServers")
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .ok_or_else(|| anyhow::anyhow!("invalid MCP config {}", path.display()))?;
    let mut skipped = Vec::new();
    let mut changed = false;
    let mut names: Vec<&String> = canonical.keys().collect();
    names.sort();
    for name in names {
        let Some(want) = antigravity_mcp_spec(&canonical[name]) else {
            skipped.push(name.clone());
            continue;
        };
        match servers.get(name) {
            None => {
                servers.insert(name.clone(), want);
                changed = true;
            }
            Some(existing) if !additive_only && !antigravity_entry_matches(existing, &want) => {
                let merged = merge_antigravity_entry(Some(existing), &want);
                servers.insert(name.clone(), merged);
                changed = true;
            }
            Some(_) => {}
        }
    }
    if prune && !additive_only {
        let extras: Vec<String> = servers
            .keys()
            .filter(|k| !canonical.contains_key(*k))
            .cloned()
            .collect();
        for extra in extras {
            servers.shift_remove(&extra);
            changed = true;
        }
    }
    if !changed {
        return Ok((None, skipped));
    }
    Ok((
        Some(Change::WriteFile {
            backup: old
                .is_some()
                .then(|| backup_dest(state_dir, &format!("{label}-mcp_config.json"))),
            path: path.to_path_buf(),
            contents: (serde_json::to_string_pretty(&config)? + "\n").into_bytes(),
            old,
        }),
        skipped,
    ))
}

/// Convert one canonical Claude `mcpServers` entry into OpenCode's `mcp`
/// managed fields (`type: "remote"` or `type: "local"`).
fn opencode_mcp_spec(spec: &Value) -> Option<Value> {
    let ty = spec.get("type").and_then(Value::as_str);
    if let Some(url) = non_empty_str(spec, "url") {
        if !matches!(ty, None | Some("http" | "streamable-http")) || is_legacy_sse(spec, url) {
            return None;
        }
        let mut out = Map::new();
        out.insert("type".into(), Value::String("remote".into()));
        out.insert("url".into(), Value::String(url.to_string()));
        let headers = string_map(spec.get("headers"));
        if !headers.is_empty() {
            out.insert("headers".into(), Value::Object(headers));
        }
        return Some(Value::Object(out));
    }
    if let Some(cmd) = non_empty_str(spec, "command") {
        if !matches!(ty, None | Some("stdio")) {
            return None;
        }
        let mut argv = vec![Value::String(cmd.to_string())];
        argv.extend(string_vec(spec.get("args")).into_iter().map(Value::String));
        let mut out = Map::new();
        out.insert("type".into(), Value::String("local".into()));
        out.insert("command".into(), Value::Array(argv));
        let env = string_map(spec.get("env"));
        if !env.is_empty() {
            out.insert("environment".into(), Value::Object(env));
        }
        return Some(Value::Object(out));
    }
    None
}

fn opencode_entry_matches(have: &Value, want: &Value) -> bool {
    let (Some(have), Some(want)) = (have.as_object(), want.as_object()) else {
        return false;
    };
    if have.get("type") != want.get("type") {
        return false;
    }
    if want.get("type").and_then(Value::as_str) == Some("remote") {
        have.get("url") == want.get("url")
            && string_map(have.get("headers")) == string_map(want.get("headers"))
            && !have.contains_key("command")
            && !have.contains_key("environment")
    } else {
        string_vec(have.get("command")) == string_vec(want.get("command"))
            && string_map(have.get("environment")) == string_map(want.get("environment"))
            && !have.contains_key("url")
            && !have.contains_key("headers")
    }
}

/// Merge managed OpenCode fields onto an existing entry, preserving unmanaged
/// keys such as `enabled`, `timeout`, and `oauth`.
fn merge_opencode_entry(existing: Option<&Value>, want: &Value) -> Value {
    let mut out = existing
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    for key in ["type", "command", "environment", "url", "headers"] {
        out.shift_remove(key);
    }
    if let Some(want_obj) = want.as_object() {
        for (k, v) in want_obj {
            out.insert(k.clone(), v.clone());
        }
    }
    out.entry("enabled").or_insert(Value::Bool(true));
    Value::Object(out)
}

fn read_opencode_jsonc(path: &Path) -> anyhow::Result<(Vec<u8>, String, String, Value)> {
    let bytes = fs::read(path).with_context(|| format!("cannot read {}", path.display()))?;
    let text = std::str::from_utf8(&bytes)
        .map_err(|_| anyhow::anyhow!("{} is not valid UTF-8", path.display()))?
        .to_string();
    let clean = crate::manage::blank_comments(&text);
    let doc: Value =
        serde_json::from_str(&clean).with_context(|| format!("cannot parse {}", path.display()))?;
    anyhow::ensure!(
        doc.is_object() && doc.get("mcp").is_none_or(Value::is_object),
        "{} and its mcp section must be objects",
        path.display()
    );
    Ok((bytes, text, clean, doc))
}

pub(crate) fn opencode_mcp_diff(
    path: &Path,
    canonical: &Map<String, Value>,
) -> Result<McpTargetDiff, String> {
    let (_, _, _, doc) = read_opencode_jsonc(path).map_err(|e| format!("{e:#}"))?;
    let servers = doc.get("mcp").and_then(Value::as_object);
    let mut diff = McpTargetDiff::default();
    let mut names: Vec<&String> = canonical.keys().collect();
    names.sort();
    for name in names {
        let Some(want) = opencode_mcp_spec(&canonical[name]) else {
            continue;
        };
        match servers.and_then(|m| m.get(name)) {
            None => diff.missing.push(name.clone()),
            Some(have) if !opencode_entry_matches(have, &want) => diff.differ.push(name.clone()),
            Some(_) => {}
        }
    }
    if let Some(servers) = servers {
        let mut extras: Vec<String> = servers
            .keys()
            .filter(|k| !canonical.contains_key(*k))
            .cloned()
            .collect();
        extras.sort();
        diff.extra = extras;
    }
    Ok(diff)
}

/// Byte span `(open_brace, close_brace)` and line indentation of a top-level
/// `"<key>": { ... }` object in comment-blanked JSON.
fn top_level_object_span(clean: &str, key: &str) -> Option<(usize, usize, String)> {
    let b = clean.as_bytes();
    let (mut depth, mut i) = (0usize, 0);
    while i < b.len() {
        match b[i] {
            b'"' => {
                let start = i;
                i += 1;
                while i < b.len() && b[i] != b'"' {
                    i += if b[i] == b'\\' { 2 } else { 1 };
                }
                if depth == 1
                    && i < b.len()
                    && serde_json::from_str::<String>(&clean[start..=i]).is_ok_and(|k| k == key)
                {
                    let rest = &clean[i + 1..];
                    let after = rest.trim_start();
                    if let Some(val) = after.strip_prefix(':') {
                        let val = val.trim_start();
                        if val.starts_with('{') {
                            let open = clean.len() - val.len();
                            let line_start = clean[..start].rfind('\n').map_or(0, |p| p + 1);
                            let indent: String = clean[line_start..start]
                                .chars()
                                .take_while(|c| c.is_whitespace())
                                .collect();
                            let mut j = open + 1;
                            let mut obj_depth = 1usize;
                            while j < b.len() && obj_depth > 0 {
                                match b[j] {
                                    b'"' => {
                                        j += 1;
                                        while j < b.len() && b[j] != b'"' {
                                            j += if b[j] == b'\\' { 2 } else { 1 };
                                        }
                                    }
                                    b'{' => obj_depth += 1,
                                    b'}' => obj_depth -= 1,
                                    _ => {}
                                }
                                if obj_depth == 0 {
                                    return Some((open, j, indent));
                                }
                                j += 1;
                            }
                            return None;
                        }
                    }
                }
            }
            b'{' | b'[' => depth += 1,
            b'}' | b']' => depth = depth.saturating_sub(1),
            _ => {}
        }
        i += 1;
    }
    None
}

fn indent_json_block(pretty: &str, indent: &str) -> String {
    pretty
        .lines()
        .enumerate()
        .map(|(idx, line)| {
            if idx == 0 {
                line.to_string()
            } else {
                format!("{indent}{line}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Replace the top-level `"mcp"` object in OpenCode JSONC text without touching
/// comments outside `"mcp"`. Fails if `"mcp"` itself contains comments or if
/// the resulting text fails JSONC re-parse.
pub(crate) fn replace_opencode_mcp_block(
    path: &Path,
    text: &str,
    clean: &str,
    mcp: &Map<String, Value>,
) -> anyhow::Result<Option<String>> {
    let Some((open, close, indent)) = top_level_object_span(clean, "mcp") else {
        return Ok(None);
    };
    if text[open..=close] != clean[open..=close] {
        anyhow::bail!(
            "{} mcp section contains comments; edit by hand",
            path.display()
        );
    }
    let block = indent_json_block(
        &serde_json::to_string_pretty(&Value::Object(mcp.clone()))?,
        &indent,
    );
    let new_text = format!("{}{}{}", &text[..open], block, &text[close + 1..]);
    serde_json::from_str::<Value>(&crate::manage::blank_comments(&new_text))
        .with_context(|| format!("refusing to write invalid JSONC to {}", path.display()))?;
    Ok(Some(new_text))
}

fn plan_opencode_mcp(
    path: &Path,
    canonical: &Map<String, Value>,
    state_dir: &Path,
    prune: bool,
    additive_only: bool,
) -> anyhow::Result<(Option<Change>, Vec<String>)> {
    let (old, text, clean, mut doc) = read_opencode_jsonc(path)?;
    let mut mcp = doc
        .get("mcp")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut skipped = Vec::new();
    let mut changed = false;
    let mut names: Vec<&String> = canonical.keys().collect();
    names.sort();
    for name in names {
        let Some(want) = opencode_mcp_spec(&canonical[name]) else {
            skipped.push(name.clone());
            continue;
        };
        match mcp.get(name) {
            None => {
                mcp.insert(name.clone(), merge_opencode_entry(None, &want));
                changed = true;
            }
            Some(existing) if !additive_only && !opencode_entry_matches(existing, &want) => {
                let merged = merge_opencode_entry(Some(existing), &want);
                mcp.insert(name.clone(), merged);
                changed = true;
            }
            Some(_) => {}
        }
    }
    if prune && !additive_only {
        let extras: Vec<String> = mcp
            .keys()
            .filter(|k| !canonical.contains_key(*k))
            .cloned()
            .collect();
        for extra in extras {
            mcp.shift_remove(&extra);
            changed = true;
        }
    }
    if !changed {
        return Ok((None, skipped));
    }
    let new_text = if let Some(replaced) = replace_opencode_mcp_block(path, &text, &clean, &mcp)? {
        replaced
    } else if text == clean {
        doc.as_object_mut()
            .unwrap()
            .insert("mcp".into(), Value::Object(mcp));
        serde_json::to_string_pretty(&doc)? + "\n"
    } else {
        let Some(root_open) = clean.find('{') else {
            anyhow::bail!("{} has no root object", path.display());
        };
        let empty = doc.as_object().is_some_and(Map::is_empty);
        let block = indent_json_block(&serde_json::to_string_pretty(&Value::Object(mcp))?, "  ");
        let comma = if empty { "" } else { "," };
        format!(
            "{}\n  \"mcp\": {block}{comma}{}",
            &text[..=root_open],
            &text[root_open + 1..]
        )
    };
    serde_json::from_str::<Value>(&crate::manage::blank_comments(&new_text))
        .with_context(|| format!("refusing to write invalid JSONC to {}", path.display()))?;
    let label = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "opencode.json".into());
    Ok((
        Some(Change::WriteFile {
            backup: Some(backup_dest(state_dir, &label)),
            path: path.to_path_buf(),
            contents: new_text.into_bytes(),
            old: Some(old),
        }),
        skipped,
    ))
}

pub(crate) fn codex_mcp_diff(
    config: &Path,
    canonical: &Map<String, Value>,
) -> Result<McpTargetDiff, String> {
    let bytes = fs::read(config).map_err(|_| "config.toml missing".to_string())?;
    let text = std::str::from_utf8(&bytes).map_err(|_| "config.toml is not UTF-8".to_string())?;
    let doc = text
        .parse::<toml_edit::DocumentMut>()
        .map_err(|_| "config.toml does not parse".to_string())?;
    let mut diff = McpTargetDiff::default();
    let servers = doc
        .get("mcp_servers")
        .and_then(|i| i.as_table_like())
        .map(|t| {
            t.iter()
                .map(|(k, _)| k.to_string())
                .collect::<BTreeSet<String>>()
        })
        .unwrap_or_default();
    let mut names: Vec<&String> = canonical.keys().collect();
    names.sort();
    for name in names {
        if !codex_spec_supported(&canonical[name]) {
            continue;
        }
        if !servers.contains(name) {
            diff.missing.push(name.clone());
        } else if !codex_entry_matches(&doc, name, &canonical[name]) {
            diff.differ.push(name.clone());
        }
    }
    for name in &servers {
        if !canonical.contains_key(name) {
            diff.extra.push(name.clone());
        }
    }
    Ok(diff)
}

fn codex_spec_supported(spec: &Value) -> bool {
    non_empty_str(spec, "url").is_some() || non_empty_str(spec, "command").is_some()
}

fn toml_string_map_matches(item: Option<&toml_edit::Item>, want_value: Option<&Value>) -> bool {
    let want = string_map(want_value);
    let table = item.and_then(|i| i.as_table_like());
    match (want.is_empty(), table) {
        (true, None) => true,
        (true, Some(_)) => false,
        (false, None) => false,
        (false, Some(t)) => {
            let have: BTreeSet<String> = t.iter().map(|(k, _)| k.to_string()).collect();
            let want_keys: BTreeSet<String> = want.keys().cloned().collect();
            if have != want_keys {
                return false;
            }
            want.iter()
                .all(|(k, v)| t.get(k).and_then(|i| i.as_str()) == v.as_str())
        }
    }
}

fn codex_entry_matches(doc: &toml_edit::DocumentMut, name: &str, spec: &Value) -> bool {
    let Some(entry) = doc
        .get("mcp_servers")
        .and_then(|t| t.get(name))
        .and_then(|i| i.as_table_like())
    else {
        return false;
    };
    if let Some(url) = non_empty_str(spec, "url") {
        return entry.get("url").and_then(|i| i.as_str()) == Some(url)
            && toml_string_map_matches(entry.get("http_headers"), spec.get("headers"));
    }
    let Some(cmd) = non_empty_str(spec, "command") else {
        return false;
    };
    if entry.get("command").and_then(|i| i.as_str()) != Some(cmd) {
        return false;
    }
    let want_args = string_vec(spec.get("args"));
    let have_args: Vec<String> = entry
        .get("args")
        .and_then(|i| i.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    if want_args != have_args {
        return false;
    }
    // Env lives in a sibling `[mcp_servers.<name>.env]` table.
    toml_string_map_matches(entry.get("env"), spec.get("env"))
}

/// Non-primary Claude instance homes: the MCP sync targets.
pub fn claude_secondaries(paths: &Paths, home: &Path) -> anyhow::Result<Vec<PathBuf>> {
    let reg = crate::Registry::load(paths)?;
    let primary = home.join(".claude");
    Ok(reg
        .instances
        .iter()
        .filter(|i| i.harness == crate::Harness::Claude)
        .map(|i| crate::sync::expand_tilde(&i.home, home))
        .filter(|dir| *dir != primary)
        .collect())
}

/// One MCP change as redacted text (server values never reach output).
pub fn describe_mcp_change(change: &Change) -> String {
    let Change::WriteFile {
        path,
        contents,
        old,
        backup,
    } = change
    else {
        return change.describe();
    };
    if path.file_name().is_some_and(|n| n == ".claude.json") {
        return crate::claude::describe_change(change);
    }
    if path.file_name().is_some_and(|n| n == "config.toml") {
        let suffix = match backup {
            Some(dest) => format!(" (backup {})", dest.display()),
            None => String::new(),
        };
        return format!(
            "{}{suffix}",
            describe_codex_change(path, old.as_deref(), contents)
        );
    }
    change.describe()
}

/// Planned MCP sync plus server/target names skipped for an unknown shape or
/// malformed target config.
#[allow(clippy::type_complexity)]
pub fn plan_mcp_sync(
    home: &Path,
    state_dir: &Path,
    secondaries: &[PathBuf],
    prune: bool,
) -> anyhow::Result<(Vec<Change>, Vec<String>)> {
    let t3_root = crate::t3::t3_root_for_home(home);
    plan_mcp_sync_with_t3(home, state_dir, secondaries, Some(&t3_root), prune)
}

/// Like [`plan_mcp_sync`], with an explicit T3 root (e.g. GUI Drift `Ctx`).
#[allow(clippy::type_complexity)]
pub fn plan_mcp_sync_with_t3(
    home: &Path,
    state_dir: &Path,
    secondaries: &[PathBuf],
    t3_root: Option<&Path>,
    prune: bool,
) -> anyhow::Result<(Vec<Change>, Vec<String>)> {
    let primary_json = home.join(".claude.json");
    let canonical = canonical_mcp_servers(home)?;
    let mut changes = Vec::new();
    for secondary in secondaries {
        if let Some(c) = crate::claude::plan_mcp_merge(&primary_json, secondary, state_dir)? {
            changes.push(c);
        }
    }
    let (codex_change, mut skipped) =
        plan_codex_mcp(&codex_config(home), &canonical, state_dir, prune, false)?;
    changes.extend(codex_change);
    if let Some(path) = opencode_config(home) {
        match plan_opencode_mcp(&path, &canonical, state_dir, prune, false) {
            Ok((change, more_skipped)) => {
                changes.extend(change);
                skipped.extend(more_skipped);
            }
            Err(e) => skipped.push(format!("OpenCode ({e:#})")),
        }
    }
    let agy_path = agy_mcp_config(home);
    if agy_path.parent().is_some_and(Path::is_dir) {
        match plan_antigravity_mcp("agy", &agy_path, &canonical, state_dir, prune, false) {
            Ok((change, more_skipped)) => {
                changes.extend(change);
                skipped.extend(more_skipped);
            }
            Err(e) => skipped.push(format!("{e:#}")),
        }
    }
    if let Some(root) = t3_root {
        // A broken T3 settings file or profile config is skipped, never
        // blocking the Claude/Codex/OpenCode sync planned above.
        let configs = crate::t3::antigravity_mcp_configs(root).unwrap_or_else(|e| {
            skipped.push(format!("T3 Antigravity ({e:#})"));
            Vec::new()
        });
        for (id, path) in configs {
            match plan_antigravity_mcp(&id, &path, &canonical, state_dir, prune, false) {
                Ok((change, more_skipped)) => {
                    changes.extend(change);
                    skipped.extend(more_skipped);
                }
                Err(e) => skipped.push(format!("{e:#}")),
            }
        }
    }
    let mut seen = BTreeSet::new();
    skipped.retain(|item| seen.insert(item.clone()));
    Ok((changes, skipped))
}

/// Additive-only MCP sync for background `sync::apply_additive`: adds missing
/// canonical servers to Codex, OpenCode, standalone Antigravity, and T3
/// Antigravity profiles. Never overwrites differing servers or removes extras.
pub(crate) fn plan_additive_mcp_sync(
    home: &Path,
    state_dir: &Path,
    t3_root: Option<&Path>,
) -> anyhow::Result<Vec<Change>> {
    let Ok(canonical) = canonical_mcp_servers(home) else {
        return Ok(Vec::new());
    };
    if canonical.is_empty() {
        return Ok(Vec::new());
    }
    let mut changes = Vec::new();
    if let Ok((change, _)) = plan_codex_mcp(&codex_config(home), &canonical, state_dir, false, true)
    {
        changes.extend(change);
    }
    if let Some(path) = opencode_config(home)
        && let Ok((change, _)) = plan_opencode_mcp(&path, &canonical, state_dir, false, true)
    {
        changes.extend(change);
    }
    let agy_path = agy_mcp_config(home);
    if agy_path.parent().is_some_and(Path::is_dir)
        && let Ok((change, _)) =
            plan_antigravity_mcp("agy", &agy_path, &canonical, state_dir, false, true)
    {
        changes.extend(change);
    }
    if let Some(root) = t3_root
        && let Ok(configs) = crate::t3::antigravity_mcp_configs(root)
    {
        for (id, path) in configs {
            if let Ok((change, _)) =
                plan_antigravity_mcp(&id, &path, &canonical, state_dir, false, true)
            {
                changes.extend(change);
            }
        }
    }
    Ok(changes)
}

/// Merge canonical servers into Codex `config.toml` with toml_edit so
/// comments and unmanaged keys survive byte-identical. Only `command`/`args`
/// (or `url`), `env`, and `http_headers` are managed; `startup_timeout_sec`,
/// `env_vars` and approval keys are kept. Removal needs `prune`.
fn plan_codex_mcp(
    config: &Path,
    canonical: &Map<String, Value>,
    state_dir: &Path,
    prune: bool,
    additive_only: bool,
) -> anyhow::Result<(Option<Change>, Vec<String>)> {
    let old_bytes = match fs::read(config) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok((None, Vec::new())),
        Err(error) => {
            return Err(error).with_context(|| format!("cannot read Codex {}", config.display()));
        }
    };
    let old_text = std::str::from_utf8(&old_bytes)
        .map_err(|_| anyhow::anyhow!("{} is not valid UTF-8", config.display()))?;
    let mut doc: toml_edit::DocumentMut = old_text
        .parse()
        .map_err(|e| anyhow::anyhow!("cannot parse {}: {e}", config.display()))?;
    if !doc.contains_key("mcp_servers") {
        doc["mcp_servers"] = toml_edit::Item::Table(toml_edit::Table::new());
    }
    if !doc["mcp_servers"].is_table() {
        anyhow::bail!("{} mcp_servers is not a table", config.display());
    }
    let mut skipped = Vec::new();
    let mut names: Vec<&String> = canonical.keys().collect();
    names.sort();
    for name in names {
        if additive_only
            && doc["mcp_servers"]
                .as_table_like()
                .is_some_and(|t| t.contains_key(name))
        {
            continue;
        }
        let spec = &canonical[name];
        if let Some(url) = non_empty_str(spec, "url") {
            let table = server_table(&mut doc, name, config)?;
            table.remove("command");
            table.remove("args");
            table.remove("env");
            table["url"] = toml_edit::value(url);
            write_toml_string_table(table, "http_headers", spec.get("headers"));
        } else if let Some(cmd) = non_empty_str(spec, "command") {
            let table = server_table(&mut doc, name, config)?;
            table.remove("url");
            table.remove("http_headers");
            table["command"] = toml_edit::value(cmd);
            let mut args = toml_edit::Array::new();
            for arg in string_vec(spec.get("args")) {
                args.push(arg);
            }
            table["args"] = toml_edit::value(args);
            write_toml_string_table(table, "env", spec.get("env"));
        } else {
            skipped.push(name.clone());
        }
    }
    if prune && !additive_only {
        let existing: Vec<String> = doc["mcp_servers"]
            .as_table_like()
            .map(|t| t.iter().map(|(k, _)| k.to_string()).collect())
            .unwrap_or_default();
        for name in existing {
            if !canonical.contains_key(&name) {
                doc["mcp_servers"]
                    .as_table_like_mut()
                    .map(|t| t.remove(&name));
            }
        }
    }
    let new_text = doc.to_string();
    if new_text == old_text {
        return Ok((None, skipped));
    }
    let backup = config
        .file_name()
        .map(|n| backup_dest(state_dir, &n.to_string_lossy()));
    Ok((
        Some(Change::WriteFile {
            path: config.to_path_buf(),
            contents: new_text.into_bytes(),
            old: Some(old_bytes),
            backup,
        }),
        skipped,
    ))
}

fn write_toml_string_table(table: &mut toml_edit::Table, key: &str, value: Option<&Value>) {
    let map = string_map(value);
    if map.is_empty() {
        table.remove(key);
        return;
    }
    let mut sub = toml_edit::Table::new();
    for (k, v) in map {
        if let Some(s) = v.as_str() {
            sub[&k] = toml_edit::value(s);
        }
    }
    table[key] = toml_edit::Item::Table(sub);
}

fn server_table<'d>(
    doc: &'d mut toml_edit::DocumentMut,
    name: &str,
    config: &Path,
) -> anyhow::Result<&'d mut toml_edit::Table> {
    if !doc["mcp_servers"]
        .as_table_like()
        .is_some_and(|t| t.contains_key(name))
    {
        doc["mcp_servers"][name] = toml_edit::Item::Table(toml_edit::Table::new());
    }
    doc["mcp_servers"][name]
        .as_table_mut()
        .ok_or_else(|| anyhow::anyhow!("{} mcp_servers.{name} is not a table", config.display()))
}

fn toml_table_header(trimmed: &str) -> Option<&str> {
    let bytes = trimmed.as_bytes();
    if bytes.first() != Some(&b'[') {
        return None;
    }
    let (mut i, mut quote) = (1, 0u8);
    while i < bytes.len() {
        match bytes[i] {
            b'\\' if quote == b'"' => i += 2,
            b'"' | b'\'' if quote == 0 => {
                quote = bytes[i];
                i += 1;
            }
            c if c == quote => {
                quote = 0;
                i += 1;
            }
            b']' if quote == 0 => return Some(trimmed[1..i].trim()),
            _ => i += 1,
        }
    }
    None
}

/// Describe a Codex config change with `env` and `http_headers` values
/// redacted (both sub-table and inline table forms; keys stay).
pub fn describe_codex_change(path: &Path, old: Option<&[u8]>, new: &[u8]) -> String {
    let mask = |bytes: &[u8]| -> String {
        let text = String::from_utf8_lossy(bytes);
        let mut out = Vec::new();
        let mut in_server_table = false;
        let mut in_secret_table = false;
        for line in text.lines() {
            let trimmed = line.trim();
            if let Some(header) = toml_table_header(trimmed) {
                in_server_table = header.starts_with("mcp_servers.");
                in_secret_table = in_server_table
                    && (header.ends_with(".env") || header.ends_with(".http_headers"));
                out.push(line.to_string());
                continue;
            }
            if in_server_table
                && let Some((key, _)) = trimmed.split_once('=')
                && matches!(key.trim(), "env" | "http_headers")
            {
                let indent: String = line.chars().take_while(|c| c.is_whitespace()).collect();
                out.push(format!("{indent}{} = \"<redacted>\"", key.trim()));
                continue;
            }
            if in_secret_table && let Some((key, _)) = trimmed.split_once('=') {
                let indent: String = line.chars().take_while(|c| c.is_whitespace()).collect();
                out.push(format!("{indent}{} = \"<redacted>\"", key.trim()));
                continue;
            }
            out.push(line.to_string());
        }
        out.join("\n")
    };
    let old_text = old.map(mask).unwrap_or_default();
    let new_text = mask(new);
    if old.is_some_and(|b| b == new) {
        return format!("write {} (unchanged)", path.display());
    }
    match old {
        None => format!("write {} (new file, {} bytes)", path.display(), new.len()),
        Some(_) => describe_diff(path, old_text.as_bytes(), new_text.as_bytes()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::changes::apply_changes;
    use std::sync::atomic::{AtomicU64, Ordering};

    static N: AtomicU64 = AtomicU64::new(0);
    const AGENTDECK_MCP: &str = r#"{"mcpServers":{"agentdeck":{"type":"stdio","command":"/bin/agentdeck","args":["mcp-server"]}}}"#;

    struct McpEnv {
        _lock: std::sync::MutexGuard<'static, ()>,
        previous: [(&'static str, Option<std::ffi::OsString>); 2],
    }

    impl Drop for McpEnv {
        fn drop(&mut self) {
            for (name, value) in &self.previous {
                unsafe {
                    match value {
                        Some(value) => std::env::set_var(name, value),
                        None => std::env::remove_var(name),
                    }
                }
            }
        }
    }

    fn pin_mcp_env() -> McpEnv {
        let _lock = crate::plugins::test_env_lock();
        let previous = ["AGENTDECK_T3_DIR", "AGENTDECK_CODEX_CONFIG"].map(|name| {
            let previous = std::env::var_os(name);
            unsafe { std::env::remove_var(name) };
            (name, previous)
        });
        McpEnv { _lock, previous }
    }

    struct Guard(PathBuf);
    impl Drop for Guard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    struct Fx {
        _g: Guard,
        home: PathBuf,
        paths: Paths,
    }

    fn fixture(tag: &str) -> Fx {
        let dir = std::env::temp_dir().join(format!(
            "agentdeck-shared-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&dir);
        let home = dir.join("home");
        fs::create_dir_all(&home).unwrap();
        let paths = Paths::new(dir.join("config"), dir.join("state"));
        Fx {
            _g: Guard(dir),
            home,
            paths,
        }
    }

    fn write_skill(dir: &Path, name: &str, body: &str) {
        fs::create_dir_all(dir.join(name)).unwrap();
        fs::write(dir.join(name).join("SKILL.md"), body).unwrap();
    }

    /// Fixture mirroring the sync-skills layout: source skills, link targets,
    /// an agy copy target, a foreign real dir and names sync-skills skips.
    fn skills_fixture() -> Fx {
        let fx = fixture("skills");
        let source = fx.home.join(".general/skills");
        write_skill(&source, "alpha", "# alpha\n");
        write_skill(&source, "beta", "# beta\n");
        fs::create_dir_all(source.join("impeccable")).unwrap();
        fs::write(source.join("impeccable/SKILL.md"), "skip\n").unwrap();
        fs::create_dir_all(source.join("synced")).unwrap();
        fs::write(source.join("synced/SKILL.md"), "skip\n").unwrap();
        std::os::unix::fs::symlink("/elsewhere", source.join("linked")).unwrap();
        fs::create_dir_all(fx.home.join(".claude")).unwrap();
        fs::create_dir_all(fx.home.join(".claude/skills")).unwrap();
        fs::create_dir_all(fx.home.join(".config/opencode/skills")).unwrap();
        fs::create_dir_all(fx.home.join(".gemini/skills")).unwrap();
        // Foreign real dir in a link target: kept, never touched.
        fs::create_dir_all(fx.home.join(".claude/skills/mine")).unwrap();
        fs::write(fx.home.join(".claude/skills/mine/SKILL.md"), "mine\n").unwrap();
        fx
    }

    fn sync(fx: &Fx) {
        let changes = plan_skills_sync(&fx.home, &fx.paths).unwrap();
        apply_changes(&changes).unwrap();
    }

    #[test]
    fn ponytail_gain_and_help_are_not_shared() {
        let fx = skills_fixture();
        let plugin = fx.home.join(".claude/plugins/marketplaces/ponytail/skills");
        for name in ["ponytail", "ponytail-gain", "ponytail-help"] {
            write_skill(&plugin, name, "# p\n");
        }
        sync(&fx);
        let opencode = fx.home.join(".config/opencode/skills");
        assert!(fs::read_link(opencode.join("ponytail")).is_ok());
        assert!(fs::symlink_metadata(opencode.join("ponytail-gain")).is_err());
        assert!(fs::symlink_metadata(opencode.join("ponytail-help")).is_err());
    }

    #[test]
    fn aliased_skill_dirs_are_synced_once() {
        let fx = skills_fixture();
        fs::create_dir_all(fx.home.join(".claude-second")).unwrap();
        std::os::unix::fs::symlink(
            fx.home.join(".claude/skills"),
            fx.home.join(".claude-second/skills"),
        )
        .unwrap();
        sync(&fx);
        // Removing a source must not queue the same removal once per alias.
        fs::remove_dir_all(fx.home.join(".general/skills/beta")).unwrap();
        sync(&fx);
        assert!(fs::symlink_metadata(fx.home.join(".claude/skills/beta")).is_err());
        assert!(fs::read_link(fx.home.join(".claude/skills/alpha")).is_ok());
        assert!(
            plan_skills_sync(&fx.home, &fx.paths)
                .unwrap()
                .iter()
                .all(|c| !matches!(c, Change::BackupRemove { .. }))
        );
    }

    #[test]
    fn skills_sync_links_and_copies_then_idempotent() {
        let fx = skills_fixture();
        let changes = plan_skills_sync(&fx.home, &fx.paths).unwrap();
        assert!(!changes.is_empty());
        apply_changes(&changes).unwrap();
        for skill in ["alpha", "beta"] {
            assert_eq!(
                fs::read_link(fx.home.join(".claude/skills").join(skill)).unwrap(),
                fx.home.join(".general/skills").join(skill)
            );
            assert_eq!(
                fs::read(fx.home.join(".gemini/skills").join(skill).join("SKILL.md")).unwrap(),
                format!("# {skill}\n").into_bytes()
            );
        }
        for skipped in ["impeccable", "synced", "linked"] {
            assert!(
                fs::symlink_metadata(fx.home.join(".claude/skills").join(skipped)).is_err(),
                "{skipped} must not sync"
            );
        }
        // Foreign dir kept; manifest tracks what we own.
        assert!(fs::read(fx.home.join(".claude/skills/mine/SKILL.md")).is_ok());
        assert!(manifest_path(&fx.paths).is_file());
        // Second run plans nothing (manifest write included).
        assert!(plan_skills_sync(&fx.home, &fx.paths).unwrap().is_empty());
        assert!(
            skills_status(&fx.home, &fx.paths).iter().all(|s| matches!(
                s.state,
                SkillState::Ok | SkillState::Foreign | SkillState::NoDir
            )),
            "{:?}",
            skills_status(&fx.home, &fx.paths)
                .iter()
                .map(|s| (s.skill.clone(), s.state.describe()))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn skills_source_single_string_and_list() {
        let fx = fixture("source-cfg");
        // Shipped plugin skills always come last.
        let plugin_dir = crate::plugins::plugin_skills_dir(&fx.paths);
        fs::create_dir_all(&fx.paths.config_dir).unwrap();
        // Single string still loads.
        fs::write(
            fx.paths.registry_file(),
            "version = 1\n[shared]\nskills_source = \"~/mys/base\"\n",
        )
        .unwrap();
        assert_eq!(
            skills_source(&fx.paths, &fx.home),
            vec![fx.home.join("mys/base"), plugin_dir.clone()]
        );
        // List form loads in order; empty list falls back to the default.
        fs::write(
            fx.paths.registry_file(),
            "version = 1\n[shared]\nskills_source = [\"~/a\", \"~/b\"]\n",
        )
        .unwrap();
        assert_eq!(
            skills_source(&fx.paths, &fx.home),
            vec![fx.home.join("a"), fx.home.join("b"), plugin_dir.clone()]
        );
        fs::write(
            fx.paths.registry_file(),
            "version = 1\n[shared]\nskills_source = []\n",
        )
        .unwrap();
        assert_eq!(
            skills_source(&fx.paths, &fx.home),
            vec![
                fx.home.join(".general/skills"),
                fx.home.join(".agents/skills"),
                plugin_dir
            ]
        );
    }

    #[test]
    fn skills_parity_with_sync_skills() {
        let script = PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
            .join(".general/scripts/sync-skills");
        if !script.is_file() {
            return; // owner's helper absent (CI): fixture assertions above still hold
        }
        let fx = skills_fixture();
        // Second source, like sync-skills (~/.agents/skills after
        // ~/.general/skills). Disjoint names: sync-skills --check reports
        // drift for either link when a name exists in both sources, so a
        // clash cannot be --check-clean (precedence is pinned below).
        write_skill(&fx.home.join(".agents/skills"), "gamma", "# gamma\n");
        sync(&fx);
        let status = std::process::Command::new(&script)
            .arg("--check")
            .env("HOME", &fx.home)
            .output()
            .unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&status.stdout),
            String::from_utf8_lossy(&status.stderr)
        );
        // sync-skills --check exits 1 on drift; our sync must leave none.
        // Foreign entries are reported by both tools, so compare drift lines.
        let drift: Vec<&str> = text
            .lines()
            .filter(|l| {
                l.starts_with("link ") || l.starts_with("copy ") || l.starts_with("relink ")
            })
            .collect();
        assert!(
            status.status.success() || drift.is_empty(),
            "drift:\n{text}"
        );
    }

    #[test]
    fn skills_later_source_wins_on_name_clash() {
        // Same name in both sources: the later one (~/.agents/skills, the
        // sync-skills order) wins, matching a sync-skills run's steady state.
        let fx = skills_fixture();
        write_skill(
            &fx.home.join(".agents/skills"),
            "beta",
            "# beta from agents\n",
        );
        sync(&fx);
        assert_eq!(
            fs::read_link(fx.home.join(".claude/skills/beta")).unwrap(),
            fx.home.join(".agents/skills/beta")
        );
        assert_eq!(
            fs::read(fx.home.join(".gemini/skills/beta/SKILL.md")).unwrap(),
            b"# beta from agents\n"
        );
    }

    #[test]
    fn stale_copy_refreshes_by_content_and_foreign_copy_kept() {
        let fx = skills_fixture();
        sync(&fx);
        // Outdated copy refreshes.
        fs::write(fx.home.join(".gemini/skills/alpha/SKILL.md"), "old\n").unwrap();
        // Foreign real dir in a copy target is kept.
        fs::create_dir_all(fx.home.join(".gemini/skills/mine")).unwrap();
        fs::write(fx.home.join(".gemini/skills/mine/SKILL.md"), "mine\n").unwrap();
        let drift: Vec<String> = skills_status(&fx.home, &fx.paths)
            .into_iter()
            .filter_map(|s| match s.state {
                SkillState::Ok | SkillState::NoDir => None,
                other => Some(format!(
                    "{}/{}: {}",
                    s.target.display(),
                    s.skill,
                    other.describe()
                )),
            })
            .collect();
        assert!(
            drift
                .iter()
                .any(|d| d.contains("alpha") && d.contains("outdated")),
            "{drift:?}"
        );
        assert!(
            drift
                .iter()
                .any(|d| d.contains("mine") && d.contains("foreign")),
            "{drift:?}"
        );
        sync(&fx);
        assert_eq!(
            fs::read(fx.home.join(".gemini/skills/alpha/SKILL.md")).unwrap(),
            b"# alpha\n"
        );
        assert!(fs::read(fx.home.join(".gemini/skills/mine/SKILL.md")).is_ok());
        // A stray file makes the copy stale while SKILL.md is unchanged; the
        // refresh must still rewrite SKILL.md into the replaced dir.
        fs::write(fx.home.join(".gemini/skills/alpha/stray.md"), "x\n").unwrap();
        sync(&fx);
        assert_eq!(
            fs::read(fx.home.join(".gemini/skills/alpha/SKILL.md")).unwrap(),
            b"# alpha\n"
        );
        assert!(!fx.home.join(".gemini/skills/alpha/stray.md").exists());
        // Unchanged copies are skipped (marker mtime untouched).
        let before = fs::metadata(fx.home.join(".gemini/skills/beta/SKILL.md"))
            .unwrap()
            .modified()
            .unwrap();
        sync(&fx);
        assert_eq!(
            fs::metadata(fx.home.join(".gemini/skills/beta/SKILL.md"))
                .unwrap()
                .modified()
                .unwrap(),
            before
        );
    }

    const UI: &str = "User-invoked only (load only when explicitly named by the user). ";

    #[test]
    fn agy_skill_md_marks_user_invoked_skills() {
        let cases = [
            (
                "---\nname: a\ndescription: Grill a plan.\ndisable-model-invocation: true\n---\nbody\n",
                format!("---\nname: a\ndescription: {UI}Grill a plan.\n---\nbody\n"),
            ),
            (
                "---\nname: a\ndisable-model-invocation:   TRUE\ndescription: \"Say \\\"hi\\\".\"\n---\n",
                format!("---\nname: a\ndescription: \"{UI}Say \\\"hi\\\".\"\n---\n"),
            ),
            (
                "---\nname: a\ndescription: Grill a plan.\ndisable-model-invocation: true # agy hides this\n---\nbody\n",
                format!("---\nname: a\ndescription: {UI}Grill a plan.\n---\nbody\n"),
            ),
            (
                "---\ndisable-model-invocation: TRUE\t# tabbed comment\ndescription: d\n---\n",
                format!("---\ndescription: {UI}d\n---\n"),
            ),
            (
                "---\ndescription: 'It''s here'\ndisable-model-invocation : true\n---\n",
                format!("---\ndescription: '{UI}It''s here'\n---\n"),
            ),
            (
                "---\ndescription: >-\n  Folded\n  text.\ndisable-model-invocation: true\nname: a\n---\n",
                format!("---\ndescription: >-\n  {UI}Folded\n  text.\nname: a\n---\n"),
            ),
            (
                "---\ndescription: |\n\n    Literal\ndisable-model-invocation: true\n---\n",
                format!("---\ndescription: |\n\n    {UI}Literal\n---\n"),
            ),
            (
                "---\r\nname: a\r\ndisable-model-invocation: true\r\n---\r\n",
                format!(
                    "---\r\nname: a\r\ndescription: {}\r\n---\r\n",
                    UI.trim_end()
                ),
            ),
            (
                "---\ndescription: >\ndisable-model-invocation: true\n---\n",
                format!("---\ndescription: {}\n---\n", UI.trim_end()),
            ),
            (
                &format!("---\ndescription: {UI}x\ndisable-model-invocation: true\n---\n"),
                format!("---\ndescription: {UI}x\n---\n"),
            ),
        ];
        for (input, want) in &cases {
            let once = agy_skill_md(input.as_bytes().to_vec());
            assert_eq!(String::from_utf8(once.clone()).unwrap(), *want, "{input:?}");
            assert_eq!(agy_skill_md(once.clone()), once, "idempotent: {input:?}");
        }
        for same in [
            "---\nname: a\ndescription: d\n---\n",
            "---\ndisable-model-invocation: false\ndescription: d\n---\n",
            "---\nmeta:\n  disable-model-invocation: true\n---\n",
            "no frontmatter\ndisable-model-invocation: true\n",
            "---\ndisable-model-invocation: true\n",
            "# body\n---\ndisable-model-invocation: true\n---\n",
            "---\ndisable-model-invocation: true#not-a-comment\ndescription: d\n---\n",
            "---\ndisable-model-invocation: \"true # quoted\"\ndescription: d\n---\n",
        ] {
            assert_eq!(
                agy_skill_md(same.as_bytes().to_vec()),
                same.as_bytes(),
                "{same:?}"
            );
        }
        let binary = b"---\ndisable-model-invocation: true\n\xff\n---\n".to_vec();
        assert_eq!(agy_skill_md(binary.clone()), binary);
    }

    #[test]
    fn agy_copy_of_user_invoked_skill_syncs_without_drift() {
        let fx = skills_fixture();
        let source = fx.home.join(".general/skills/grill");
        let body = "---\nname: grill\ndescription: Grill.\ndisable-model-invocation: true # only when named\n---\n# grill\n";
        write_skill(&fx.home.join(".general/skills"), "grill", body);
        fs::write(source.join("notes.md"), "disable-model-invocation: true\n").unwrap();
        let agy = fx.home.join(".gemini/skills/grill");
        assert!(
            skills_status(&fx.home, &fx.paths)
                .iter()
                .any(|s| s.skill == "grill" && matches!(s.state, SkillState::Missing))
        );
        sync(&fx);
        assert_eq!(
            fs::read_to_string(agy.join("SKILL.md")).unwrap(),
            format!("---\nname: grill\ndescription: {UI}Grill.\n---\n# grill\n")
        );
        assert_eq!(
            fs::read(agy.join("notes.md")).unwrap(),
            b"disable-model-invocation: true\n"
        );
        // Link targets keep pointing at the untouched source.
        assert_eq!(
            fs::read_link(fx.home.join(".claude/skills/grill")).unwrap(),
            source
        );
        assert_eq!(fs::read_to_string(source.join("SKILL.md")).unwrap(), body);
        assert!(plan_skills_sync(&fx.home, &fx.paths).unwrap().is_empty());
        assert!(
            skills_status(&fx.home, &fx.paths)
                .iter()
                .filter(|s| s.skill == "grill")
                .all(|s| matches!(s.state, SkillState::Ok))
        );
        // A hand-edited agy copy is drift again.
        fs::write(agy.join("SKILL.md"), body).unwrap();
        assert!(
            skills_status(&fx.home, &fx.paths)
                .iter()
                .any(|s| s.skill == "grill" && matches!(s.state, SkillState::StaleCopy))
        );
    }

    #[test]
    fn owned_stale_entries_removed_foreign_kept() {
        let fx = skills_fixture();
        sync(&fx);
        // Drop a source skill: our link and copy become owned-stale.
        fs::remove_dir_all(fx.home.join(".general/skills/beta")).unwrap();
        let states: Vec<String> = skills_status(&fx.home, &fx.paths)
            .into_iter()
            .filter(|s| s.skill == "beta")
            .map(|s| s.state.describe().to_string())
            .collect();
        assert!(states.iter().any(|s| s.contains("owned")), "{states:?}");
        let changes = plan_skills_sync(&fx.home, &fx.paths).unwrap();
        assert!(
            changes.iter().any(|c| matches!(
                c, Change::BackupRemove { path, .. } if path.ends_with("skills/beta")
            )),
            "{changes:?}"
        );
        apply_changes(&changes).unwrap();
        assert!(fs::symlink_metadata(fx.home.join(".claude/skills/beta")).is_err());
        assert!(fs::symlink_metadata(fx.home.join(".gemini/skills/beta")).is_err());
        // Backed up outside the homes.
        assert!(fs::read_dir(fx.paths.backup_dir()).unwrap().count() >= 1);
        // Foreign dir still there.
        assert!(fs::read(fx.home.join(".claude/skills/mine/SKILL.md")).is_ok());
        assert!(plan_skills_sync(&fx.home, &fx.paths).unwrap().is_empty());
    }

    #[test]
    fn instructions_link_with_backup_and_replace() {
        let fx = fixture("instr");
        fs::write(fx.home.join("AGENTS.md"), "shared\n").unwrap();
        fs::create_dir_all(fx.home.join(".claude")).unwrap();
        // Real file, same content: links after backup.
        fs::write(fx.home.join(".claude/CLAUDE.md"), "shared\n").unwrap();
        // Real file, different content: refuses without --replace.
        fs::create_dir_all(fx.home.join(".codex")).unwrap();
        fs::write(fx.home.join(".codex/AGENTS.md"), "mine\n").unwrap();
        assert!(plan_instructions_link(&fx.home, &fx.paths.state_dir, false).is_err());
        let changes = plan_instructions_link(&fx.home, &fx.paths.state_dir, true).unwrap();
        assert!(
            changes
                .iter()
                .any(|c| matches!(c, Change::BackupRemove { .. })),
            "{changes:?}"
        );
        apply_changes(&changes).unwrap();
        for target in instruction_targets(&fx.home).iter().map(|(p, _)| p) {
            assert_eq!(fs::read_link(target).unwrap(), instruction_source(&fx.home));
        }
        let backups: Vec<PathBuf> = fs::read_dir(fx.paths.backup_dir())
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(backups.len(), 2);
        assert!(
            plan_instructions_link(&fx.home, &fx.paths.state_dir, false)
                .unwrap()
                .is_empty()
        );
        assert!(
            instructions_status(&fx.home)
                .iter()
                .all(|s| matches!(s.state, InstrState::Linked))
        );
    }

    fn instruction_resolution_fixture() -> (Fx, PathBuf) {
        let fx = fixture("instruction-resolution");
        fs::write(instruction_source(&fx.home), "shared rules\n").unwrap();
        let target = fx.home.join(".claude/CLAUDE.md");
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(&target, "local rules\n").unwrap();
        (fx, target)
    }

    #[test]
    fn instruction_resolution_previews_and_replaces_only_the_selected_file() {
        let (fx, target) = instruction_resolution_fixture();
        let other = fx.home.join(".codex/AGENTS.md");
        fs::create_dir_all(other.parent().unwrap()).unwrap();
        fs::write(&other, "other rules\n").unwrap();
        let plan = plan_instruction_resolution(
            &fx.home,
            &fx.paths.state_dir,
            &target,
            InstructionChoice::UseShared,
        )
        .unwrap();
        assert!(plan.diff.iter().any(|line| line == "-local rules"));
        assert!(plan.diff.iter().any(|line| line == "+shared rules"));
        assert_eq!(fs::read_to_string(&target).unwrap(), "local rules\n");
        assert!(!fx.paths.backup_dir().exists());
        apply_instruction_resolution(&fx.home, &plan).unwrap();
        assert_eq!(
            fs::read_link(&target).unwrap(),
            instruction_source(&fx.home)
        );
        assert_eq!(fs::read_to_string(&other).unwrap(), "other rules\n");
        let backup = plan
            .changes
            .iter()
            .find_map(|change| match change {
                Change::BackupRemove { path, backup } if path == &target => Some(backup),
                _ => None,
            })
            .unwrap();
        assert_eq!(fs::read_to_string(backup).unwrap(), "local rules\n");
    }

    #[test]
    fn instruction_import_updates_shared_rules_and_preserves_both_backups() {
        let (fx, target) = instruction_resolution_fixture();
        let linked = fx.home.join(".codex/AGENTS.md");
        fs::create_dir_all(linked.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(instruction_source(&fx.home), &linked).unwrap();
        let plan = plan_instruction_resolution(
            &fx.home,
            &fx.paths.state_dir,
            &target,
            InstructionChoice::UseLocal,
        )
        .unwrap();
        apply_instruction_resolution(&fx.home, &plan).unwrap();
        assert_eq!(
            fs::read_to_string(instruction_source(&fx.home)).unwrap(),
            "local rules\n"
        );
        assert_eq!(fs::read_to_string(&linked).unwrap(), "local rules\n");
        assert_eq!(
            fs::read_link(&target).unwrap(),
            instruction_source(&fx.home)
        );
        let backups: Vec<_> = fs::read_dir(fx.paths.backup_dir())
            .unwrap()
            .map(|entry| fs::read_to_string(entry.unwrap().path()).unwrap())
            .collect();
        assert_eq!(backups.len(), 2);
        assert!(backups.contains(&"shared rules\n".to_string()));
        assert!(backups.contains(&"local rules\n".to_string()));
    }

    #[test]
    fn instruction_resolution_rejects_stale_previews_and_foreign_paths() {
        for edit_source in [true, false] {
            let (fx, target) = instruction_resolution_fixture();
            let plan = plan_instruction_resolution(
                &fx.home,
                &fx.paths.state_dir,
                &target,
                InstructionChoice::UseShared,
            )
            .unwrap();
            let changed = if edit_source {
                instruction_source(&fx.home)
            } else {
                target.clone()
            };
            fs::write(&changed, "edited after preview\n").unwrap();
            assert!(apply_instruction_resolution(&fx.home, &plan).is_err());
            assert_eq!(
                fs::read_to_string(&changed).unwrap(),
                "edited after preview\n"
            );
            assert!(!fx.paths.backup_dir().exists());
            assert!(!target.is_symlink());
            assert!(
                plan_instruction_resolution(
                    &fx.home,
                    &fx.paths.state_dir,
                    &fx.home.join("private.md"),
                    InstructionChoice::UseShared
                )
                .is_err()
            );
        }
    }

    #[test]
    fn instruction_resolution_handles_missing_source_and_dangling_links() {
        let (fx, target) = instruction_resolution_fixture();
        fs::remove_file(instruction_source(&fx.home)).unwrap();
        let plan = plan_instruction_resolution(
            &fx.home,
            &fx.paths.state_dir,
            &target,
            InstructionChoice::UseLocal,
        )
        .unwrap();
        apply_instruction_resolution(&fx.home, &plan).unwrap();
        assert_eq!(
            fs::read_to_string(instruction_source(&fx.home)).unwrap(),
            "local rules\n"
        );
        fs::remove_file(&target).unwrap();
        let missing = fx.home.join("missing.md");
        std::os::unix::fs::symlink(&missing, &target).unwrap();
        let plan = plan_instruction_resolution(
            &fx.home,
            &fx.paths.state_dir,
            &target,
            InstructionChoice::UseShared,
        )
        .unwrap();
        apply_instruction_resolution(&fx.home, &plan).unwrap();
        let backup = plan
            .changes
            .iter()
            .find_map(|change| match change {
                Change::BackupRemove { backup, .. } => Some(backup),
                _ => None,
            })
            .unwrap();
        assert_eq!(fs::read_link(backup).unwrap(), missing);
        assert_eq!(
            fs::read_link(&target).unwrap(),
            instruction_source(&fx.home)
        );
    }

    #[test]
    fn instruction_diff_preserves_order_repeated_lines_and_large_changes() {
        let diff = instruction_diff(b"A\nB\nA\n", b"A\nA\nB\n").unwrap();
        assert_eq!(diff, [" A", "-B", "-A", "+A", "+B"]);
        let before = (0..100).map(|i| format!("old {i}\n")).collect::<String>();
        let after = (0..100).map(|i| format!("new {i}\n")).collect::<String>();
        let diff = instruction_diff(before.as_bytes(), after.as_bytes()).unwrap();
        assert_eq!(diff.len(), 200);
        assert!(diff.contains(&"-old 99".to_string()));
        assert!(diff.contains(&"+new 99".to_string()));
        assert!(
            instruction_diff(b"line", b"line\n")
                .unwrap()
                .iter()
                .any(|line| line.contains("No newline"))
        );
    }

    fn mcp_fixture() -> Fx {
        let fx = fixture("mcp");
        fs::write(
            fx.home.join(".claude.json"),
            serde_json::json!({
                "oauthAccount": {"accountUuid": "P-UUID"},
                "mcpServers": {
                    "std": {"type": "stdio", "command": "/bin/srv",
                             "args": ["a"], "env": {"TOKEN": "s3cr3t"}},
                    "web": {"type": "http", "url": "https://example.com/mcp"}
                }
            })
            .to_string(),
        )
        .unwrap();
        fs::create_dir_all(fx.home.join(".codex")).unwrap();
        fs::write(
            fx.home.join(".codex/config.toml"),
            "# keep me\nmodel = \"x\"\n\n[mcp_servers.std]\n\
             command = \"/bin/old\"\nargs = [\"a\"]\nstartup_timeout_sec = 20.0\n\
             # tail comment\n\n[mcp_servers.stale]\ncommand = \"/bin/gone\"\n",
        )
        .unwrap();
        fx
    }

    #[test]
    fn mcp_sync_adds_updates_and_redacts() {
        let fx = mcp_fixture();
        let _env = pin_mcp_env();
        let (changes, skipped) = plan_mcp_sync(&fx.home, &fx.paths.state_dir, &[], false).unwrap();
        assert!(skipped.is_empty(), "{skipped:?}");
        assert_eq!(changes.len(), 1);
        let text = match &changes[0] {
            Change::WriteFile {
                path,
                contents,
                old,
                ..
            } => describe_codex_change(path, old.as_deref(), contents),
            other => panic!("{other:?}"),
        };
        assert!(text.contains("https://example.com/mcp"), "{text}");
        for secret in ["s3cr3t", "P-UUID"] {
            assert!(!text.contains(secret), "leak in {text}");
        }
        apply_changes(&changes).unwrap();
        let after = fs::read_to_string(fx.home.join(".codex/config.toml")).unwrap();
        assert!(
            after.contains("# keep me") && after.contains("# tail comment"),
            "{after}"
        );
        assert!(after.contains("/bin/srv"), "{after}");
        assert!(after.contains("stale"), "no prune: extra kept");
        assert!(after.contains("startup_timeout_sec"), "unmanaged keys kept");
        assert!(
            plan_mcp_sync(&fx.home, &fx.paths.state_dir, &[], false)
                .unwrap()
                .0
                .is_empty()
        );
        // --prune removes the extra server (with backup).
        let (changes, _) = plan_mcp_sync(&fx.home, &fx.paths.state_dir, &[], true).unwrap();
        assert_eq!(changes.len(), 1);
        assert!(matches!(
            &changes[0],
            Change::WriteFile {
                backup: Some(_),
                ..
            }
        ));
        apply_changes(&changes).unwrap();
        let after = fs::read_to_string(fx.home.join(".codex/config.toml")).unwrap();
        assert!(!after.contains("stale"), "{after}");
    }

    #[test]
    fn mcp_sync_registers_agentdeck_in_t3_antigravity_profiles() {
        let fx = mcp_fixture();
        let _env = pin_mcp_env();
        fs::write(fx.home.join(".claude.json"), AGENTDECK_MCP).unwrap();
        let root = fx.home.join(".t3");
        let settings = crate::t3::settings_file(&root);
        fs::create_dir_all(settings.parent().unwrap()).unwrap();
        fs::write(
            settings,
            serde_json::json!({"providerInstances": {
                "antigravity": {"driver":"antigravity","enabled":true},
                "antigravity_8": {"driver":"antigravity","enabled":true},
                "antigravity_9": {"driver":"antigravity","enabled":false},
                "codex": {"driver":"codex","enabled":true},
            }})
            .to_string(),
        )
        .unwrap();
        let config = |id| {
            crate::t3::antigravity_profile_dir(&root, id)
                .unwrap()
                .join("config/mcp_config.json")
        };
        let first = config("antigravity");
        let last = config("antigravity_8");
        let uninitialized = config("antigravity_9");
        for (path, contents) in [
            (
                &first,
                r#"{"mcpServers":{"agentdeck":{"command":"/bin/old","args":["mcp-server"]}}}"#,
            ),
            (
                &last,
                r#"{"mcpServers":{"agentdeck":{},"local":{"command":"local","env":{"TOKEN":"profile-secret"}}}}"#,
            ),
        ] {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, contents).unwrap();
        }

        let drift = || {
            crate::sync::gather(&fx.paths, &fx.home, Some(&root))
                .unwrap()
                .into_iter()
                .filter_map(|item| item.path.filter(|p| p.ends_with("mcp_config.json")))
                .collect::<BTreeSet<_>>()
        };
        let status = |id| {
            mcp_status(&fx.home, &fx.paths, &[])
                .1
                .into_iter()
                .find(|target| target.name == id)
                .unwrap()
                .detail
        };
        assert_eq!(status("antigravity"), "differ agentdeck");
        assert_eq!(
            status("antigravity_8"),
            "differ agentdeck; extra local (needs --prune to remove)"
        );
        assert_eq!(
            drift(),
            BTreeSet::from([first.clone(), last.clone(), uninitialized.clone()])
        );
        let (changes, _) = plan_mcp_sync(&fx.home, &fx.paths.state_dir, &[], false).unwrap();
        assert!(
            changes
                .iter()
                .all(|c| !describe_mcp_change(c).contains("profile-secret"))
        );
        let backups = [("antigravity", &first), ("antigravity_8", &last)].map(|(id, config)| {
            let backup = changes
                .iter()
                .find_map(|change| match change {
                    Change::WriteFile {
                        path,
                        backup: Some(backup),
                        ..
                    } if path == config => Some(backup),
                    _ => None,
                })
                .unwrap();
            assert!(
                backup
                    .file_name()
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .starts_with(&format!("{id}-mcp_config.json."))
            );
            (backup, fs::read(config).unwrap())
        });
        apply_changes(&changes).unwrap();
        for (backup, original) in backups {
            assert_eq!(fs::read(backup).unwrap(), original);
        }
        for path in [&first, &last, &uninitialized] {
            let json: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
            assert_eq!(
                json["mcpServers"]["agentdeck"],
                serde_json::json!({"command":"/bin/agentdeck","args":["mcp-server"]})
            );
            if path == &last {
                assert_eq!(
                    json["mcpServers"]["local"]["env"]["TOKEN"],
                    "profile-secret"
                );
            }
        }
        assert!(drift().is_empty());
        assert_eq!(status("antigravity"), "in sync");
        assert!(
            plan_mcp_sync(&fx.home, &fx.paths.state_dir, &[], false)
                .unwrap()
                .0
                .is_empty()
        );
        let canonical = AGENTDECK_MCP.replace("mcp-server", "new-args");
        fs::write(fx.home.join(".claude.json"), canonical).unwrap();
        assert_eq!(status("antigravity"), "differ agentdeck");
        assert_eq!(drift(), BTreeSet::from([first, last, uninitialized]));
    }

    #[test]
    fn mcp_sync_skips_missing_codex_and_reports_invalid_config() {
        let fx = mcp_fixture();
        let _env = pin_mcp_env();
        fs::write(fx.home.join(".claude.json"), AGENTDECK_MCP).unwrap();
        let root = fx.home.join(".t3");
        let settings = crate::t3::settings_file(&root);
        fs::create_dir_all(settings.parent().unwrap()).unwrap();
        fs::write(
            settings,
            r#"{"providerInstances":{"antigravity":{"driver":"antigravity"}}}"#,
        )
        .unwrap();
        let codex = fx.home.join(".codex/config.toml");
        fs::remove_file(&codex).unwrap();
        let (changes, skipped) = plan_mcp_sync(&fx.home, &fx.paths.state_dir, &[], false).unwrap();
        assert!(skipped.is_empty());
        let profile = crate::t3::antigravity_profile_dir(&root, "antigravity").unwrap();
        assert!(matches!(
            changes.as_slice(),
            [Change::WriteFile { path, .. }] if *path == profile.join("config/mcp_config.json")
        ));
        apply_changes(&changes).unwrap();
        assert!(!codex.exists());

        fs::write(&codex, "[broken").unwrap();
        let error = plan_mcp_sync(&fx.home, &fx.paths.state_dir, &[], false).unwrap_err();
        assert!(error.to_string().contains("cannot parse"));
        assert!(error.to_string().contains(codex.to_str().unwrap()));
    }

    #[test]
    fn broken_t3_antigravity_config_is_skipped_not_fatal() {
        let fx = mcp_fixture();
        let _env = pin_mcp_env();
        fs::write(fx.home.join(".claude.json"), AGENTDECK_MCP).unwrap();
        let root = fx.home.join(".t3");
        let settings = crate::t3::settings_file(&root);
        fs::create_dir_all(settings.parent().unwrap()).unwrap();

        // Malformed T3 settings: sync and registration still plan the rest.
        fs::write(&settings, "{not json").unwrap();
        let (_, skipped) = plan_mcp_sync(&fx.home, &fx.paths.state_dir, &[], false).unwrap();
        assert!(
            skipped.iter().any(|s| s.starts_with("T3 Antigravity")),
            "{skipped:?}"
        );
        let (_, notes) =
            crate::manage::plan_register(&fx.paths, &fx.home, Path::new("/bin/agentdeck"), true)
                .unwrap();
        assert!(
            notes.iter().any(|n| n.contains("T3 Antigravity")),
            "{notes:?}"
        );

        // One malformed profile is skipped; the other profile is still synced.
        fs::write(
            &settings,
            r#"{"providerInstances":{"antigravity":{"driver":"antigravity"},"antigravity_2":{"driver":"antigravity"}}}"#,
        )
        .unwrap();
        let cfg = |id| {
            crate::t3::antigravity_profile_dir(&root, id)
                .unwrap()
                .join("config/mcp_config.json")
        };
        let (bad, good) = (cfg("antigravity"), cfg("antigravity_2"));
        let malformed = r#"{"mcpServers":[]}"#;
        fs::create_dir_all(bad.parent().unwrap()).unwrap();
        fs::write(&bad, malformed).unwrap();
        let (changes, skipped) = plan_mcp_sync(&fx.home, &fx.paths.state_dir, &[], false).unwrap();
        assert!(
            skipped
                .iter()
                .any(|s| s.contains("mcpServers section must be objects")),
            "{skipped:?}"
        );
        assert!(changes.iter().all(|change| matches!(
            change,
            Change::WriteFile { path, .. } if path.starts_with(&fx.home)
        )));
        apply_changes(&changes).unwrap();
        assert_eq!(fs::read_to_string(&bad).unwrap(), malformed);
        let json: Value = serde_json::from_slice(&fs::read(&good).unwrap()).unwrap();
        assert!(json["mcpServers"]["agentdeck"].is_object());
    }

    #[test]
    fn plugin_registration_preserves_legacy_antigravity_config_after_migration() {
        let fx = fixture("antigravity-mcp-legacy");
        let _env = pin_mcp_env();
        let root = fx.home.join(".t3");
        let settings = crate::t3::settings_file(&root);
        fs::create_dir_all(settings.parent().unwrap()).unwrap();
        fs::write(
            settings,
            r#"{"providerInstances":{"antigravity_8":{"driver":"antigravity","enabled":true}}}"#,
        )
        .unwrap();
        let profile = crate::t3::antigravity_profile_dir(&root, "antigravity_8").unwrap();
        let config = profile.join("config/mcp_config.json");
        let legacy = profile.join("antigravity-acp/mcp_config.json");
        let original = r#"{"mcpServers":{"private":{"command":"private"}}}"#;
        fs::create_dir_all(config.parent().unwrap()).unwrap();
        fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        fs::write(&config, "").unwrap();
        fs::write(&legacy, original).unwrap();
        let register = |on| {
            let (changes, notes) =
                crate::manage::plan_register(&fx.paths, &fx.home, Path::new("/bin/agentdeck"), on)
                    .unwrap();
            assert!(notes.is_empty());
            apply_changes(&changes).unwrap();
        };
        register(true);
        let expected: Map<String, Value> = serde_json::from_value(serde_json::json!({
            "agentdeck": {"type": "stdio", "command": "/bin/agentdeck", "args": ["mcp-server"]}
        }))
        .unwrap();
        let diff = antigravity_mcp_diff(&legacy, &expected).unwrap();
        assert!(
            diff.missing.is_empty() && diff.differ.is_empty(),
            "{diff:?}"
        );
        fs::rename(&legacy, &config).unwrap();
        register(false);
        assert_eq!(fs::read_to_string(config).unwrap(), original);
    }

    #[test]
    fn mcp_status_lists_redacted_canonical_and_missing_targets() {
        let fx = mcp_fixture();
        let _env = pin_mcp_env();
        let (redacted, targets) = mcp_status(&fx.home, &fx.paths, &[]);
        let text = serde_json::to_string(&redacted).unwrap();
        assert!(!text.contains("s3cr3t"), "{text}");
        assert!(text.contains("<redacted>"), "{text}");
        assert!(
            targets
                .iter()
                .any(|t| t.name == "opencode" && t.detail == "config missing"),
            "{:?}",
            targets
                .iter()
                .map(|t| (&t.name, &t.detail))
                .collect::<Vec<_>>()
        );
        assert!(
            targets
                .iter()
                .any(|t| t.name == "agy" && t.detail == "config dir missing")
        );
        assert!(
            targets
                .iter()
                .any(|t| t.name.starts_with("codex:") && t.detail.contains("missing"))
        );
    }

    #[test]
    fn mcp_sync_full_cross_harness_antigravity_and_opencode_jsonc() {
        let fx = fixture("mcp-full");
        let _env = pin_mcp_env();
        fs::write(
            fx.home.join(".claude.json"),
            serde_json::json!({
                "mcpServers": {
                    "agentdeck": {"type": "stdio", "command": "/bin/agentdeck", "args": ["mcp-server"]},
                    "computer-use": {
                        "type": "stdio",
                        "command": "/bin/cu",
                        "args": ["mcp"],
                        "env": {"SECRET_KEY": "env-secret"}
                    },
                    "shared": {
                        "type": "http",
                        "url": "http://127.0.0.1:8080/mcp",
                        "headers": {"Authorization": "Bearer hdr-secret"}
                    },
                    "legacy-sse": {
                        "type": "sse",
                        "url": "http://127.0.0.1:8080/mcp/sse"
                    }
                }
            })
            .to_string(),
        )
        .unwrap();

        // Standalone Antigravity with stale serverUrl /sse and unmanaged `disabled`.
        let agy_cfg = agy_mcp_config(&fx.home);
        fs::create_dir_all(agy_cfg.parent().unwrap()).unwrap();
        fs::write(
            &agy_cfg,
            serde_json::json!({
                "mcpServers": {
                    "shared": {"serverUrl": "http://127.0.0.1:8080/mcp/sse", "disabled": false},
                    "extra-agy": {"command": "/bin/local"}
                }
            })
            .to_string(),
        )
        .unwrap();

        // T3 Antigravity profile with only agentdeck.
        let root = fx.home.join(".t3");
        let settings = crate::t3::settings_file(&root);
        fs::create_dir_all(settings.parent().unwrap()).unwrap();
        fs::write(
            &settings,
            r#"{"providerInstances":{"antigravity":{"driver":"antigravity","enabled":true}}}"#,
        )
        .unwrap();
        let t3_agy_cfg = crate::t3::antigravity_profile_dir(&root, "antigravity")
            .unwrap()
            .join("config/mcp_config.json");
        fs::create_dir_all(t3_agy_cfg.parent().unwrap()).unwrap();
        fs::write(
            &t3_agy_cfg,
            r#"{"mcpServers":{"agentdeck":{"command":"/bin/agentdeck","args":["mcp-server"]}}}"#,
        )
        .unwrap();

        // OpenCode JSONC with a comment outside `mcp` and an existing server with `timeout`.
        let oc_cfg = fx.home.join(".config/opencode/opencode.jsonc");
        fs::create_dir_all(oc_cfg.parent().unwrap()).unwrap();
        fs::write(
            &oc_cfg,
            "{\n  \"mcp\": {\n    \"shared\": {\"type\": \"remote\", \"url\": \"http://old/mcp\", \"enabled\": true, \"timeout\": 120000},\n    \"extra-oc\": {\"type\": \"local\", \"command\": [\"/bin/extra\"], \"enabled\": true}\n  },\n  // preserve this comment\n  \"provider\": {}\n}\n",
        )
        .unwrap();

        let (changes, skipped) = plan_mcp_sync(&fx.home, &fx.paths.state_dir, &[], false).unwrap();
        assert_eq!(skipped, vec!["legacy-sse".to_string()]);
        assert_eq!(changes.len(), 3, "{changes:?}");
        for c in &changes {
            let desc = describe_mcp_change(c);
            assert!(!desc.contains("env-secret"), "leak in {desc}");
            assert!(!desc.contains("hdr-secret"), "leak in {desc}");
        }
        apply_changes(&changes).unwrap();

        // Standalone Antigravity: upgraded serverUrl -> url, kept disabled & extra-agy, synced all non-SSE.
        let agy_after: Value = serde_json::from_slice(&fs::read(&agy_cfg).unwrap()).unwrap();
        assert_eq!(
            agy_after["mcpServers"]["shared"]["url"],
            "http://127.0.0.1:8080/mcp"
        );
        assert!(agy_after["mcpServers"]["shared"].get("serverUrl").is_none());
        assert_eq!(agy_after["mcpServers"]["shared"]["disabled"], false);
        assert_eq!(
            agy_after["mcpServers"]["shared"]["headers"]["Authorization"],
            "Bearer hdr-secret"
        );
        assert_eq!(
            agy_after["mcpServers"]["computer-use"]["command"],
            "/bin/cu"
        );
        assert_eq!(
            agy_after["mcpServers"]["computer-use"]["env"]["SECRET_KEY"],
            "env-secret"
        );
        assert!(agy_after["mcpServers"].get("legacy-sse").is_none());
        assert!(agy_after["mcpServers"].get("extra-agy").is_some());

        // T3 Antigravity profile: received shared + computer-use + agentdeck.
        let t3_after: Value = serde_json::from_slice(&fs::read(&t3_agy_cfg).unwrap()).unwrap();
        assert_eq!(
            t3_after["mcpServers"]["shared"]["url"],
            "http://127.0.0.1:8080/mcp"
        );
        assert_eq!(t3_after["mcpServers"]["computer-use"]["command"], "/bin/cu");
        assert_eq!(
            t3_after["mcpServers"]["agentdeck"]["command"],
            "/bin/agentdeck"
        );
        assert!(t3_after["mcpServers"].get("legacy-sse").is_none());

        // OpenCode JSONC: comment preserved, timeout preserved, all non-SSE servers synced.
        let oc_raw = fs::read_to_string(&oc_cfg).unwrap();
        assert!(oc_raw.contains("// preserve this comment"), "{oc_raw}");
        let oc_after: Value =
            serde_json::from_str(&crate::manage::blank_comments(&oc_raw)).unwrap();
        assert_eq!(
            oc_after["mcp"]["shared"]["url"],
            "http://127.0.0.1:8080/mcp"
        );
        assert_eq!(oc_after["mcp"]["shared"]["timeout"], 120000);
        assert_eq!(oc_after["mcp"]["shared"]["enabled"], true);
        assert_eq!(
            oc_after["mcp"]["computer-use"]["command"],
            serde_json::json!(["/bin/cu", "mcp"])
        );
        assert_eq!(
            oc_after["mcp"]["computer-use"]["environment"]["SECRET_KEY"],
            "env-secret"
        );
        assert!(oc_after["mcp"].get("extra-oc").is_some());

        // Idempotent without prune.
        let (again, _) = plan_mcp_sync(&fx.home, &fx.paths.state_dir, &[], false).unwrap();
        assert!(again.is_empty(), "{again:?}");

        // --prune removes extras from Antigravity and OpenCode.
        let (pruned, _) = plan_mcp_sync(&fx.home, &fx.paths.state_dir, &[], true).unwrap();
        assert_eq!(pruned.len(), 2);
        apply_changes(&pruned).unwrap();
        let agy_after: Value = serde_json::from_slice(&fs::read(&agy_cfg).unwrap()).unwrap();
        assert!(agy_after["mcpServers"].get("extra-agy").is_none());
        let oc_after: Value = serde_json::from_str(&crate::manage::blank_comments(
            &fs::read_to_string(&oc_cfg).unwrap(),
        ))
        .unwrap();
        assert!(oc_after["mcp"].get("extra-oc").is_none());
    }

    #[test]
    fn additive_mcp_sync_adds_missing_without_overwriting_differing() {
        let fx = fixture("mcp-additive");
        let _env = pin_mcp_env();
        fs::write(
            fx.home.join(".claude.json"),
            serde_json::json!({
                "mcpServers": {
                    "shared": {"type": "http", "url": "http://127.0.0.1:8080/mcp"},
                    "agentdeck": {"type": "stdio", "command": "/bin/agentdeck", "args": ["mcp-server"]}
                }
            })
            .to_string(),
        )
        .unwrap();
        let root = fx.home.join(".t3");
        let settings = crate::t3::settings_file(&root);
        fs::create_dir_all(settings.parent().unwrap()).unwrap();
        fs::write(
            &settings,
            r#"{"providerInstances":{"antigravity":{"driver":"antigravity","enabled":true}}}"#,
        )
        .unwrap();
        let t3_agy = crate::t3::antigravity_profile_dir(&root, "antigravity")
            .unwrap()
            .join("config/mcp_config.json");
        fs::create_dir_all(t3_agy.parent().unwrap()).unwrap();
        // `agentdeck` differs (decision); `shared` is missing (additive).
        fs::write(
            &t3_agy,
            r#"{"mcpServers":{"agentdeck":{"command":"/bin/custom","args":["mcp-server"]}}}"#,
        )
        .unwrap();

        let items = crate::sync::mcp_items(&fx.home, Some(&root));
        assert!(
            items.iter().any(|i| i.instance == "antigravity"
                && i.kind == crate::sync::ItemKind::Additive
                && i.detail.contains("shared")),
            "{items:?}"
        );
        assert!(
            items.iter().any(|i| i.instance == "antigravity"
                && i.kind == crate::sync::ItemKind::Decision
                && i.detail.contains("agentdeck")),
            "{items:?}"
        );

        let changes = plan_additive_mcp_sync(&fx.home, &fx.paths.state_dir, Some(&root)).unwrap();
        assert_eq!(changes.len(), 1);
        apply_changes(&changes).unwrap();

        let after: Value = serde_json::from_slice(&fs::read(&t3_agy).unwrap()).unwrap();
        assert_eq!(
            after["mcpServers"]["shared"]["url"],
            "http://127.0.0.1:8080/mcp"
        );
        assert_eq!(
            after["mcpServers"]["agentdeck"]["command"], "/bin/custom",
            "additive sync must never overwrite differing server"
        );
    }

    #[test]
    fn mcp_sync_tightens_modes_redacts_inline_codex_and_keeps_opencode_unregister() {
        use std::os::unix::fs::PermissionsExt;

        let fx = fixture("mcp-hardening");
        let _env = pin_mcp_env();
        let exe = Path::new("/bin/agentdeck");
        fs::write(
            fx.home.join(".claude.json"),
            serde_json::json!({
                "mcpServers": {
                    "shared": {
                        "type": "http",
                        "url": "http://127.0.0.1:8080/mcp",
                        "headers": {"Authorization": "Bearer new-secret"}
                    }
                }
            })
            .to_string(),
        )
        .unwrap();

        // Codex with inline http_headers + env secrets and 0644 mode.
        let codex = fx.home.join(".codex/config.toml");
        fs::create_dir_all(codex.parent().unwrap()).unwrap();
        fs::write(
            &codex,
            "[mcp_servers.shared]\nurl = \"http://127.0.0.1:8080/mcp\"\n\
             http_headers = { \"Authorization\" = \"Bearer old-inline-hdr\" }\n\
             env = { \"TOKEN\" = \"old-inline-env\" }\n",
        )
        .unwrap();
        fs::set_permissions(&codex, fs::Permissions::from_mode(0o644)).unwrap();

        // OpenCode JSONC with comments and 0644 mode.
        let oc = fx.home.join(".config/opencode/opencode.jsonc");
        fs::create_dir_all(oc.parent().unwrap()).unwrap();
        fs::write(&oc, "{\n  // keep comment\n  \"mcp\": {}\n}\n").unwrap();
        fs::set_permissions(&oc, fs::Permissions::from_mode(0o644)).unwrap();

        // Standalone Antigravity with 0644 mode.
        let agy = agy_mcp_config(&fx.home);
        fs::create_dir_all(agy.parent().unwrap()).unwrap();
        fs::write(&agy, "{}\n").unwrap();
        fs::set_permissions(&agy, fs::Permissions::from_mode(0o644)).unwrap();

        // 1. Register agentdeck MCP plugin in all harnesses (inserts one-line JSONC snippet).
        let (reg_changes, notes) =
            crate::manage::plan_register(&fx.paths, &fx.home, exe, true).unwrap();
        assert!(notes.is_empty(), "{notes:?}");
        apply_changes(&reg_changes).unwrap();

        // 2. Sync canonical MCP (rewrites OpenCode `mcp` block to multi-line and updates Codex).
        let (sync_changes, skipped) =
            plan_mcp_sync(&fx.home, &fx.paths.state_dir, &[], false).unwrap();
        assert!(skipped.is_empty(), "{skipped:?}");
        for c in &sync_changes {
            let desc = describe_mcp_change(c);
            for secret in ["old-inline-hdr", "old-inline-env", "new-secret"] {
                assert!(!desc.contains(secret), "secret leaked in {desc}");
            }
        }
        apply_changes(&sync_changes).unwrap();

        // All synced MCP target files must be tightened to 0600.
        for path in [&codex, &oc, &agy] {
            let mode = fs::metadata(path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "expected 0600 for {}", path.display());
        }

        // 3. Unregister agentdeck plugin after sync must still succeed on JSONC.
        let (unreg_changes, notes) =
            crate::manage::plan_register(&fx.paths, &fx.home, exe, false).unwrap();
        assert!(notes.is_empty(), "{notes:?}");
        apply_changes(&unreg_changes).unwrap();
        let oc_raw = fs::read_to_string(&oc).unwrap();
        assert!(oc_raw.contains("// keep comment"), "{oc_raw}");
        let oc_doc: Value = serde_json::from_str(&crate::manage::blank_comments(&oc_raw)).unwrap();
        assert!(oc_doc["mcp"].get(crate::manage::SERVER_NAME).is_none());
        assert_eq!(oc_doc["mcp"]["shared"]["url"], "http://127.0.0.1:8080/mcp");
    }

    #[test]
    fn cross_harness_tool_name_validation_matches_antigravity_rule() {
        for ok in [
            "blockfield-cp__command",
            "blockfield-cp__settings_read",
            "dokploy__application-one",
            "skills_list",
            "A0_b-9",
        ] {
            assert!(is_valid_cross_harness_tool_name(ok), "expected valid: {ok}");
        }
        for bad in [
            "",
            "blockfield-cp__settings.read",
            "blockfield-cp__ai.keys.list",
            "srv__a/b",
            "srv__a:b",
            "srv__has space",
            "srv__юникод",
        ] {
            assert!(
                !is_valid_cross_harness_tool_name(bad),
                "expected invalid: {bad}"
            );
        }
    }

    #[test]
    fn antigravity_mcp_tool_parity_flags_disallowed_names_and_prefers_latest_profile() {
        let fx = fixture("mcp-tool-parity");
        let t3 = fx.home.join(".t3");
        let old_dir = t3.join("userdata/providers/antigravity/prof-old/antigravity-acp/mcp/shared");
        let new_dir = t3.join("userdata/providers/antigravity/prof-new/antigravity-acp/mcp/shared");
        let ignored_dir =
            t3.join("userdata/providers/antigravity/prof-old/antigravity-acp/mcp/unconfigured");
        fs::create_dir_all(&old_dir).unwrap();
        fs::create_dir_all(&ignored_dir).unwrap();

        fs::write(
            old_dir.join("blockfield-cp__state.json"),
            r#"{"name":"blockfield-cp__state","parameters":{"type":"object"}}"#,
        )
        .unwrap();
        fs::write(
            old_dir.join("blockfield-cp__settings.read.json"),
            r#"{"name":"blockfield-cp__settings.read","parameters":null}"#,
        )
        .unwrap();
        fs::write(
            old_dir.join("other__ns_slash.json"),
            r#"{"name":"other__ns/op","parameters":null}"#,
        )
        .unwrap();
        fs::write(
            ignored_dir.join("bad.dot.json"),
            r#"{"name":"bad.dot","parameters":null}"#,
        )
        .unwrap();

        let canonical: Map<String, Value> = serde_json::from_value(serde_json::json!({
            "shared": {"type": "http", "url": "http://127.0.0.1:8080/mcp"}
        }))
        .unwrap();

        let issues = antigravity_mcp_tool_parity(&t3, &canonical);
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].server, "shared");
        assert_eq!(
            issues[0].invalid_tools,
            vec![
                "blockfield-cp__settings.read".to_string(),
                "other__ns/op".to_string()
            ]
        );
        assert_eq!(issues[0].disallowed_chars, vec!['.', '/']);
        let desc = issues[0].describe();
        assert!(desc.contains("shared exposes 2 tool(s)"), "{desc}");
        assert!(desc.contains("[./]"), "{desc}");

        // An empty newer profile dir must not mask invalid schemas.
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::create_dir_all(&new_dir).unwrap();
        assert_eq!(antigravity_mcp_tool_parity(&t3, &canonical).len(), 1);

        // Once a profile refreshes with sanitized names, the warning clears.
        fs::write(
            new_dir.join("blockfield-cp__settings_read.json"),
            r#"{"name":"blockfield-cp__settings_read","parameters":{"type":"object"}}"#,
        )
        .unwrap();
        assert!(antigravity_mcp_tool_parity(&t3, &canonical).is_empty());
    }
}
