//! Quotas module (ai-usage): `[[usage]]` sources with add/remove behind a
//! change preview, and which providers the Plasma widget shows.

use std::path::PathBuf;

use agentdeck_core::usage::{self, UsageEntry, UsageKind};
use agentdeck_core::{Paths, Registry};
use i18n_embed_fl::fl;
use iced::widget::{column, container, pick_list, row, text_input, toggler};
use iced::{Alignment, Element, Length, Task};

use crate::data::Data;
use crate::i18n::loader;
use crate::style as st;

const KINDS: [UsageKind; 7] = [
    UsageKind::Claude,
    UsageKind::Codex,
    UsageKind::Antigravity,
    UsageKind::Deepseek,
    UsageKind::Openrouter,
    UsageKind::Vercel,
    UsageKind::OpencodeGo,
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Kind(pub UsageKind);

impl std::fmt::Display for Kind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0.as_str())
    }
}

#[derive(Debug, Clone, Default)]
pub struct Loaded {
    pub sources: Vec<UsageEntry>,
    pub instances: Vec<String>,
    pub prefs: agentdeck_usage::visibility::Prefs,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct Form {
    pub kind: Option<UsageKind>,
    pub id: String,
    pub display: String,
    /// Path or env-var name, depending on the kind (see [`source_field`]).
    pub source: String,
    pub instance: Option<String>,
    /// Key-based kinds: the key itself, written to `usage.env`, never to the registry.
    pub key: String,
}

#[derive(Debug, Clone)]
pub enum Op {
    Add(UsageEntry),
    Remove(String),
}

#[derive(Debug, Clone)]
pub struct Pending {
    /// `None` for a refusal: the panel then has no Apply.
    pub op: Option<Op>,
    pub lines: Vec<String>,
}

#[derive(Default)]
pub struct State {
    pub data: Loaded,
    pub form: Option<Form>,
    pub pending: Option<Pending>,
    pub busy: bool,
    /// Last outcome (text, is error); the shell turns it into a toast.
    pub result: Option<(String, bool)>,
}

#[derive(Debug, Clone)]
pub enum Msg {
    Loaded(Loaded),
    OpenAdd,
    CloseAdd,
    Kind(Kind),
    Id(String),
    Display(String),
    Source(String),
    Instance(String),
    Key(String),
    AskAdd,
    AskRemove(String),
    Confirm,
    Cancel,
    Done(Result<(), String>),
    /// Provider, shown.
    Show(String, bool),
    /// Provider group, up: one step in the panel order.
    Move(String, bool),
}

pub fn load(paths: &Paths) -> Msg {
    let mut out = Loaded::default();
    match Registry::load(paths) {
        Ok(reg) => {
            out.sources = reg.usage.clone();
            out.instances = reg.instances.iter().map(|i| i.id.clone()).collect();
        }
        Err(e) => out.error = Some(format!("{e:#}")),
    }
    match agentdeck_usage::visibility::load(&visibility_path(paths)) {
        Ok(prefs) => out.prefs = prefs,
        Err(e) => out.error = Some(e),
    }
    Msg::Loaded(out)
}

/// Beside `instances.toml`, where the applet reads it.
fn visibility_path(paths: &Paths) -> PathBuf {
    paths.config_dir.join("ai-usage-visibility.json")
}

/// Label key and whether the field is required, per kind.
fn source_field(kind: UsageKind) -> Option<(&'static str, bool)> {
    match kind {
        UsageKind::Claude
        | UsageKind::Codex
        | UsageKind::Antigravity
        | UsageKind::Openrouter
        | UsageKind::Vercel => None,
        UsageKind::Deepseek => Some(("usage-api-key-env", false)),
        UsageKind::OpencodeGo => Some(("usage-db-file", false)),
    }
}

/// Kinds whose key is the provider's app key file, shared with Settings.
fn is_app_key_kind(kind: UsageKind) -> bool {
    matches!(kind, UsageKind::Openrouter | UsageKind::Vercel)
}

fn is_key_kind(kind: UsageKind) -> bool {
    matches!(
        kind,
        UsageKind::Deepseek | UsageKind::Openrouter | UsageKind::Vercel
    )
}

/// Env var holding a key-based source's key when the user names none.
fn default_key_env(kind: UsageKind, id: &str) -> String {
    format!("AGENTDECK_{}_{}", kind.as_str(), id.trim())
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect()
}

/// Sets `var=key` in `usage.env` (0600), replacing an earlier line for `var`.
fn write_secret(paths: &Paths, var: &str, key: &str) -> anyhow::Result<()> {
    let path = agentdeck_usage::daemon::agentdeck_secrets_file(&paths.config_dir);
    let old = match std::fs::read_to_string(&path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => anyhow::bail!("{}: {e}", path.display()),
    };
    let mut out: String = old
        .lines()
        .filter(|l| l.split_once('=').is_none_or(|(k, _)| k.trim() != var))
        .map(|l| format!("{l}\n"))
        .collect();
    out.push_str(&format!("{var}={key}\n"));
    agentdeck_usage::util::atomic_write_mode(&path, out.as_bytes(), Some(0o600))
        .map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))
}

