//! Unified Tasks page: active thread checklists and open project backlogs
//! grouped by T3 Code project, with expandable task details, owner actions,
//! Run Mandate Grant/Revoke, Owner Inbox Resolve, and collapsible history.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::time::{SystemTime, UNIX_EPOCH};

use agentdeck_core::tasks::{ClosedKind, Task};
use agentdeck_core::thread_state::{Report, RunMandate, RunPhase, ThreadState};
use i18n_embed_fl::fl;
use iced::widget::{Space, button, column, container, pick_list, row, text_input, toggler};
use iced::{Alignment, Element, Length};

use crate::app::Message;
use crate::data::{CoordRow, Data};
use crate::i18n::loader;
use crate::style as st;

const STALE_RUNNING_SECS: i64 = 2 * 3600;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectChoice {
    pub id: String,
    pub title: String,
}

impl fmt::Display for ProjectChoice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.title)
    }
}

#[derive(Debug, Clone, Default)]
pub struct AddTaskForm {
    pub seq: u64,
    pub project: Option<ProjectChoice>,
    pub project_fallback: String,
    pub title: String,
    pub pr: String,
    pub body: String,
    pub error: Option<String>,
    pub saving: bool,
}

#[derive(Debug, Clone, Default)]
pub struct UiState {
    /// `None` = all projects; `Some(project_id)` = single project filter.
    pub selected_project: Option<String>,
    pub show_completed: bool,
    pub show_history: bool,
    pub expanded_task: Option<u64>,
    pub close_note: String,
    pub adding: Option<AddTaskForm>,
    pub next_add_seq: u64,
}

#[derive(Debug, Clone)]
pub enum Msg {
    SelectProject(Option<String>),
    ToggleCompleted(bool),
    ToggleHistory,
    ToggleTask(u64),
    NoteInput(String),
    OpenAdd,
    CancelAdd,
    AddProject(ProjectChoice),
    AddProjectFallback(String),
    AddTitle(String),
    AddPr(String),
    AddBody(String),
    SubmitAdd,
    AddDone {
        seq: u64,
        result: Result<(), String>,
    },
    CloseTask {
        id: u64,
        reject: bool,
    },
    ReturnTask(u64),
    ReturnAllOpen(String),
    ReopenTask(u64),
    MoveProject {
        id: u64,
        project: ProjectChoice,
    },
}

/// Fluent wraps placeables in bidi isolates; strip them so exact-text
/// matching (headless tests, assistive readers of the plain string) works.
fn plain(s: String) -> String {
    s.chars()
        .filter(|c| !matches!(c, '\u{2068}' | '\u{2069}'))
        .collect()
}

fn now_epoch_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Minimal UTC RFC3339 parser (`YYYY-MM-DDTHH:MM:SSZ`) for stale detection.
fn parse_utc_epoch(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() < 19 || b[4] != b'-' || b[7] != b'-' || b[13] != b':' || b[16] != b':' {
        return None;
    }
    let p = |r: std::ops::Range<usize>| std::str::from_utf8(&b[r]).ok()?.parse::<i64>().ok();
    let (y, m, d, h, mi, se) = (
        p(0..4)?,
        p(5..7)?,
        p(8..10)?,
        p(11..13)?,
        p(14..16)?,
        p(17..19)?,
    );
    let y_adj = y - i64::from(m <= 2);
    let era = y_adj.div_euclid(400);
    let yoe = y_adj - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400 + h * 3_600 + mi * 60 + se)
}

fn is_checklist_stale(tasks: &[&Task], now_secs: i64) -> bool {
    tasks.iter().any(|t| {
        t.status == "running"
            && parse_utc_epoch(&t.updated)
                .is_some_and(|ts| now_secs.saturating_sub(ts) > STALE_RUNNING_SECS)
    })
}

fn status_key(status: &str, closed: Option<&ClosedKind>) -> (&'static str, st::Tone) {
    match status {
        "closed" => match closed {
            Some(ClosedKind::Rejected) => ("coord-status-rejected", st::Tone::Neutral),
            _ => ("coord-status-done", st::Tone::Ok),
        },
        "done" => ("coord-status-done", st::Tone::Ok),
        "rejected" => ("coord-status-rejected", st::Tone::Neutral),
        "running" => ("coord-status-running", st::Tone::Accent),
        "review" => ("coord-status-review", st::Tone::Warn),
        "blocked" => ("coord-status-blocked", st::Tone::Danger),
        "backlog" => ("coord-status-backlog", st::Tone::Neutral),
        _ => ("coord-status-todo", st::Tone::Neutral),
    }
}

