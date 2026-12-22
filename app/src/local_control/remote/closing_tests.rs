use warpui::App;

use super::*;
use crate::local_control::LocalControlBridge;
use crate::workspace::view::tests::{initialize_app, mock_workspace};

/// Lets `command` run in the tab at `index`, and says which tab that is.
fn run(workspace: &ViewHandle<Workspace>, index: usize, command: &str, app: &mut App) -> String {
    workspace.update(app, |workspace, ctx| {
        let pane_group = workspace.tabs[index].pane_group.clone();
        let pane_id = pane_group.as_ref(ctx).focused_pane_id(ctx);
        pane_group
            .as_ref(ctx)
            .terminal_view_from_pane_id(pane_id, ctx)
            .expect("a terminal")
            .as_ref(ctx)
            .model
            .lock()
            .simulate_long_running_block(command, "");
        pane_group.id().to_string()
    })
}

fn tabs(workspace: &ViewHandle<Workspace>, app: &mut App) -> usize {
    workspace.read(app, |workspace, _| workspace.tabs.len())
}

#[test]
fn what_would_be_lost_is_asked_on_the_phone_and_nothing_is_closed_before() {
    App::test((), |mut app| async move {
        initialize_app(&mut app);
        let bridge = app.add_singleton_model(LocalControlBridge::new);
        let workspace = mock_workspace(&mut app);
        workspace.update(&mut app, |workspace, ctx| {
            for _ in 0..3 {
                workspace.add_terminal_tab(false, ctx);
            }
        });
        let busy = run(&workspace, 1, "claude", &mut app);
        let mut close = |args: Value, app: &mut App| bridge.update(app, |_, ctx| tab(&args, ctx));

        let asked = close(json!({ "tab": busy }), &mut app).expect_err("asked first");
        assert_eq!(asked.code, "asks");
        assert_eq!(asked.message, "A program is still running in this tab.");
        // Said about something else only.
        close(json!({ "tab": busy, "lose": ["unsaved"] }), &mut app).expect_err("asked");
        assert_eq!(tabs(&workspace, &mut app), 4);

        close(json!({ "tab": busy, "lose": ["running"] }), &mut app).expect("closed");
        assert_eq!(tabs(&workspace, &mut app), 3);
        let gone = close(json!({ "tab": busy }), &mut app).expect_err("no such tab");
        assert_eq!(gone.code, "not_found");
    });
}

#[test]
fn the_question_names_only_what_the_phone_did_not() {
    let both = AtStake {
        running: 2,
        unsaved: true,
    };
    let words = |known: &[&str]| ask(both, known, "group").map_err(|error| error.message);
    assert_eq!(
        words(&[]),
        Err(
            "2 programs are still running in this group.\nChanges to files in this group are not saved."
                .to_owned()
        )
    );
    assert_eq!(
        words(&[RUNNING]),
        Err("Changes to files in this group are not saved.".to_owned())
    );
    assert_eq!(words(&[RUNNING, UNSAVED]), Ok(()));
    assert!(ask(AtStake::default(), &[], "tab").is_ok());
}