fn entry_of(form: &Form) -> anyhow::Result<UsageEntry> {
    let kind = form
        .kind
        .ok_or_else(|| anyhow::anyhow!(fl!(loader(), "usage-kind-missing")))?;
    let source = Some(form.source.trim().to_string()).filter(|s| !s.is_empty());
    let mut entry = UsageEntry {
        id: form.id.trim().to_string(),
        kind,
        instance: form.instance.clone(),
        display: form.display.trim().to_string(),
        api_key_env: None,
        db_file: None,
        extra: Default::default(),
    };
    match kind {
        UsageKind::Deepseek => {
            entry.api_key_env = source;
        }
        UsageKind::OpencodeGo => {
            entry.db_file = source;
        }
        UsageKind::Claude
        | UsageKind::Codex
        | UsageKind::Antigravity
        | UsageKind::Openrouter
        | UsageKind::Vercel => {}
    }
    if kind == UsageKind::Deepseek && entry.api_key_env.is_none() {
        entry.api_key_env = Some(default_key_env(kind, &form.id));
    }
    Ok(entry)
}

fn changes(paths: &Paths, op: &Op, dry_run: bool) -> anyhow::Result<Vec<String>> {
    let changes = match op {
        Op::Add(e) => usage::add_usage_entry(paths, e.clone(), dry_run)?,
        Op::Remove(id) => usage::remove_usage_entry(paths, id, dry_run)?,
    };
    Ok(changes.iter().map(|c| c.describe()).collect())
}

fn ask(state: &mut State, paths: &Paths, op: anyhow::Result<Op>) {
    state.result = None;
    state.pending = Some(
        match op.and_then(|op| Ok((changes(paths, &op, true)?, op))) {
            Ok((lines, op)) => Pending {
                op: Some(op),
                lines,
            },
            Err(e) => Pending {
                op: None,
                lines: vec![format!("{e:#}")],
            },
        },
    );
}

