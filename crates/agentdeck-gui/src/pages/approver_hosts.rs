use agentdeck_core::approver_relay::{self, Host};
use i18n_embed_fl::fl;
use iced::widget::{column, pick_list, row, text_input};
use iced::{Alignment, Element, Length, Task};

use crate::{i18n::loader, style as st};

#[derive(Default)]
pub struct State {
    hosts: Option<Vec<Host>>,
    selected: Option<String>,
    password: String,
    busy: bool,
    error: Option<String>,
}

impl State {
    pub(crate) fn discard_draft(&mut self) {
        self.password.clear();
        self.error = None;
    }

    fn host(&self) -> Option<&Host> {
        let name = self.selected.as_deref()?;
        self.hosts.as_ref()?.iter().find(|host| host.name == name)
    }
}

#[derive(Clone)]
pub enum Msg {
    Load,
    Select(String),
    Password(String),
    Save,
    Clear,
    Done(Result<Vec<Host>, String>),
}

impl std::fmt::Debug for Msg {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Approver sudo password settings")
    }
}

fn run(
    state: &mut State,
    work: impl FnOnce() -> anyhow::Result<Vec<Host>> + Send + 'static,
) -> Task<Msg> {
    state.busy = true;
    state.error = None;
    Task::perform(
        async move {
            tokio::task::spawn_blocking(work)
                .await
                .map_err(|err| err.to_string())?
                .map_err(|err| format!("{err:#}"))
        },
        Msg::Done,
    )
}

pub fn update(state: &mut State, msg: Msg) -> Task<Msg> {
    if state.busy && !matches!(msg, Msg::Done(_)) {
        return Task::none();
    }
    match msg {
        Msg::Load => return run(state, approver_relay::hosts),
        Msg::Select(name) => {
            state.discard_draft();
            state.selected = Some(name);
        }
        Msg::Password(value) => state.password = value,
        Msg::Save | Msg::Clear => {
            let clear = matches!(msg, Msg::Clear);
            if let Some(host) = state.host().cloned() {
                if clear && host.sudo_password_set {
                    return run(state, move || approver_relay::set_sudo_password(&host, ""));
                }
                if !clear && !state.password.is_empty() {
                    let password = state.password.clone();
                    return run(state, move || {
                        approver_relay::set_sudo_password(&host, &password)
                    });
                }
            }
        }
        Msg::Done(result) => {
            state.busy = false;
            match result {
                Ok(hosts) => {
                    state.hosts = Some(hosts);
                    if state.host().is_none() {
                        state.selected = None;
                    }
                    state.discard_draft();
                }
                Err(error) => state.error = Some(error),
            }
        }
    }
    Task::none()
}

pub fn view(state: &State) -> Element<'_, Msg> {
    let load_label = if state.hosts.is_some() {
        fl!(loader(), "approver-relay-refresh")
    } else {
        fl!(loader(), "approver-relay-open")
    };
    let mut content = column![
        row![
            st::body(fl!(loader(), "approver-relay-sudo-password")).width(Length::Fill),
            st::btn(st::Btn::Quiet, load_label).on_press_maybe((!state.busy).then_some(Msg::Load))
        ]
        .spacing(st::SPACE_S)
        .align_y(Alignment::Center),
        st::muted(fl!(loader(), "approver-relay-host-source")),
    ]
    .spacing(st::SPACE_S);

    if let Some(hosts) = &state.hosts {
        if hosts.is_empty() {
            content = content.push(st::muted(fl!(loader(), "approver-relay-no-hosts")));
        } else {
            content = content.push(
                pick_list(
                    hosts
                        .iter()
                        .map(|host| host.name.clone())
                        .collect::<Vec<_>>(),
                    state.selected.as_ref(),
                    Msg::Select,
                )
                .placeholder(fl!(loader(), "approver-relay-choose-host"))
                .text_size(st::look().body)
                .width(Length::Fill),
            );
        }
    }
    if let Some(host) = state.host() {
        let (address, user, port) = &host.endpoint;
        let placeholder = if host.sudo_password_set {
            fl!(loader(), "approver-relay-secret-saved")
        } else {
            fl!(loader(), "approver-relay-secret-missing")
        };
        content = content
            .push(st::muted(format!("{user}@{address} · {port}")))
            .push(
                text_input(&placeholder, &state.password)
                    .secure(true)
                    .on_input_maybe((!state.busy).then_some(Msg::Password))
                    .on_submit(Msg::Save)
                    .size(st::look().body)
                    .width(Length::Fill),
            )
            .push(
                row![
                    st::btn(st::Btn::Quiet, fl!(loader(), "approver-relay-clear-secret"))
                        .on_press_maybe(
                            (!state.busy && host.sudo_password_set).then_some(Msg::Clear)
                        ),
                    iced::widget::Space::new().width(Length::Fill),
                    st::btn(st::Btn::Primary, fl!(loader(), "settings-save")).on_press_maybe(
                        (!state.busy && !state.password.is_empty()).then_some(Msg::Save)
                    ),
                ]
                .align_y(Alignment::Center)
                .spacing(st::SPACE_S),
            );
    }
    if state.busy {
        content = content.push(st::muted(fl!(loader(), "approver-relay-authorizing")));
    }
    if let Some(error) = &state.error {
        content = content.push(st::body(error.as_str()));
    }
    content.into()
}
