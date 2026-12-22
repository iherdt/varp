use warp_core::channel::ChannelState;

pub const USER_DOCS_URL: &str = "https://docs.warp.dev/";
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub const GITHUB_ISSUES_URL: &str = "https://github.com/warpdotdev/Warp/issues";
pub const SLACK_URL: &str = "http://go.warp.dev/join-preview";
pub const PRIVACY_POLICY_URL: &str = "https://www.warp.dev/privacy";

/// Varp's own source, and where its issues go.
pub const VARP_SOURCE_URL: &str = "https://github.com/iherdt/varp";
const VARP_FEEDBACK_URL: &str = "https://getvarp.app/docs/help/feedback/";

/// The issue tracker: Warp's, or Varp's in a build without Warp's servers.
pub fn issues_url() -> &'static str {
    if ChannelState::has_warp_server() {
        GITHUB_ISSUES_URL
    } else {
        VARP_FEEDBACK_URL
    }
}

/// Where a new issue is filed: Warp's tracker, or Varp's.
pub fn new_issue_url() -> &'static str {
    if ChannelState::has_warp_server() {
        "https://github.com/warpdotdev/Warp/issues/new/choose"
    } else {
        VARP_FEEDBACK_URL
    }
}

pub fn feedback_form_url() -> String {
    // The page says what to write and where to; a website is not told what somebody uses.
    if !ChannelState::has_warp_server() {
        return VARP_FEEDBACK_URL.to_owned();
    }
    let mut url = url::Url::parse(new_issue_url()).expect("Should not fail to parse");
    if let Some(version) = ChannelState::app_version() {
        url.query_pairs_mut().append_pair("warp-version", version);
    }
    url.query_pairs_mut()
        .append_pair("os-version", &os_info::get().version().to_string());
    url.to_string()
}
