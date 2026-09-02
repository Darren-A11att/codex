//! Third-party provider login within the authentication step.
//!
//! The "Login to a Third Party" sign-in option currently supports a single
//! provider: Fireworks.ai via the FireConnect CLI (`fireconnect`). The flow
//! mirrors Amazon Bedrock's submenu state machine.
//!
//! No API key is ever stored by Codex. Instead, the flow:
//!
//! 1. probes `fireconnect key export` for an existing session without
//!    suspending the TUI (the FireConnect keychain can be slow, so the probe
//!    has a generous 10-second timeout);
//! 2. if no session exists, hands the terminal over to the installed
//!    `fireconnect login` command via `Tui::with_restored` with inherited
//!    stdio, then re-probes;
//! 3. on success writes the Codex config so the Fireworks provider
//!    authenticates through the FireConnect CLI at request time
//!    (command-backed bearer auth with `fireconnect key export`).

use super::auth::AuthModeWidget;
use super::auth::SignInState;
use super::keys;
use crate::config_update::build_fireworks_provider_edits;
use crate::config_update::format_config_error;
use crate::config_update::write_config_batch;
use crate::key_hint::KeyBindingListExt;
use crate::tui::FrameRequester;
use crate::wrapping::word_wrap_lines;
use codex_app_server_client::AppServerRequestHandle;
use crossterm::event::KeyCode;
use crossterm::event::KeyEvent;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::prelude::Widget;
use ratatui::style::Stylize;
use ratatui::text::Line;
use ratatui::widgets::Paragraph;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::PoisonError;
use std::sync::RwLock;
use tokio::process::Command;

/// The `fireconnect` CLI that provides Fireworks.ai login and key export.
pub(super) const FIRECONNECT_PROGRAM: &str = "fireconnect";

/// The model Codex is configured to use with the Fireworks (FireConnect) provider.
pub(super) const FIRECONNECT_MODEL: &str = "glm-latest";

/// How long a `fireconnect key export` probe may take before we treat the
/// session as unavailable. The FireConnect keychain can be slow to respond.
const KEY_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Friendly message shown when the FireConnect CLI is not installed.
const FIRECONNECT_NOT_FOUND_MESSAGE: &str =
    "The `fireconnect` command was not found on your PATH. Install it and try again.";

#[derive(Clone)]
pub(super) struct ThirdPartyState {
    view: ThirdPartyView,
    highlighted: usize,
}

#[derive(Clone)]
enum ThirdPartyView {
    Menu,
    CheckingKey,
    LaunchingFireconnect,
    Configuring,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ThirdPartyMethod {
    FireConnect,
}

#[derive(Debug, PartialEq, Eq)]
enum ThirdPartyAction {
    BackToAuth,
    ConfigureFireConnect,
}

/// Describes an interactive FireConnect login that the onboarding screen must
/// run while the TUI is restored (see `Tui::with_restored`).
#[derive(Clone, Debug)]
pub(super) struct FireConnectLoginRequest {
    pub program: PathBuf,
    pub args: Vec<String>,
}

impl ThirdPartyState {
    pub(super) fn new() -> Self {
        Self {
            view: ThirdPartyView::Menu,
            highlighted: 0,
        }
    }

    fn methods(&self) -> Vec<ThirdPartyMethod> {
        vec![ThirdPartyMethod::FireConnect]
    }

    fn select_method(&mut self, method: ThirdPartyMethod) -> Option<ThirdPartyAction> {
        self.highlighted = 0;
        match method {
            ThirdPartyMethod::FireConnect => Some(ThirdPartyAction::ConfigureFireConnect),
        }
    }

    fn handle_key_event(&mut self, key_event: &KeyEvent) -> Option<ThirdPartyAction> {
        if keys::CANCEL.is_pressed(*key_event) {
            return match self.view {
                ThirdPartyView::Menu => Some(ThirdPartyAction::BackToAuth),
                ThirdPartyView::CheckingKey
                | ThirdPartyView::LaunchingFireconnect
                | ThirdPartyView::Configuring => None,
            };
        }
        if matches!(
            self.view,
            ThirdPartyView::CheckingKey | ThirdPartyView::Configuring
        ) {
            return None;
        }
        if matches!(self.view, ThirdPartyView::Menu) {
            let methods = self.methods();
            if keys::MOVE_UP.is_pressed(*key_event) {
                self.highlighted = (self.highlighted + methods.len() - 1) % methods.len();
            } else if keys::MOVE_DOWN.is_pressed(*key_event) {
                self.highlighted = (self.highlighted + 1) % methods.len();
            } else if keys::CONFIRM.is_pressed(*key_event) {
                return self.select_method(methods[self.highlighted]);
            } else if let KeyCode::Char(digit @ '1'..='9') = key_event.code
                && let Some(method) = methods.get(digit as usize - '1' as usize).copied()
            {
                return self.select_method(method);
            }
            return None;
        }
        None
    }