fn status_pill<'a>(status: &str, closed: Option<&ClosedKind>) -> Element<'a, Message> {
    let (key, tone) = status_key(status, closed);
    st::pill(loader().get(key), tone)
}

fn phase_pill<'a>(state: &ThreadState) -> Element<'a, Message> {
    let (label, tone) = match state.phase {
        RunPhase::Intake => (fl!(loader(), "coord-phase-intake"), st::Tone::Neutral),
        RunPhase::Running => (fl!(loader(), "coord-phase-running"), st::Tone::Accent),
        RunPhase::SleepingForQuota => (
            plain(fl!(
                loader(),
                "coord-phase-sleeping",
                until = state.sleep_until.as_deref().unwrap_or("—")
            )),
            st::Tone::Warn,
        ),
        RunPhase::Completed => (fl!(loader(), "coord-phase-completed"), st::Tone::Ok),
    };
    st::pill(label, tone)
}

/// Header actions for the Tasks page: Completed toggler + Add task button.
pub fn header_actions(ui: &UiState) -> Element<'_, Msg> {
    row![
        st::nowrap(st::caption(fl!(loader(), "tasks-show-completed"))),
        toggler(ui.show_completed)
            .size(16)
            .on_toggle(Msg::ToggleCompleted),
        st::btn_icon(st::Btn::Primary, st::Icon::Plus, fl!(loader(), "tasks-add"))
            .on_press(Msg::OpenAdd),
    ]
    .spacing(st::SPACE_S)
    .align_y(Alignment::Center)
    .into()
}

/// `2026-11-16T09:05:00Z` as `2026-11-16 09:05 UTC`.
fn stamp(s: &str) -> String {
    match (s.get(..10), s.get(11..16)) {
        (Some(d), Some(t)) => format!("{d} {t} UTC"),
        _ => s.to_string(),
    }
}

fn project_choices(data: &Data) -> Vec<ProjectChoice> {
    if !data.t3_projects.is_empty() {
        return data
            .t3_projects
            .iter()
            .map(|p| ProjectChoice {
                id: p.id.clone(),
                title: p.title.clone(),
            })
            .collect();
    }
    let mut map: BTreeMap<String, String> = BTreeMap::new();
    for t in &data.tasks {
        map.entry(t.project_id.clone())
            .or_insert_with(|| t.project_name.clone());
    }
    for c in &data.coordinators {
        if let Some(pid) = c.project_id.as_ref() {
            map.entry(pid.clone())
                .or_insert_with(|| c.project_name.clone().unwrap_or_else(|| pid.clone()));
        }
    }
    let mut out: Vec<ProjectChoice> = map
        .into_iter()
        .map(|(id, title)| ProjectChoice { id, title })
        .collect();
    out.sort_by_key(|a| a.title.to_lowercase());
    out
}

fn reports_card(reports: &[Report]) -> Element<'_, Message> {
    let mut col = column![st::heading(fl!(loader(), "coord-reports"))].spacing(st::SPACE_S);
    for r in reports {
        let changes: Vec<String> = r
            .changes
            .iter()
            .map(|c| format!("{} — {}", c.title, loader().get(status_key(&c.to, None).0)))
            .collect();
        col = col.push(
            column![
                row![
                    container(st::fit(r.goal.as_str(), st::Role::Body, st::Cut::End))
                        .width(Length::Fill),
                    st::nowrap(st::caption(format!("{}/{}", r.done, r.total))),
                    st::nowrap(st::caption(stamp(&r.at))),
                ]
                .spacing(st::SPACE_S)
                .align_y(Alignment::Center),
                st::fit(changes.join("; "), st::Role::Muted, st::Cut::End),
            ]
            .spacing(2),
        );
    }
    st::card(col)
}

fn list_or_any(items: &[String]) -> String {
    if items.is_empty() {
        loader().get("coord-mandate-any")
    } else {
        items.join(", ")
    }
}