pub fn update(state: &mut State, paths: Paths, msg: Msg) -> Task<Msg> {
    let form = |state: &mut State, f: &dyn Fn(&mut Form)| {
        if let Some(form) = state.form.as_mut() {
            f(form);
        }
        Task::none()
    };
    match msg {
        Msg::Loaded(data) => {
            state.data = data;
            Task::none()
        }
        Msg::OpenAdd => {
            state.form = Some(Form::default());
            Task::none()
        }
        Msg::CloseAdd => {
            state.form = None;
            Task::none()
        }
        Msg::Kind(Kind(kind)) => form(state, &|f| f.kind = Some(kind)),
        Msg::Id(v) => form(state, &|f| f.id.clone_from(&v)),
        Msg::Display(v) => form(state, &|f| f.display.clone_from(&v)),
        Msg::Source(v) => form(state, &|f| f.source.clone_from(&v)),
        Msg::Instance(v) => form(state, &|f| {
            // Picking the current instance again clears the binding.
            f.instance = (f.instance.as_deref() != Some(v.as_str())).then(|| v.clone());
        }),
        Msg::Key(v) => form(state, &|f| f.key.clone_from(&v)),
        Msg::AskAdd => {
            if let Some(form) = state.form.clone() {
                ask(state, &paths, entry_of(&form).map(Op::Add));
                if let Some((entry, _)) = secret(state)
                    && let Some((var, file)) = key_target(&paths, &entry)
                    && let Some(p) = state.pending.as_mut()
                {
                    p.lines.push(fl!(
                        loader(),
                        "usage-key-write",
                        var = var,
                        path = file.display().to_string()
                    ));
                }
            }
            Task::none()
        }
        Msg::AskRemove(id) => {
            ask(state, &paths, Ok(Op::Remove(id)));
            Task::none()
        }
        Msg::Confirm => match state.pending.as_ref().and_then(|p| p.op.clone()) {
            Some(op) => {
                let secret = secret(state);
                state.pending = None;
                state.busy = true;
                if matches!(op, Op::Add(_)) {
                    state.form = None;
                }
                Task::perform(
                    async move {
                        tokio::task::spawn_blocking(move || {
                            // Registry first: a failed add must not
                            // rotate a shared provider key.
                            changes(&paths, &op, false).map_err(|e| format!("{e:#}"))?;
                            if let Some((entry, key)) = &secret
                                && let Err(e) = write_key(&paths, entry, key)
                            {
                                // Undo the add so the same id can be retried.
                                let _ = changes(&paths, &Op::Remove(entry.id.clone()), false);
                                return Err(format!("{e:#}"));
                            }
                            Ok(())
                        })
                        .await
                        .map_err(|e| e.to_string())
                        .and_then(|r| r)
                    },
                    Msg::Done,
                )
            }
            None => Task::none(),
        },
        Msg::Cancel => {
            state.pending = None;
            Task::none()
        }
        Msg::Done(result) => {
            state.busy = false;
            if let Err(e) = result {
                state.result = Some((e, true));
            }
            Task::done(load(&paths))
        }
        Msg::Show(provider, shown) => {
            let mut prefs = state.data.prefs.clone();
            if shown {
                prefs.hidden.remove(&provider);
            } else {
                prefs.hidden.insert(provider);
            }
            save_prefs(state, &paths, prefs);
            Task::none()
        }
        Msg::Move(provider, up) => {
            let mut order: Vec<String> = provider_groups(&state.data)
                .into_iter()
                .map(|(p, _)| p.to_owned())
                .collect();
            if let Some(i) = order.iter().position(|o| *o == provider) {
                let j = if up {
                    i.checked_sub(1)
                } else {
                    Some(i + 1).filter(|j| *j < order.len())
                };
                if let Some(j) = j {
                    order.swap(i, j);
                    let prefs = agentdeck_usage::visibility::Prefs {
                        order,
                        ..state.data.prefs.clone()
                    };
                    save_prefs(state, &paths, prefs);
                }
            }
            Task::none()
        }
    }
}

fn save_prefs(state: &mut State, paths: &Paths, prefs: agentdeck_usage::visibility::Prefs) {
    match agentdeck_usage::visibility::save(&visibility_path(paths), &prefs) {
        Ok(()) => state.data.prefs = prefs,
        Err(e) => state.result = Some((e, true)),
    }
}

/// Provider groups and source counts in the order the panel applet shows them.
fn provider_groups(data: &Loaded) -> Vec<(&str, usize)> {
    let mut groups: Vec<(&str, usize)> = data
        .prefs
        .group_by_provider(
            &data.sources,
            |u| u.id.as_str(),
            |u| u.display.as_str(),
            |u| u.kind.as_str(),
        )
        .into_iter()
        .map(|(p, list)| (p, list.len()))
        .collect();
    for p in &data.prefs.hidden {
        if groups.iter().all(|(existing, _)| *existing != p.as_str()) {
            groups.push((p.as_str(), 0));
        }
    }
    groups.sort_by_key(|(p, _)| {
        data.prefs
            .provider_rank(p, &data.sources, |u| u.id.as_str(), |u| u.kind.as_str())
    });
    groups
}