    pub(super) fn render(&self, area: Rect, buf: &mut Buffer, error: Option<String>) {
        if area.width == 0 || area.height == 0 {
            return;
        }
        let mut lines: Vec<Line> = vec![
            Line::from(vec!["> ".into(), "Login to a Third Party".bold()]),
            "".into(),
        ];
        match &self.view {
            ThirdPartyView::Menu => {
                lines.push("  Choose who you want to sign in with.".into());
                lines.push("".into());
                self.render_methods(&mut lines);
            }
            ThirdPartyView::CheckingKey => {
                lines.push(
                    "  Checking for an existing Fireworks.ai session..."
                        .dim()
                        .into(),
                );
            }
            ThirdPartyView::LaunchingFireconnect => {
                lines.push(
                    "  Fireworks.ai Fireconnect login is taking over the terminal..."
                        .dim()
                        .into(),
                );
            }
            ThirdPartyView::Configuring => {
                lines.push("  Setting up Fireworks (FireConnect)...".dim().into());
            }
        }
        let mut footer = Vec::new();
        if matches!(self.view, ThirdPartyView::Menu) {
            footer.push("".into());
            footer.push(Line::from(vec![
                "  Press ".dim(),
                keys::CONFIRM[0].into(),
                " to continue".dim(),
            ]));
            footer.push(Line::from(vec![
                "  Press ".dim(),
                keys::CANCEL[0].into(),
                " to go back".dim(),
            ]));
        }
        if let Some(error) = error {
            footer.push("".into());
            footer.push(error.red().into());
        }
        let mut lines = word_wrap_lines(lines, usize::from(area.width));
        let footer = word_wrap_lines(footer, usize::from(area.width));
        if lines.len() + footer.len() <= usize::from(area.height) || footer.is_empty() {
            lines.extend(footer);
            Paragraph::new(lines).render(area, buf);
            return;
        }

        let footer_height = u16::try_from(footer.len())
            .unwrap_or(u16::MAX)
            .min(area.height.saturating_sub(1));
        let content_height = area.height.saturating_sub(footer_height);
        let highlighted_row = lines
            .iter()
            .enumerate()
            .skip(1)
            .find_map(|(index, line)| {
                line.spans
                    .first()
                    .is_some_and(|span| span.content.starts_with("> "))
                    .then_some(index)
            })
            .unwrap_or_default();
        let scroll = highlighted_row
            .saturating_add(2)
            .saturating_sub(usize::from(content_height))
            .min(lines.len().saturating_sub(usize::from(content_height)));
        let content_area = Rect {
            height: content_height,
            ..area
        };
        let footer_area = Rect {
            y: area.y.saturating_add(content_height),
            height: footer_height,
            ..area
        };
        Paragraph::new(lines)
            .scroll((u16::try_from(scroll).unwrap_or(u16::MAX), 0))
            .render(content_area, buf);
        Paragraph::new(footer).render(footer_area, buf);
    }

    fn render_methods(&self, lines: &mut Vec<Line<'static>>) {
        for (index, method) in self.methods().into_iter().enumerate() {
            let (title, description) = match method {
                ThirdPartyMethod::FireConnect => (
                    "Fireworks.ai Fireconnect".to_string(),
                    "Sign in with your Fireworks.ai account".to_string(),
                ),
            };
            let selected = index == self.highlighted;
            let marker = if selected { ">" } else { " " };
            let title_line = format!("{marker} {}. {title}", index + 1);
            lines.push(if selected {
                title_line.cyan().into()
            } else {
                title_line.into()
            });
            lines.push(format!("     {description}").dim().into());
            lines.push("".into());
        }
    }
}

impl AuthModeWidget {
    /// Enters the third-party provider submenu from the pick-mode screen.
    pub(super) fn start_third_party_menu(&mut self) {
        *self.error.write().unwrap_or_else(PoisonError::into_inner) = None;
        *self
            .sign_in_state
            .write()
            .unwrap_or_else(PoisonError::into_inner) =
            SignInState::ThirdParty(ThirdPartyState::new());
        self.request_frame.schedule_frame();
    }

