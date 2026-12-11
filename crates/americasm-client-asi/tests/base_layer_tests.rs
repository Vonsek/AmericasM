//! Base-layer behaviour: F8 console pass-through of unknown commands.

use americasm::overlay_ui::{OverlayCommand, StandaloneOverlayUi};

#[test]
fn unknown_console_verbs_go_out_as_slash_commands() {
    let mut ui = StandaloneOverlayUi::new("http://127.0.0.1:0".to_owned());

    assert_eq!(
        ui.execute_console_command("me waves hello"),
        Some(OverlayCommand::SendChat("/me waves hello".to_owned()))
    );
    assert!(ui.console_logs.iter().any(|l| l == "-> /me waves hello"));
    assert!(
        !ui.console_logs
            .iter()
            .any(|l| l.starts_with("UNKNOWN COMMAND"))
    );

    // A line that already starts with '/' is not doubled.
    assert_eq!(
        ui.execute_console_command("  /e sit "),
        Some(OverlayCommand::SendChat("/e sit".to_owned()))
    );

    // Client commands keep working and are not forwarded.
    assert_eq!(ui.execute_console_command("clear"), None);
    assert_eq!(ui.execute_console_command("help"), None);
    assert!(ui.console_logs.iter().any(|l| l.contains("/<LINE>")));
}

#[test]
fn crashtest_is_refused_without_opt_in() {
    if americasm::crash::crash_test_enabled() {
        return; // never crash a test run on purpose
    }
    let mut ui = StandaloneOverlayUi::new("http://127.0.0.1:0".to_owned());
    assert_eq!(ui.execute_console_command("crashtest null"), None);
    assert!(
        ui.console_logs
            .iter()
            .any(|l| l.starts_with("CRASHTEST IS OFF"))
    );
}
