# Personal patches

This is a personal fork of [warpdotdev/warp](https://github.com/warpdotdev/warp).
The branch `personal` carries a small set of changes on top of upstream
`master` and is rebased onto it regularly. Each change is listed here so a
rebase can tell what is intentional, and so a change can be dropped once
upstream has it.

Build with `./script/personal/build`. The result is a self-signed `Warp.app`
with the stable channel's identity (bundle ID `dev.warp.Warp-Stable`,
`~/.warp`, `warp://`), so it can replace a stock install in place.

| # | Change | Files | Upstream |
|---|---|---|---|
| 1 | Session search finds commands that contain uppercase letters. The query was lowercased but the index was not, so a term with two or more capitals never matched. | `app/src/search/command_palette/navigation/search.rs`, `search_tests.rs` | [#17139](https://github.com/warpdotdev/warp/issues/17139). Drop when fixed upstream. |
| 2 | The stable channel builds without Warp's internal tooling: fixed channel configuration (production servers; no telemetry, crash reporting or autoupdate), no Sentry framework, no heap profiling (jemalloc stays). Stable's release flags are enabled in the entry point, minus autoupdate, changelog, crash reporting and the SSH remote server. Signed with release-like entitlements (`script/personal/Entitlements.plist`). | `app/src/bin/stable.rs`, `app/Cargo.toml`, `script/macos/bundle`, `script/personal/Entitlements.plist` | Fork only. |
| 3 | Session search matches the custom name of a session's tab and pane, and shows the name above the prompt line in each result. Beyond the full-text index, a session is also found when the term is contained anywhere in its string (any case, mid-word) or fuzzy-matches one of its names. | `app/src/session_management.rs`, `app/src/pane_group/mod.rs`, `app/src/pane_group/pane/terminal_pane.rs`, `app/src/search/command_palette/navigation/search.rs`, `render.rs`, `search_tests.rs` | [#9155](https://github.com/warpdotdev/warp/issues/9155). Drop when upstream ships it. |
| 4 | Build script and this file. | `script/personal/`, `PATCHES.md` | Fork only. |
| 5 | Warp Control (`warpctrl`, Settings > Scripting) switched on in the build. Upstream enables it for internal builds only. It stays off until enabled in Settings. | `script/macos/bundle` | Fork only. |

## Rebasing

```
git fetch upstream
git rebase upstream/master
cargo test -p warp --lib search::command_palette::navigation
./script/personal/build
```

When a patch conflicts, keep the intent described in the table, not the old
lines. When upstream fixes what a patch fixes, drop the patch and its row.