/// The pending add and the typed key, when one was entered.
fn secret(state: &State) -> Option<(UsageEntry, String)> {
    let key = state.form.as_ref()?.key.trim().to_string();
    match state.pending.as_ref()?.op.as_ref()? {
        Op::Add(e) if !key.is_empty() && is_key_kind(e.kind) => Some((e.clone(), key)),
        _ => None,
    }
}

/// Where a typed key goes, as (preview label, file): OpenRouter/Vercel to
/// the provider's app key file shared with Settings, DeepSeek to its
/// `usage.env` var.
fn key_target(paths: &Paths, entry: &UsageEntry) -> Option<(String, PathBuf)> {
    if is_app_key_kind(entry.kind) {
        let home = PathBuf::from(std::env::var_os("HOME")?);
        return Some((
            fl!(loader(), "usage-api-key"),
            agentdeck_core::settings::provider_key_file(&home, entry.kind.as_str()),
        ));
    }
    Some((
        entry.api_key_env.clone()?,
        agentdeck_usage::daemon::agentdeck_secrets_file(&paths.config_dir),
    ))
}

fn write_key(paths: &Paths, entry: &UsageEntry, key: &str) -> anyhow::Result<()> {
    let (var, path) =
        key_target(paths, entry).ok_or_else(|| anyhow::anyhow!("no place to store the key"))?;
    if is_app_key_kind(entry.kind) {
        return agentdeck_usage::util::atomic_write_mode(&path, key.as_bytes(), Some(0o600))
            .map_err(|e| anyhow::anyhow!("{}: {e}", path.display()));
    }
    write_secret(paths, &var, key)
}

fn add_form(form: &Form, instances: &[String]) -> crate::overlay::Modal<'static, Msg> {
    let size = st::look().body;
    let field = |label: String, input: Element<'static, Msg>| -> Element<'static, Msg> {
        column![st::caption(label), input].spacing(4).into()
    };
    let input = |placeholder: &str, value: &str, on: fn(String) -> Msg| -> Element<'static, Msg> {
        text_input(placeholder, value)
            .on_input(on)
            .size(size)
            .into()
    };
    let mut body = vec![field(
        fl!(loader(), "usage-kind"),
        pick_list(KINDS.map(Kind).to_vec(), form.kind.map(Kind), Msg::Kind)
            .placeholder(fl!(loader(), "usage-kind"))
            .text_size(size)
            .width(Length::Fill)
            .into(),
    )];
    if let Some(kind) = form.kind {
        body.push(field(
            fl!(loader(), "usage-id"),
            input(&format!("{}-main", kind.as_str()), &form.id, Msg::Id),
        ));
        body.push(field(
            fl!(loader(), "usage-display"),
            input("", &form.display, Msg::Display),
        ));
        if is_key_kind(kind) {
            body.push(field(
                fl!(loader(), "usage-api-key"),
                text_input(
                    &if is_app_key_kind(kind) {
                        fl!(loader(), "usage-api-key-saved-placeholder")
                    } else {
                        fl!(loader(), "usage-api-key-placeholder")
                    },
                    &form.key,
                )
                .secure(true)
                .on_input(Msg::Key)
                .size(size)
                .into(),
            ));
        }
        if let Some((key, required)) = source_field(kind) {
            let label = if required {
                loader().get(key)
            } else {
                fl!(loader(), "usage-optional", what = loader().get(key))
            };
            let placeholder = if kind == UsageKind::Deepseek {
                default_key_env(
                    kind,
                    if form.id.trim().is_empty() {
                        "main"
                    } else {
                        &form.id
                    },
                )
            } else {
                String::new()
            };
            body.push(field(label, input(&placeholder, &form.source, Msg::Source)));
        }
        if matches!(
            kind,
            UsageKind::Claude | UsageKind::Codex | UsageKind::Antigravity
        ) && !instances.is_empty()
        {
            body.push(field(
                fl!(loader(), "usage-instance"),
                pick_list(instances.to_vec(), form.instance.clone(), Msg::Instance)
                    .placeholder(fl!(loader(), "usage-instance-none"))
                    .text_size(size)
                    .width(Length::Fill)
                    .into(),
            ));
        }
    }
    let ready = form.kind.is_some() && !form.id.trim().is_empty();
    crate::overlay::Modal {
        title: fl!(loader(), "usage-add-title"),
        body,
        actions: vec![
            st::btn(st::Btn::Quiet, fl!(loader(), "action-cancel"))
                .on_press(Msg::CloseAdd)
                .into(),
            st::btn(st::Btn::Primary, fl!(loader(), "usage-preview-add"))
                .on_press_maybe(ready.then_some(Msg::AskAdd))
                .into(),
        ],
        on_cancel: Msg::CloseAdd,
        on_submit: ready.then_some(Msg::AskAdd),
    }
}

