use warp_core::channel::WithoutWarpServer;

use super::*;
use crate::terminal::CLIAgent;
use crate::terminal::cli_agent_sessions::plugin_manager::plugin_manager_for;

/// Which links a build without Warp's servers follows (Varp). Any web page can open one.
#[test]
fn only_links_that_open_something_of_this_app_are_followed() {
    let _varp = WithoutWarpServer::new();
    for host in ["action", "launch", "settings", "home"] {
        assert!(UriHost::from_str(host).is_ok(), "{host}");
    }
    for host in ["auth", "team", "drive", "conversation", "mcp", "codex", "linear", "shared_session"] {
        assert!(UriHost::from_str(host).is_err(), "{host}");
    }
    let action = |path: &str| Action::parse(&Url::parse(&format!("varp://action/{path}")).expect("a link"));
    for path in ["new_tab", "new_window", "open-repo"] {
        assert!(action(path).is_ok(), "{path}");
    }
    for path in ["docker/open_subshell", "cloud_agent_setup", "new_agent_conversation", "focus_cloud_mode"] {
        assert!(action(path).is_err(), "{path}");
    }
}

/// With Warp's servers nothing of this is different from before.
#[test]
fn with_a_server_every_link_is_followed_as_before() {
    for host in ["auth", "team", "drive", "mcp", "linear"] {
        assert!(UriHost::from_str(host).is_ok(), "{host}");
    }
    let docker = Url::parse("warp://action/docker/open_subshell").expect("a link");
    assert!(matches!(Action::parse(&docker), Ok(Action::Docker)));
}

/// Warp's plugins for other agents are neither offered nor installed, and a test holds that only
/// for itself.
#[test]
fn no_plugin_of_warps_is_offered() {
    {
        let _varp = WithoutWarpServer::new();
        assert!(plugin_manager_for(CLIAgent::Claude).is_none());
    }
    assert!(plugin_manager_for(CLIAgent::Claude).is_some());
}