fn mandate_block<'a>(
    phase: &RunPhase,
    thread: &'a str,
    mandate: Option<&'a RunMandate>,
) -> Option<Element<'a, Message>> {
    let m = mandate?;
    let mut col = column![st::caption(fl!(loader(), "coord-mandate"))].spacing(4);
    let (state, tone) = if m.owner_granted {
        (fl!(loader(), "coord-mandate-granted"), st::Tone::Ok)
    } else if m.revoked {
        // Not a pending request; Grant stays available to undo the revoke.
        (fl!(loader(), "coord-mandate-revoked"), st::Tone::Neutral)
    } else {
        (fl!(loader(), "coord-mandate-pending"), st::Tone::Warn)
    };
    let mut status = row![st::pill(state, tone), Space::new().width(Length::Fill)]
        .spacing(st::SPACE_S)
        .align_y(Alignment::Center);
    if m.owner_granted {
        status = status.push(
            st::btn(st::Btn::Quiet, fl!(loader(), "coord-revoke")).on_press(
                Message::CoordMandate {
                    thread: thread.to_string(),
                    expected: m.clone(),
                    grant: false,
                },
            ),
        );
    } else if !matches!(phase, RunPhase::Completed) {
        status = status.push(
            st::btn(st::Btn::Quiet, fl!(loader(), "coord-grant")).on_press(Message::CoordMandate {
                thread: thread.to_string(),
                expected: m.clone(),
                grant: true,
            }),
        );
    }
    col = col.push(status);
    for (label, value) in [
        (fl!(loader(), "coord-mandate-project"), m.project.clone()),
        (
            fl!(loader(), "coord-mandate-hosts"),
            list_or_any(&m.allowed_hosts),
        ),
        (
            fl!(loader(), "coord-mandate-apps"),
            list_or_any(&m.allowed_apps),
        ),
        (
            fl!(loader(), "coord-mandate-releases"),
            if m.allow_releases {
                loader().get("coord-mandate-releases-allowed")
            } else {
                loader().get("coord-mandate-releases-blocked")
            },
        ),
    ] {
        col = col.push(
            row![
                container(st::caption(label)).width(96),
                st::fit(value, st::Role::Body, st::Cut::End),
            ]
            .spacing(st::SPACE_S)
            .align_y(Alignment::Center),
        );
    }
    col = col.push(st::mono_muted(plain(fl!(
        loader(),
        "coord-mandate-caps",
        fix = m.fix_forward_max,
        rev = m.review_rounds_max
    ))));
    if !m.notes.is_empty() {
        col = col.push(
            row![
                container(st::caption(fl!(loader(), "coord-mandate-notes"))).width(96),
                st::fit(m.notes.clone(), st::Role::Body, st::Cut::End),
            ]
            .spacing(st::SPACE_S)
            .align_y(Alignment::Center),
        );
    }
    Some(col.into())
}

fn inbox_block<'a>(thread: &'a str, state: &'a ThreadState) -> Option<Element<'a, Message>> {
    let open: Vec<_> = state.owner_inbox.iter().filter(|i| !i.resolved).collect();
    if open.is_empty() {
        return None;
    }
    let mut col = column![st::caption(fl!(loader(), "coord-inbox"))].spacing(4);
    for item in open {
        let mut text =
            column![st::fit(item.title.as_str(), st::Role::Body, st::Cut::End)].spacing(2);
        if !item.reason.is_empty() {
            text = text.push(st::fit(item.reason.as_str(), st::Role::Muted, st::Cut::End));
        }
        if !item.action.is_empty() {
            text = text.push(st::fit(item.action.as_str(), st::Role::Muted, st::Cut::End));
        }
        if !item.blocked_items.is_empty() {
            text = text.push(st::mono_muted(plain(fl!(
                loader(),
                "coord-inbox-blocks",
                items = item.blocked_items.join(", ")
            ))));
        }
        col = col.push(
            row![
                text.width(Length::Fill),
                st::btn(st::Btn::Quiet, fl!(loader(), "coord-resolve")).on_press(
                    Message::CoordResolve {
                        thread: thread.to_string(),
                        item: item.id.clone(),
                    }
                ),
            ]
            .spacing(st::SPACE_S)
            .align_y(Alignment::Center),
        );
    }
    Some(col.into())
}

fn assumptions_block(state: &ThreadState) -> Option<Element<'_, Message>> {
    if state.assumptions.is_empty() {
        return None;
    }
    let mut col = column![st::caption(fl!(loader(), "coord-assumptions"))].spacing(4);
    for a in &state.assumptions {
        let mut text =
            column![st::fit(a.decision.as_str(), st::Role::Body, st::Cut::End)].spacing(2);
        if !a.rationale.is_empty() {
            text = text.push(st::fit(a.rationale.as_str(), st::Role::Muted, st::Cut::End));
        }
        if !a.revert_hint.is_empty() {
            text = text.push(st::mono_muted(plain(fl!(
                loader(),
                "coord-assumption-revert",
                hint = a.revert_hint.clone()
            ))));
        }
        col = col.push(text);
    }
    Some(col.into())
}

