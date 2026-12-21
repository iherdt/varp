<p align="center">
  <img src="readme/varp-icon.png" width="96" height="96" alt="">
</p>

<h1 align="center">Varp</h1>

<p align="center">
  <b>The terminal for your computer, on your phone too.</b><br>
  Tabs, tab groups and coding agents on your computer. A companion app that lets you follow and answer them from your phone.<br>
  Open source, no account, no cloud.
</p>

<p align="center">
  <a href="https://getvarp.app/download/mac"><b>Download for Mac</b></a>
  &nbsp;·&nbsp;
  <a href="https://getvarp.app/download/mac/intel">Intel Mac</a>
  &nbsp;·&nbsp;
  <a href="https://getvarp.app/releases/">Releases</a>
  &nbsp;·&nbsp;
  <a href="https://getvarp.app/guides/">Guides</a>
  &nbsp;·&nbsp;
  <a href="https://getvarp.app">getvarp.app</a>
</p>

<p align="center">
  <img src="readme/varp-mac.png" width="860" alt="Varp for Mac: tab groups on the left, a coding agent asking a question on the right">
</p>

## Install

Download the disk image for [Apple silicon](https://getvarp.app/download/mac) or [Intel](https://getvarp.app/download/mac/intel), or run:

```sh
curl -fsSL https://getvarp.app/install.sh | bash
```

Varp for Mac needs macOS 14 or later. Every release is signed with a Developer ID, notarized by Apple, and listed with its SHA-256 on the [releases page](https://getvarp.app/releases/). Varp tells you when a new version is out and never updates itself.

Varp for Linux and Varp for Windows are on the way.

## What it is

**A terminal first.** Tabs, tab groups, split panes, and coding agents such as Claude Code and Codex.

**A remote for your computer's own terminal.** Varp's phone app is a remote for your computer's own terminal, not a second terminal: the same tabs and tab groups, any coding agent shown as a chat, over your own SSH connection, with no account and no cloud in between.

Varp for iPhone shows the tabs that are open on your computer right now and lets you work in them: read an agent's answers as a conversation, tap its choices, send a prompt, get a notification when it asks or finishes, follow it on the Lock Screen and in widgets, and act on many tabs at once. It needs Varp running on your computer: Varp for Mac today, Linux and Windows to follow.

<p align="center">
  <img src="readme/varp-iphone-tabs.jpg" width="230" alt="Varp for iPhone: the computer's tabs and groups">
  &nbsp;&nbsp;
  <img src="readme/varp-iphone-question.jpg" width="230" alt="Varp for iPhone: answering a coding agent's question">
</p>

**Your computer, your network, nothing in between.** The phone connects straight to Varp on your computer over an encrypted SSH connection, on the same Wi-Fi or over your own VPN. You pair once in Settings › Remote Control with a QR code and a six-digit check. Remote Control stays off until you turn it on.

**Private by default.** No account, no sign-in, no telemetry, no crash reports, and no contact with Warp's servers. On its own, Varp only checks once a day for a new version (signed, and easy to turn off) and, when you turn on phone notifications, hands them sealed for your phone to a relay that cannot read them.

**Scriptable.** With Scripting turned on, `varpctrl` controls Varp from scripts and other programs. From the phone, you can save a computer's tabs as a layout and open them on another computer.

Varp for iPhone is in testing and not on the App Store yet. Varp for Android follows.

## Build from source

```sh
./script/personal/build
```

builds Varp for Mac (`Varp.app`) on a Mac with Xcode and Rust. [`PATCHES.md`](/PATCHES.md) lists every change Varp makes and why.

## Security

Report vulnerabilities privately through [GitHub security advisories](https://github.com/iherdt/varp/security/advisories/new). See [`SECURITY.md`](/SECURITY.md).

## Built on Warp

Varp is built from the open-source code of the [Warp](https://github.com/warpdotdev/warp) terminal. Its changes sit on top of Warp's `master` and are rebased onto it every night; Warp's own README is in [`README.md`](/README.md). Varp is an independent project, not affiliated with or endorsed by Warp. Warp is a trademark of Denver Technologies, Inc.

## License

As Warp's: the [GNU Affero General Public License v3](/LICENSE-AGPL), with parts under the [MIT License](/LICENSE-MIT).