    pub(super) fn handle_third_party_key_event(&mut self, key_event: &KeyEvent) -> bool {
        let action = {
            let mut guard = self
                .sign_in_state
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            let SignInState::ThirdParty(state) = &mut *guard else {
                return false;
            };
            *self.error.write().unwrap_or_else(PoisonError::into_inner) = None;
            state.handle_key_event(key_event)
        };
        match action {
            Some(ThirdPartyAction::BackToAuth) => {
                // Drop any login request a stale probe may have queued; the
                // probe task re-checks the view before acting, so this is
                // purely defensive.
                *self
                    .pending_external_login
                    .write()
                    .unwrap_or_else(PoisonError::into_inner) = None;
                *self
                    .sign_in_state
                    .write()
                    .unwrap_or_else(PoisonError::into_inner) = SignInState::PickMode;
            }
            Some(ThirdPartyAction::ConfigureFireConnect) => {
                self.start_fireconnect_login();
            }
            None => {}
        }
        self.request_frame.schedule_frame();
        true
    }

    /// Drains a login request queued by a probe; the onboarding screen runs it
    /// inside `Tui::with_restored` and reports back via
    /// [`AuthModeWidget::on_fireconnect_login_finished`].
    pub(super) fn take_external_login_request(&self) -> Option<FireConnectLoginRequest> {
        self.pending_external_login
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }

    pub(super) fn on_fireconnect_login_finished(&mut self, result: io::Result<()>) {
        let Some(program) = self.resolve_fireconnect_program() else {
            *self
                .sign_in_state
                .write()
                .unwrap_or_else(PoisonError::into_inner) =
                SignInState::ThirdParty(ThirdPartyState::new());
            *self.error.write().unwrap_or_else(PoisonError::into_inner) =
                Some(FIRECONNECT_NOT_FOUND_MESSAGE.to_string());
            self.request_frame.schedule_frame();
            return;
        };
        match result {
            Ok(()) => {
                self.spawn_fireconnect_probe(program, /*after_login*/ true);
            }
            Err(err) => {
                *self
                    .sign_in_state
                    .write()
                    .unwrap_or_else(PoisonError::into_inner) =
                    SignInState::ThirdParty(ThirdPartyState::new());
                *self.error.write().unwrap_or_else(PoisonError::into_inner) = Some(format!(
                    "Fireworks.ai Fireconnect sign-in did not complete: {err}"
                ));
                self.request_frame.schedule_frame();
            }
        }
    }

    fn resolve_fireconnect_program(&self) -> Option<PathBuf> {
        if let Some(program) = &self.fireconnect_program {
            return Some(program.clone());
        }
        which::which(FIRECONNECT_PROGRAM).ok()
    }

    fn start_fireconnect_login(&mut self) {
        let Some(program) = self.resolve_fireconnect_program() else {
            *self
                .sign_in_state
                .write()
                .unwrap_or_else(PoisonError::into_inner) =
                SignInState::ThirdParty(ThirdPartyState::new());
            *self.error.write().unwrap_or_else(PoisonError::into_inner) =
                Some(FIRECONNECT_NOT_FOUND_MESSAGE.to_string());
            self.request_frame.schedule_frame();
            return;
        };
        *self
            .sign_in_state
            .write()
            .unwrap_or_else(PoisonError::into_inner) = SignInState::ThirdParty(ThirdPartyState {
            view: ThirdPartyView::CheckingKey,
            highlighted: 0,
        });
        self.request_frame.schedule_frame();
        self.spawn_fireconnect_probe(program, /*after_login*/ false);
    }