fn task_row<'a>(
    task: &'a Task,
    in_checklist: bool,
    foreign_project_badge: Option<&'a str>,
    ui: &'a UiState,
    choices: &[ProjectChoice],
) -> Element<'a, Message> {
    let expanded = ui.expanded_task == Some(task.id);
    let closed_kind = task.closed.as_ref().map(|c| &c.kind);

    let mut header = row![].spacing(st::SPACE_S).align_y(Alignment::Center);
    if in_checklist || task.is_closed() {
        header = header.push(container(status_pill(&task.status, closed_kind)).width(92));
    }
    header = header.push(st::nowrap(st::mono_muted(task.code())).width(52));
    if !task.pr.is_empty() {
        header = header.push(st::pill(task.pr.as_str(), st::Tone::Accent));
    }
    if let Some(proj) = foreign_project_badge {
        header = header.push(st::pill(proj, st::Tone::Warn));
    }
    header = header.push(
        container(st::fit(task.title.as_str(), st::Role::Body, st::Cut::End)).width(Length::Fill),
    );
    if !in_checklist {
        for l in task.labels.iter().take(3) {
            header = header.push(st::pill(l.as_str(), st::Tone::Neutral));
        }
    }

    let mut summary = column![header].spacing(2);
    if !task.note.is_empty() {
        summary = summary.push(st::fit(task.note.as_str(), st::Role::Muted, st::Cut::End));
    }

    let toggle_row = button(summary)
        .width(Length::Fill)
        .padding([4, 6])
        .style(st::row_style)
        .on_press(Message::Tasks(Msg::ToggleTask(task.id)));

    if !expanded {
        return toggle_row.into();
    }

    let mut detail = column![].spacing(6);
    if !task.body.is_empty() {
        detail = detail.push(st::muted(task.body.as_str()));
    }
    if !task.close_when.is_empty() {
        detail = detail.push(
            row![
                st::nowrap(st::caption(fl!(loader(), "tasks-close-when"))),
                st::fit(task.close_when.as_str(), st::Role::Muted, st::Cut::End),
            ]
            .spacing(st::SPACE_S)
            .align_y(Alignment::Center),
        );
    }
    if !task.links.is_empty() {
        detail = detail.push(st::fit(
            task.links.join("  "),
            st::Role::MonoMuted,
            st::Cut::End,
        ));
    }
    if !task.labels.is_empty() {
        let mut pills = row![].spacing(4);
        for l in &task.labels {
            pills = pills.push(st::pill(l.as_str(), st::Tone::Neutral));
        }
        detail = detail.push(pills.wrap());
    }
    if let Some(c) = &task.closed {
        let summary_text = if !c.pr.is_empty() {
            format!("{} · {} ({})", c.pr, c.sha, stamp(&c.at))
        } else if !c.reason.is_empty() {
            format!("{} ({})", c.reason, stamp(&c.at))
        } else {
            format!("{} ({})", c.evidence, stamp(&c.at))
        };
        detail = detail.push(st::mono_muted(summary_text));
    }
    if !task.history.is_empty() {
        let start = task.history.len().saturating_sub(5);
        for h in &task.history[start..] {
            detail = detail.push(st::fit(
                format!("{} · {}", stamp(&h.at), h.text),
                st::Role::MonoMuted,
                st::Cut::End,
            ));
        }
    }

    if task.is_open() {
        detail = detail.push(st::caption(fl!(loader(), "tasks-owner-close-hint")));
        detail = detail.push(
            text_input(&fl!(loader(), "tasks-note-placeholder"), &ui.close_note)
                .on_input(|s| Message::Tasks(Msg::NoteInput(s)))
                .size(12)
                .padding([5, 8]),
        );
        let mut actions = row![
            st::btn(st::Btn::Quiet, fl!(loader(), "tasks-done")).on_press(Message::Tasks(
                Msg::CloseTask {
                    id: task.id,
                    reject: false,
                }
            )),
            st::btn(st::Btn::Quiet, fl!(loader(), "tasks-reject")).on_press(Message::Tasks(
                Msg::CloseTask {
                    id: task.id,
                    reject: true,
                }
            )),
        ]
        .spacing(st::SPACE_S)
        .align_y(Alignment::Center);
        if task.owner_thread.is_some() {
            actions = actions.push(
                st::btn(st::Btn::Quiet, fl!(loader(), "tasks-return"))
                    .on_press(Message::Tasks(Msg::ReturnTask(task.id))),
            );
        }
        if choices.len() > 1 {
            let current = choices.iter().find(|c| c.id == task.project_id).cloned();
            let tid = task.id;
            actions = actions.push(
                pick_list(choices.to_vec(), current, move |project| {
                    Message::Tasks(Msg::MoveProject { id: tid, project })
                })
                .placeholder(fl!(loader(), "tasks-move-project"))
                .text_size(12)
                .padding([4, 8]),
            );
        }
        detail = detail.push(actions.wrap());
    } else {
        detail = detail.push(
            st::btn(st::Btn::Quiet, fl!(loader(), "tasks-reopen"))
                .on_press(Message::Tasks(Msg::ReopenTask(task.id))),
        );
    }

    column![
        toggle_row,
        container(detail).padding([4, 10]),
        st::hairline(),
    ]
    .spacing(4)
    .into()
}

