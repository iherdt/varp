# Personal patches

This is a personal fork of [warpdotdev/warp](https://github.com/warpdotdev/warp).
The branch `personal` carries a small set of changes on top of upstream
`master` and is rebased onto it regularly. Each change is listed here so a
rebase can tell what is intentional, and so a change can be dropped once
upstream has it.

Build with `./script/personal/build`. The result is a self-signed `Varp.app`
(bundle ID `app.getvarp.mac`) built from the stable channel. It has its own
folder in the home directory (`~/.varp`), its own link scheme (`varp://`) and
its own local port (8277), so it shares nothing with a Warp installed next to
it.

| # | Change | Files | Upstream |
|---|---|---|---|
| 1 | Session search finds commands that contain uppercase letters. The query was lowercased but the index was not, so a term with two or more capitals never matched. | `app/src/search/command_palette/navigation/search.rs`, `search_tests.rs` | [#17139](https://github.com/warpdotdev/warp/issues/17139). Drop when fixed upstream. |
| 2 | The stable channel builds without Warp's internal tooling: fixed channel configuration (production servers; no telemetry, crash reporting or autoupdate), no Sentry framework, no heap profiling (jemalloc stays). Stable's release flags are enabled in the entry point, minus autoupdate, changelog, crash reporting and the SSH remote server. Signed with release-like entitlements (`script/personal/Entitlements.plist`). | `app/src/bin/stable.rs`, `app/Cargo.toml`, `script/macos/bundle`, `script/personal/Entitlements.plist` | Fork only. |
| 3 | Session search matches the custom name of a session's tab and pane, and shows the name above the prompt line in each result. Beyond the full-text index, a session is also found when the term is contained anywhere in its string (any case, mid-word) or fuzzy-matches one of its names. | `app/src/session_management.rs`, `app/src/pane_group/mod.rs`, `app/src/pane_group/pane/terminal_pane.rs`, `app/src/search/command_palette/navigation/search.rs`, `render.rs`, `search_tests.rs` | [#9155](https://github.com/warpdotdev/warp/issues/9155). Drop when upstream ships it. |
| 4 | Build script and this file. | `script/personal/`, `PATCHES.md` | Fork only. |
| 5 | Warp Control (`warpctrl`, Settings > Scripting) switched on in the build. Upstream enables it for internal builds only. It stays off until enabled in Settings. | `script/macos/bundle` | Fork only. |
| 6 | Remote bridge for a phone app: an owner-only Unix socket (reached over SSH) that lists tabs and groups, mirrors a pane's screen, types into it, runs commands, changes tab groups and passes Warp Control actions through. A viewer may ask a pane to use its own, smaller size while it looks (`pane.resize`, undone by `pane.restore` or when the viewer disconnects). Debug builds default Warp Control to on. A tab that shows a Claude Code session of another machine over `ssh` or `mosh` is shown as a conversation too: the app reads where the tab is connected to from the `ssh` or `mosh-client` process in it and fetches the session's record and the end of its file from that machine with two `ssh` calls in batch mode (`far.rs`); nothing is installed there. A file a client sends for such a tab (`file.put` with `tab`) is passed on to that machine's `~/.varp/uploads` the same way, the only thing written there. | `app/src/local_control/remote/`, `app/src/workspace/view/remote_ops.rs`, `app/src/terminal/view/remote_size.rs` and one block in `SizeUpdateBuilder::build` (`terminal/view.rs`), small hooks in `local_control/{mod,bridge}.rs`, `lib.rs`, `terminal/model/terminal_model.rs`, `workspace/view.rs`, `settings/local_control.rs` | Fork only. Upstream keeps remote control out of scope (`specs/warp-control-cli/SECURITY.md`). |
| 7 | The app is called Varp: `Varp.app`, bundle ID `app.getvarp.mac`, its own icon. The name in the interface is not changed in the tree: `script/personal/brand` rewrites it for the duration of a build (the word Warp in prose string literals of the app and its crates, about 800 places, and the bundled logo files, replaced by the ones under `script/personal/assets/`) and restores the tree afterwards, so upstream changes to that text never conflict. Identifiers, paths, URLs, header and telemetry names, legal notices and tests are left alone; `brand report` lists every change. On the first plain launch the app copies what it kept under the old identity `dev.warp.Warp-Stable` (the data folder in `~/Library/Application Support`, and the preferences); the old data stays in place and keychain entries are not touched. `~/.warp`, the `warp://` scheme and the binary name `stable` are unchanged. | `app/src/bin/stable.rs`, `app/Cargo.toml`, `script/macos/bundle`, `script/personal/build`, `script/personal/brand`, `script/personal/make_artwork`, `script/personal/assets/`, `script/personal/icon/` | Fork only. |
| 8 | No sign-in. Varp has no account of its own, so onboarding never stops at the sign-in slide (the root view takes the slide's own "Skip" at once, which is upstream's signed-out path: AI and Drive stay off) and the welcome page has no "Log in" link. Sign-in prompts inside the app (Settings > Account, the AI panel, Drive) are still there. | `app/src/root_view.rs`, `crates/onboarding/src/slides/intro_slide.rs` | Fork only. |
| 9 | Scripting (local control) is on by default on every channel, because the phone app reaches the terminal through the bridge and the bridge is only up while local control is enabled. The stored choice still wins, and Settings > Scripting still turns it off. The socket stays owner-only; a phone gets in only with an SSH key the user added to the Mac. | `app/src/settings/local_control.rs`, `app/src/settings/local_control_tests.rs` | Fork only. |
| 10 | A note on top of the README that says what this repository is: Varp for Mac, built from Warp, not affiliated with Warp. Warp's README follows unchanged. | `README.md` | Fork only. |
| 11 | Varp has its own places on the Mac instead of Warp's: the folder `~/.varp` in the home directory (settings, keybindings, launch configurations, the local control folder with the phone bridge's socket), the link scheme `varp://`, and the local port 8277. On the first launch the app copies what it finds in `~/.warp` into `~/.varp` once (never replacing a file, leaving out the local control folder) and leaves `~/.warp` as it is. Folders inside a repository keep Warp's name (`.warp/workflows`, `.warp/skills`, `.warp/.mcp.json`), and so do the other channels, the log file (`warp.log`) and the `warp://cli-agent` marker that command-line agents print. Sign-in pages of Warp's service redirect to `warp://`, which this build no longer answers; it has no sign-in (patch 8). Varp also never looks into Warp's app group container (`~/Library/Group Containers/2BBY89MBSN.dev.warp`): upstream keeps the database there when it can write to it, and for an app that is not signed by Warp's team macOS answers the attempt with the question whether the app may access data from other apps, which holds up the launch. The database and the other state stay in `~/Library/Application Support/app.getvarp.mac`. | `crates/warp_core/src/paths.rs`, `paths_tests.rs`, `crates/warp_core/src/channel/state.rs`, `crates/local_control/src/discovery.rs`, `crates/http_server/src/lib.rs`, `app/src/bin/stable.rs`, `script/macos/bundle` | Fork only. |

## Rebasing

```
git fetch upstream
git rebase upstream/master
cargo test -p warp --lib search::command_palette::navigation
./script/personal/build
```

When a patch conflicts, keep the intent described in the table, not the old
lines. When upstream fixes what a patch fixes, drop the patch and its row.
