use super::*;
use crossterm::event::KeyModifiers;
use pretty_assertions::assert_eq;
use std::path::Path;
use std::path::PathBuf;
use tempfile::TempDir;

fn render_visible(state: &ThirdPartyState) -> String {
    let area = Rect::new(0, 0, 72, 24);
    let mut buffer = Buffer::empty(area);
    state.render(area, &mut buffer, /*error*/ None);
    let mut rows = (area.top()..area.bottom())
        .map(|row| {
            (area.left()..area.right())
                .map(|column| buffer[(column, row)].symbol())
                .collect::<String>()
                .trim_end()
                .to_string()
        })
        .collect::<Vec<_>>();
    while rows.last().is_some_and(String::is_empty) {
        rows.pop();
    }
    rows.join("\n")
}

#[cfg(unix)]
fn write_stub(dir: &TempDir, body: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.path().join("fireconnect");
    std::fs::write(&path, body).expect("write fireconnect stub");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
        .expect("make fireconnect stub executable");
    path
}

#[test]
fn menu_lists_fireconnect_as_single_provider() {
    let state = ThirdPartyState::new();
    insta::assert_snapshot!(render_visible(&state), @r###"
    > Login to a Third Party

      Choose who you want to sign in with.

    > 1. Fireworks.ai Fireconnect
         Sign in with your Fireworks.ai account


      Press enter to continue
      Press esc to go back
    "###);
    assert_eq!(state.methods(), vec![ThirdPartyMethod::FireConnect]);
}

#[test]
fn digit_one_selects_fireconnect_and_esc_returns_to_auth() {
    let mut state = ThirdPartyState::new();

    let action = state.handle_key_event(&KeyEvent::new(KeyCode::Char('1'), KeyModifiers::NONE));
    assert_eq!(action, Some(ThirdPartyAction::ConfigureFireConnect));

    let mut state = ThirdPartyState::new();
    let action = state.handle_key_event(&KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert_eq!(action, Some(ThirdPartyAction::BackToAuth));
}

#[test]
fn busy_views_consume_non_menu_keys() {
    for view in [
        ThirdPartyView::CheckingKey,
        ThirdPartyView::LaunchingFireconnect,
        ThirdPartyView::Configuring,
    ] {
        let mut state = ThirdPartyState {
            view: view.clone(),
            highlighted: 0,
        };
        // Esc must not abort a probe/login-in-progress or config write.
        assert_eq!(
            state.handle_key_event(&KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            None
        );
        // Other keys are also swallowed while busy.
        assert_eq!(
            state.handle_key_event(&KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            None
        );
    }
}

#[tokio::test]
#[cfg(unix)]
async fn probe_returns_existing_key() {
    let dir = TempDir::new().expect("temp dir");
    let stub = write_stub(
        &dir,
        r#"#!/bin/sh
if [ "$1" = "key" ] && [ "$2" = "export" ]; then
  printf 'fw_test_token_123\n'
  exit 0
fi
exit 1
"#,
    );

    let result = probe_fireconnect_key(&stub)
        .await
        .expect("probe should run");
    assert_eq!(result.as_deref(), Some("fw_test_token_123"));
}

#[tokio::test]
#[cfg(unix)]
async fn probe_returns_none_when_no_session() {
    let dir = TempDir::new().expect("temp dir");
    let stub = write_stub(
        &dir,
        r#"#!/bin/sh
if [ "$1" = "key" ] && [ "$2" = "export" ]; then
  exit 0
fi
exit 1
"#,
    );

    let result = probe_fireconnect_key(&stub)
        .await
        .expect("probe should run");
    assert_eq!(result, None);
}

#[tokio::test]
#[cfg(unix)]
async fn probe_returns_none_when_command_fails() {
    let dir = TempDir::new().expect("temp dir");
    let stub = write_stub(
        &dir,
        r#"#!/bin/sh
exit 1
"#,
    );

    let result = probe_fireconnect_key(&stub)
        .await
        .expect("probe should run");
    assert_eq!(result, None);
}

#[tokio::test]
#[cfg(unix)]
async fn probe_reports_missing_program_as_not_found() {
    let nonexistent = Path::new("/nonexistent/fireconnect-stub");

    let err = probe_fireconnect_key(nonexistent)
        .await
        .expect_err("missing program should be an error");
    assert_eq!(err.kind(), io::ErrorKind::NotFound);
}

#[tokio::test]
#[cfg(unix)]
async fn login_command_propagates_success_and_arguments() {
    let dir = TempDir::new().expect("temp dir");
    let args_file = dir.path().join("login-args.txt");
    let stub = write_stub(
        &dir,
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$1\" > {}\nexit 0\n",
            args_file.display()
        ),
    );
    let request = FireConnectLoginRequest {
        program: stub,
        args: vec!["login".to_string()],
    };

    run_fireconnect_login(&request)
        .await
        .expect("login stub should succeed");
    let received = std::fs::read_to_string(&args_file).expect("read captured args");
    assert_eq!(received.trim(), "login");
}

#[tokio::test]
#[cfg(unix)]
async fn login_command_propagates_nonzero_exit() {
    let dir = TempDir::new().expect("temp dir");
    let stub = write_stub(&dir, "#!/bin/sh\nexit 3\n");
    let request = FireConnectLoginRequest {
        program: stub,
        args: vec!["login".to_string()],
    };

    let err = run_fireconnect_login(&request)
        .await
        .expect_err("non-zero exit should be an error");
    assert!(err.to_string().contains("exited with status"));
}