fn checklist_card<'a>(
    c: &'a CoordRow,
    checklist_project_id: &str,
    tasks: &[&'a Task],
    ui: &'a UiState,
    choices: &[ProjectChoice],
    now_secs: i64,
) -> Element<'a, Message> {
    let total = tasks.len();
    let done = tasks.iter().filter(|t| t.is_closed()).count();
    let open_count = total.saturating_sub(done);
    let name = c.title.clone().unwrap_or_else(|| c.thread.clone());
    let mut head =
        row![container(st::fit(name, st::Role::Heading, st::Cut::End)).width(Length::Fill)]
            .spacing(st::SPACE_S)
            .align_y(Alignment::Center);
    head = head.push(st::pill(
        format!("{done}/{total}"),
        if open_count == 0 {
            st::Tone::Ok
        } else {
            st::Tone::Accent
        },
    ));
    if open_count > 0 {
        head = head.push(
            st::btn(st::Btn::Quiet, fl!(loader(), "tasks-return-all"))
                .on_press(Message::Tasks(Msg::ReturnAllOpen(c.thread.clone()))),
        );
    }
    head = head.push(st::nowrap(st::caption(stamp(&c.state.updated))));

    let mut strip = row![phase_pill(&c.state)]
        .spacing(st::SPACE_S)
        .align_y(Alignment::Center);
    let open_inbox = c.state.open_inbox_count();
    if open_inbox > 0 {
        strip = strip.push(st::pill(
            plain(fl!(loader(), "coord-inbox-badge", count = open_inbox)),
            st::Tone::Warn,
        ));
    }
    if c.state.state_stale() {
        strip = strip.push(st::pill(fl!(loader(), "coord-stale"), st::Tone::Danger));
    }
    if is_checklist_stale(tasks, now_secs) {
        strip = strip.push(st::pill(fl!(loader(), "tasks-stale"), st::Tone::Warn));
    }

    let mut col = column![head, strip.wrap()].spacing(st::SPACE_S);
    if let Some(goal) = c.state.state.lines().next().filter(|g| !g.is_empty()) {
        col = col.push(st::muted(goal));
    }
    if total > 0 {
        col = col.push(st::progress(done as f32 * 100.0 / total as f32).length(Length::Fill));
    }
    if let Some(mandate) = mandate_block(&c.state.phase, &c.thread, c.state.mandate.as_ref()) {
        col = col.push(mandate);
    }
    if let Some(inbox) = inbox_block(&c.thread, &c.state) {
        col = col.push(inbox);
    }
    if let Some(assumptions) = assumptions_block(&c.state) {
        col = col.push(assumptions);
    }

    // Show open tasks first, then closed tasks of this checklist.
    let mut ordered: Vec<&Task> = tasks.to_vec();
    ordered.sort_by_key(|t| (t.is_closed(), t.id));
    for t in ordered {
        let foreign = (t.project_id != checklist_project_id).then_some(t.project_name.as_str());
        col = col.push(task_row(t, true, foreign, ui, choices));
    }
    st::card(col)
}