    fn spawn_fireconnect_probe(&self, program: PathBuf, after_login: bool) {
        let request_handle = self.app_server_request_handle.clone();
        let sign_in_state = self.sign_in_state.clone();
        let error = self.error.clone();
        let request_frame = self.request_frame.clone();
        let pending_external_login = self.pending_external_login.clone();
        tokio::spawn(async move {
            match probe_fireconnect_key(&program).await {
                Ok(Some(_key)) => {
                    write_fireworks_config_in_task(
                        request_handle,
                        sign_in_state,
                        error,
                        request_frame,
                    )
                    .await;
                }
                Ok(None) if after_login => {
                    let mut guard = sign_in_state
                        .write()
                        .unwrap_or_else(PoisonError::into_inner);
                    let SignInState::ThirdParty(state) = &mut *guard else {
                        return;
                    };
                    if !matches!(state.view, ThirdPartyView::LaunchingFireconnect) {
                        return;
                    }
                    state.view = ThirdPartyView::Menu;
                    *error.write().unwrap_or_else(PoisonError::into_inner) = Some(
                        "Fireworks.ai Fireconnect login finished, but no API key was found."
                            .to_string(),
                    );
                    drop(guard);
                    request_frame.schedule_frame();
                }
                Ok(None) => {
                    let mut guard = sign_in_state
                        .write()
                        .unwrap_or_else(PoisonError::into_inner);
                    let SignInState::ThirdParty(state) = &mut *guard else {
                        return;
                    };
                    if !matches!(state.view, ThirdPartyView::CheckingKey) {
                        return;
                    }
                    state.view = ThirdPartyView::LaunchingFireconnect;
                    drop(guard);
                    *pending_external_login
                        .write()
                        .unwrap_or_else(PoisonError::into_inner) = Some(FireConnectLoginRequest {
                        program: program.clone(),
                        args: vec!["login".to_string()],
                    });
                    request_frame.schedule_frame();
                }
                Err(err) => {
                    let mut guard = sign_in_state
                        .write()
                        .unwrap_or_else(PoisonError::into_inner);
                    let SignInState::ThirdParty(state) = &mut *guard else {
                        return;
                    };
                    state.view = ThirdPartyView::Menu;
                    *error.write().unwrap_or_else(PoisonError::into_inner) =
                        Some(if err.kind() == io::ErrorKind::NotFound {
                            FIRECONNECT_NOT_FOUND_MESSAGE.to_string()
                        } else {
                            format!("Unable to run `fireconnect key export`: {err}")
                        });
                    drop(guard);
                    request_frame.schedule_frame();
                }
            }
        });
    }
}

async fn write_fireworks_config_in_task(
    request_handle: AppServerRequestHandle,
    sign_in_state: Arc<RwLock<SignInState>>,
    error: Arc<RwLock<Option<String>>>,
    request_frame: FrameRequester,
) {
    {
        let mut guard = sign_in_state
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        let SignInState::ThirdParty(state) = &mut *guard else {
            return;
        };
        state.view = ThirdPartyView::Configuring;
    }
    let write_result = write_config_batch(
        request_handle,
        build_fireworks_provider_edits(FIRECONNECT_MODEL),
    )
    .await;
    let mut guard = sign_in_state
        .write()
        .unwrap_or_else(PoisonError::into_inner);
    let SignInState::ThirdParty(state) = &mut *guard else {
        return;
    };
    if !matches!(state.view, ThirdPartyView::Configuring) {
        return;
    }
    match write_result {
        Ok(_) => {
            *error.write().unwrap_or_else(PoisonError::into_inner) = None;
            *guard = SignInState::ThirdPartyConfigured;
        }
        Err(err) => {
            *error.write().unwrap_or_else(PoisonError::into_inner) = Some(format!(
                "Unable to configure Fireworks (FireConnect): {}",
                format_config_error(&err)
            ));
            *guard = SignInState::ThirdParty(ThirdPartyState::new());
        }
    }
    drop(guard);
    request_frame.schedule_frame();
}

/// Probes `fireconnect key export` for an existing session.
///
/// Returns `Ok(Some(token))` when the command printed a non-empty token,
/// `Ok(None)` when the command reported no session or timed out (the
/// FireConnect keychain can be slow), and `Err` only when the command could
/// not be run at all.
async fn probe_fireconnect_key(program: &Path) -> io::Result<Option<String>> {
    let mut command = Command::new(program);
    command
        .args(["key", "export"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let output = match tokio::time::timeout(KEY_PROBE_TIMEOUT, command.output()).await {
        Ok(Ok(output)) => output,
        Ok(Err(err)) => {
            // Preserve `NotFound` so the widget can show its friendly
            // "install FireConnect" message instead of a raw CLI error.
            if err.kind() == io::ErrorKind::NotFound {
                return Err(err);
            }
            return Err(io::Error::other(format!(
                "`{}` key export could not be run: {err}",
                program.display()
            )));
        }
        Err(_) => return Ok(None),
    };
    if !output.status.success() {
        return Ok(None);
    }
    let stdout = String::from_utf8(output.stdout).unwrap_or_default();
    let token = stdout.trim().to_string();
    Ok((!token.is_empty()).then_some(token))
}

/// Runs an interactive `fireconnect login` to completion with inherited stdio.
///
/// The caller is responsible for handing the terminal over to the child (via
/// `Tui::with_restored`); this only builds the child process and waits for it
/// to exit.
pub(super) async fn run_fireconnect_login(request: &FireConnectLoginRequest) -> io::Result<()> {
    let mut command = Command::new(&request.program);
    command
        .args(&request.args)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    let status = command.status().await.map_err(|err| {
        io::Error::other(format!(
            "failed to start `{}`: {err}",
            request.program.display()
        ))
    })?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "`{}` exited with status {status}",
            request.program.display()
        )))
    }
}

#[cfg(test)]
#[path = "third_party_tests.rs"]
mod tests;