pub fn modal(state: &State) -> Option<crate::overlay::Modal<'_, Msg>> {
    if let Some(p) = &state.pending {
        return Some(crate::overlay::confirm(
            fl!(loader(), "usage-preview-title"),
            &p.lines,
            (
                fl!(loader(), "action-apply"),
                p.op.as_ref().map(|_| Msg::Confirm),
            ),
            (fl!(loader(), "action-cancel"), Msg::Cancel),
        ));
    }
    state
        .form
        .as_ref()
        .map(|f| add_form(f, &state.data.instances))
}

pub fn header_action(state: &State) -> Element<'_, Msg> {
    st::btn_icon(st::Btn::Primary, st::Icon::Plus, fl!(loader(), "usage-add"))
        .on_press_maybe((!state.busy).then_some(Msg::OpenAdd))
        .into()
}

/// Poll status of one source from the shared snapshot, if the daemon reported it.
fn status_of<'a>(data: &'a Data, id: &str) -> Option<&'a crate::data::UsageQuotas> {
    data.instances
        .iter()
        .flat_map(|i| i.quotas.iter())
        .chain(data.standalone.iter())
        .find(|q| q.usage_id == id)
}

const KIND_W: f32 = 110.0;
const STATUS_W: f32 = 80.0;

pub fn sources_view<'a>(state: &'a State, data: &'a Data) -> Element<'a, Msg> {
    let look = st::look();
    let mut col = column![].spacing(look.gap.max(st::SPACE_S));
    if let Some(e) = &state.data.error {
        col = col.push(st::card(st::muted(fl!(loader(), "load-error", what = e))));
    }
    if state.data.sources.is_empty() {
        return col
            .push(st::card(st::muted(fl!(loader(), "usage-empty"))))
            .into();
    }
    let mut list = column![].spacing(look.row_gap);
    for (i, u) in state.data.sources.iter().enumerate() {
        if i > 0 {
            list = list.push(st::hairline());
        }
        let mut identity = column![st::fit(u.display.as_str(), st::Role::Heading, st::Cut::End)]
            .spacing(2)
            .width(Length::FillPortion(3));
        if u.display != u.id {
            identity = identity.push(st::fit(u.id.as_str(), st::Role::MonoMuted, st::Cut::Middle));
        }
        // Fixed columns so kind, instance and status line up across rows.
        let status = status_of(data, &u.id).map(|q| {
            let tone = match q.status.as_str() {
                "ok" => st::Tone::Ok,
                "stale" | "waiting" | "disabled" => st::Tone::Neutral,
                _ => st::Tone::Warn,
            };
            st::pill(q.status.clone(), tone)
        });
        let line = row![
            identity,
            container(st::pill(u.kind.as_str(), st::Tone::Accent)).width(KIND_W),
            container(u.instance.as_deref().map(|inst| st::fit(
                inst,
                st::Role::Muted,
                st::Cut::Middle
            )))
            .width(Length::FillPortion(2)),
            container(status).width(STATUS_W),
            st::icon_btn(st::Icon::Trash)
                .on_press_maybe((!state.busy).then(|| Msg::AskRemove(u.id.clone()))),
        ]
        .spacing(st::SPACE_M)
        .align_y(Alignment::Center);
        list = list.push(line);
    }
    col.push(st::card(list)).into()
}