/// Compact attention card for a thread with 0 tasks that still has a pending
/// Run Mandate or open Owner Inbox items (Q4).
fn attention_card<'a>(c: &'a CoordRow) -> Element<'a, Message> {
    let name = c.title.clone().unwrap_or_else(|| c.thread.clone());
    let mut head =
        row![container(st::fit(name, st::Role::Heading, st::Cut::End)).width(Length::Fill)]
            .spacing(st::SPACE_S)
            .align_y(Alignment::Center);
    if let Some(pname) = c.project_name.as_deref() {
        head = head.push(st::pill(pname, st::Tone::Neutral));
    }
    head = head.push(phase_pill(&c.state));
    let mut col = column![head].spacing(st::SPACE_S);
    if let Some(mandate) = mandate_block(&c.state.phase, &c.thread, c.state.mandate.as_ref()) {
        col = col.push(mandate);
    }
    if let Some(inbox) = inbox_block(&c.thread, &c.state) {
        col = col.push(inbox);
    }
    st::card(col)
}

fn add_task_card<'a>(form: &'a AddTaskForm, choices: &[ProjectChoice]) -> Element<'a, Message> {
    let mut col = column![st::heading(fl!(loader(), "tasks-add"))].spacing(st::SPACE_S);
    let project_picker: Element<'a, Message> = if !choices.is_empty() {
        pick_list(choices.to_vec(), form.project.clone(), |p| {
            Message::Tasks(Msg::AddProject(p))
        })
        .placeholder(fl!(loader(), "tasks-move-project"))
        .text_size(13)
        .padding([6, 10])
        .width(Length::Fill)
        .into()
    } else {
        text_input(&fl!(loader(), "tasks-move-project"), &form.project_fallback)
            .on_input(|s| Message::Tasks(Msg::AddProjectFallback(s)))
            .size(13)
            .padding([6, 10])
            .into()
    };
    col = col.push(project_picker);
    col = col.push(
        text_input(&fl!(loader(), "tasks-form-title"), &form.title)
            .on_input(|s| Message::Tasks(Msg::AddTitle(s)))
            .on_submit(Message::Tasks(Msg::SubmitAdd))
            .size(13)
            .padding([6, 10]),
    );
    col = col.push(
        text_input(&fl!(loader(), "tasks-form-pr"), &form.pr)
            .on_input(|s| Message::Tasks(Msg::AddPr(s)))
            .size(12)
            .padding([5, 10]),
    );
    col = col.push(
        text_input(&fl!(loader(), "tasks-form-body"), &form.body)
            .on_input(|s| Message::Tasks(Msg::AddBody(s)))
            .size(12)
            .padding([5, 10]),
    );
    if let Some(err) = form.error.as_deref() {
        col = col.push(st::caption(err).style(|t| iced::widget::text::Style {
            color: Some(st::colors(t).danger),
        }));
    }
    let can_save = !form.saving
        && !form.title.trim().is_empty()
        && (form.project.is_some() || !form.project_fallback.trim().is_empty());
    let mut save_btn = st::btn(st::Btn::Primary, fl!(loader(), "tasks-form-save"));
    if can_save {
        save_btn = save_btn.on_press(Message::Tasks(Msg::SubmitAdd));
    }
    col = col.push(
        row![
            save_btn,
            st::btn(st::Btn::Quiet, fl!(loader(), "tasks-form-cancel"))
                .on_press(Message::Tasks(Msg::CancelAdd)),
        ]
        .spacing(st::SPACE_S),
    );
    st::card(col)
}

fn needs_attention(c: &CoordRow) -> bool {
    if c.deleted {
        return false;
    }
    // A granted mandate stays revocable; an ungranted one is a pending
    // request unless the owner revoked it or the run completed.
    let actionable_mandate = c.state.mandate.as_ref().is_some_and(|m| {
        m.owner_granted || (!m.revoked && !matches!(c.state.phase, RunPhase::Completed))
    });
    actionable_mandate || c.state.open_inbox_count() > 0
}