pub fn widget_view(state: &State) -> Element<'_, Msg> {
    let look = st::look();
    let groups = provider_groups(&state.data);
    let mut col =
        column![st::muted(fl!(loader(), "usage-widget-scope"))].spacing(look.gap.max(st::SPACE_S));
    if let Some(e) = &state.data.error {
        col = col.push(st::card(st::muted(fl!(loader(), "load-error", what = e))));
    }
    if groups.is_empty() {
        return col
            .push(st::card(st::muted(fl!(loader(), "usage-empty"))))
            .into();
    }
    let total = groups.len();
    let mut list = column![].spacing(look.row_gap);
    for (i, (p, count)) in groups.into_iter().enumerate() {
        if i > 0 {
            list = list.push(st::hairline());
        }
        let hidden = state.data.prefs.hidden.contains(p);
        let provider = p.to_string();
        list = list.push(
            row![
                container(st::fit(
                    p,
                    if hidden {
                        st::Role::Muted
                    } else {
                        st::Role::Heading
                    },
                    st::Cut::End,
                ))
                .width(Length::Fill),
                st::nowrap(st::caption(fl!(
                    loader(),
                    "usage-sources-count",
                    count = count
                ))),
                st::icon_btn(st::Icon::ChevronUp)
                    .on_press_maybe((i > 0).then(|| Msg::Move(provider.clone(), true))),
                st::icon_btn(st::Icon::ChevronDown)
                    .on_press_maybe((i + 1 < total).then(|| Msg::Move(provider.clone(), false))),
                toggler(!hidden)
                    .size(16)
                    .on_toggle(move |on| Msg::Show(provider.clone(), on)),
            ]
            .spacing(st::SPACE_S)
            .align_y(Alignment::Center),
        );
    }
    col.push(st::card(list)).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn form_puts_the_source_in_the_kind_specific_field() {
        let mut form = Form {
            kind: Some(UsageKind::Deepseek),
            id: " ds ".into(),
            source: " DEEPSEEK_KEY ".into(),
            ..Form::default()
        };
        let e = entry_of(&form).unwrap();
        assert_eq!(
            (e.id.as_str(), e.api_key_env.as_deref()),
            ("ds", Some("DEEPSEEK_KEY"))
        );
        assert!(e.db_file.is_none());
        form.kind = Some(UsageKind::OpencodeGo);
        form.source = "  ".into();
        assert!(entry_of(&form).unwrap().db_file.is_none());
        form.kind = Some(UsageKind::Claude);
        form.source = "/ignored".into();
        form.instance = Some("claude-main".into());
        let claude = entry_of(&form).unwrap();
        assert_eq!(claude.instance.as_deref(), Some("claude-main"));
        assert!(claude.api_key_env.is_none() && claude.db_file.is_none());
        form.kind = None;
        assert!(entry_of(&form).is_err());
    }
}

#[cfg(test)]
mod key_tests {
    use super::*;

    #[test]
    fn default_env_name_and_secret_replacement() {
        assert_eq!(
            default_key_env(UsageKind::Openrouter, "or-main"),
            "AGENTDECK_OPENROUTER_OR_MAIN"
        );
        let dir = std::env::temp_dir().join(format!("agentdeck-secret-{}", std::process::id()));
        let paths = Paths::new(dir.clone(), dir.join("state"));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("usage.env"), "# keys\nA=1\nB=2\n").unwrap();
        write_secret(&paths, "A", "new").unwrap();
        let text = std::fs::read_to_string(dir.join("usage.env")).unwrap();
        assert_eq!(text, "# keys\nB=2\nA=new\n");
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(dir.join("usage.env"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        std::fs::remove_dir_all(&dir).ok();
    }
}