pub fn view<'a>(data: &'a Data, ui: &'a UiState) -> Element<'a, Message> {
    let look = st::look();
    let choices = project_choices(data);
    let now_secs = now_epoch_secs();

    // Index tasks by owner_thread.
    let mut tasks_by_thread: BTreeMap<&str, Vec<&Task>> = BTreeMap::new();
    for t in &data.tasks {
        if let Some(tid) = t.owner_thread.as_deref() {
            tasks_by_thread.entry(tid).or_default().push(t);
        }
    }

    // Separate threads:
    // - empty-checklist threads that still need owner attention
    //   (Mandate / Inbox)
    // - active checklists (non-deleted, >= 1 open task)
    // - completed checklists (non-deleted, 0 open tasks, >= 1 closed task)
    let mut attention_threads: Vec<&CoordRow> = Vec::new();
    let mut active_by_project: BTreeMap<String, Vec<(&CoordRow, Vec<&Task>)>> = BTreeMap::new();
    let mut completed_by_project: BTreeMap<String, Vec<(&CoordRow, Vec<&Task>)>> = BTreeMap::new();
    let mut project_names: BTreeMap<String, String> = BTreeMap::new();
    let mut shown_open_ids: BTreeSet<u64> = BTreeSet::new();
    let mut shown_closed_ids: BTreeSet<u64> = BTreeSet::new();

    for c in &data.coordinators {
        if c.deleted {
            continue;
        }
        let tlist = tasks_by_thread
            .get(c.thread.as_str())
            .cloned()
            .unwrap_or_default();
        if tlist.is_empty() {
            if needs_attention(c) {
                attention_threads.push(c);
            }
            continue;
        }
        let has_open = tlist.iter().any(|t| t.is_open());
        let pid = c
            .project_id
            .clone()
            .unwrap_or_else(|| "unassigned".to_string());
        let pname = c
            .project_name
            .clone()
            .unwrap_or_else(|| fl!(loader(), "tasks-unassigned"));
        project_names.entry(pid.clone()).or_insert(pname);
        if has_open {
            for t in &tlist {
                if t.is_open() {
                    shown_open_ids.insert(t.id);
                } else if t.is_closed() {
                    shown_closed_ids.insert(t.id);
                }
            }
            active_by_project.entry(pid).or_default().push((c, tlist));
        } else if ui.show_completed {
            for t in &tlist {
                shown_closed_ids.insert(t.id);
            }
            completed_by_project
                .entry(pid)
                .or_default()
                .push((c, tlist));
        } else if needs_attention(c) {
            attention_threads.push(c);
        }
    }

    let mut backlog_by_project: BTreeMap<String, Vec<&Task>> = BTreeMap::new();
    let mut closed_by_project: BTreeMap<String, Vec<&Task>> = BTreeMap::new();
    for t in &data.tasks {
        project_names
            .entry(t.project_id.clone())
            .or_insert_with(|| t.project_name.clone());
        if t.is_backlog() || (t.is_open() && !shown_open_ids.contains(&t.id)) {
            backlog_by_project
                .entry(t.project_id.clone())
                .or_default()
                .push(t);
        } else if ui.show_completed && t.is_closed() && !shown_closed_ids.contains(&t.id) {
            closed_by_project
                .entry(t.project_id.clone())
                .or_default()
                .push(t);
        }
    }

    // Collect every project that has anything to display under current toggle.
    let mut visible_projects: Vec<(String, String)> = project_names
        .into_iter()
        .filter(|(pid, _)| {
            active_by_project.contains_key(pid)
                || backlog_by_project.contains_key(pid)
                || (ui.show_completed
                    && (completed_by_project.contains_key(pid)
                        || closed_by_project.contains_key(pid)))
        })
        .collect();
    visible_projects.sort_by(|a, b| {
        let a_un = a.0 == "unassigned";
        let b_un = b.0 == "unassigned";
        a_un.cmp(&b_un)
            .then_with(|| a.1.to_lowercase().cmp(&b.1.to_lowercase()))
    });

    let mut col = column![].spacing(look.gap.max(st::SPACE_S));

    if let Some(err) = data.tasks_error.as_deref() {
        let err = if err == crate::data::TASKS_MIGRATION_PENDING {
            fl!(loader(), "tasks-migration-pending")
        } else {
            err.to_string()
        };
        col = col.push(st::card(st::caption(err).style(|t| {
            iced::widget::text::Style {
                color: Some(st::colors(t).danger),
            }
        })));
    }

    if let Some(form) = ui.adding.as_ref() {
        col = col.push(add_task_card(form, &choices));
    }

    // Project filter pills.
    if !visible_projects.is_empty() {
        let mut pills = row![].spacing(st::SPACE_S).align_y(Alignment::Center);
        let all_btn = st::btn(
            if ui.selected_project.is_none() {
                st::Btn::Primary
            } else {
                st::Btn::Quiet
            },
            fl!(loader(), "tasks-all-projects"),
        )
        .on_press(Message::Tasks(Msg::SelectProject(None)));
        pills = pills.push(all_btn);
        for (pid, pname) in &visible_projects {
            let active_n: usize = active_by_project
                .get(pid)
                .map(|v| {
                    v.iter()
                        .flat_map(|(_, ts)| ts.iter())
                        .filter(|t| t.is_open())
                        .count()
                })
                .unwrap_or(0);
            let backlog_n = backlog_by_project.get(pid).map(Vec::len).unwrap_or(0);
            let selected = ui.selected_project.as_deref() == Some(pid.as_str());
            let label = format!("{pname} ({})", active_n + backlog_n);
            pills = pills.push(
                st::btn(
                    if selected {
                        st::Btn::Primary
                    } else {
                        st::Btn::Quiet
                    },
                    label,
                )
                .on_press(Message::Tasks(Msg::SelectProject(Some(pid.clone())))),
            );
        }
        col = col.push(pills.wrap());
    }

    // Attention strip for checklist-less threads needing owner action.
    if !attention_threads.is_empty() {
        col = col.push(st::caption(fl!(loader(), "tasks-attention")));
        for c in attention_threads {
            col = col.push(attention_card(c));
        }
    }

    let mut rendered_any = false;
    for (pid, pname) in &visible_projects {
        if ui
            .selected_project
            .as_deref()
            .is_some_and(|sel| sel != pid.as_str())
        {
            continue;
        }
        rendered_any = true;
        let active_lists = active_by_project.get(pid);
        let completed_lists = completed_by_project.get(pid);
        let backlog_items = backlog_by_project.get(pid);
        let closed_items = closed_by_project.get(pid);

        let active_open_count: usize = active_lists
            .map(|v| {
                v.iter()
                    .flat_map(|(_, ts)| ts.iter())
                    .filter(|t| t.is_open())
                    .count()
            })
            .unwrap_or(0);
        let backlog_count = backlog_items.map(Vec::len).unwrap_or(0);

        let section_head = row![
            container(st::fit(pname.clone(), st::Role::Heading, st::Cut::End)).width(Length::Fill),
            st::nowrap(st::caption(plain(fl!(
                loader(),
                "tasks-project-counts",
                active = active_open_count,
                backlog = backlog_count
            )))),
        ]
        .spacing(st::SPACE_S)
        .align_y(Alignment::Center);
        col = col.push(section_head);

        if let Some(lists) = active_lists {
            for (c, ts) in lists {
                col = col.push(checklist_card(c, pid, ts, ui, &choices, now_secs));
            }
        }

        if let Some(items) = backlog_items
            && !items.is_empty()
        {
            let heading = plain(fl!(loader(), "tasks-backlog", count = items.len()));
            let mut card_col = column![st::heading(heading)].spacing(4);
            for t in items {
                card_col = card_col.push(task_row(t, false, None, ui, &choices));
            }
            col = col.push(st::card(card_col));
        }

        if ui.show_completed {
            if let Some(lists) = completed_lists
                && !lists.is_empty()
            {
                col = col.push(st::caption(fl!(loader(), "tasks-completed-checklists")));
                for (c, ts) in lists {
                    col = col.push(checklist_card(c, pid, ts, ui, &choices, now_secs));
                }
            }
            if let Some(items) = closed_items
                && !items.is_empty()
            {
                let heading = plain(fl!(loader(), "tasks-closed", count = items.len()));
                let mut card_col = column![st::heading(heading)].spacing(4);
                for t in items.iter().rev().take(30) {
                    card_col = card_col.push(task_row(t, false, None, ui, &choices));
                }
                col = col.push(st::card(card_col));
            }
        }
    }

    if !rendered_any && ui.adding.is_none() && data.tasks_error.is_none() {
        col = col.push(st::card(st::muted(fl!(loader(), "coord-empty"))));
    }

    // Collapsible change history at the bottom (Q15).
    if !data.reports.is_empty() {
        let label = plain(fl!(
            loader(),
            "tasks-history-toggle",
            count = data.reports.len()
        ));
        col = col.push(st::btn(st::Btn::Quiet, label).on_press(Message::Tasks(Msg::ToggleHistory)));
        if ui.show_history {
            col = col.push(reports_card(&data.reports));
        }
    }

    col.into()
}
