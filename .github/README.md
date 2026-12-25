<p align="center">
  <a href="https://getvarp.app"><img src="readme/varp-hero.png" width="100%" alt="Varp. 1,000 terminals. In your pocket. A coding agent asks a question in a terminal tab on the computer, and the same question is on the phone, ready to be answered with a tap."></a>
</p>

<p align="center">
  Every tab, every session and every coding agent on your computers shows up on your phone, live.<br>
  When an agent stops to ask, you answer with a tap and it gets back to work.
</p>

<p align="center">
  <a href="https://getvarp.app/download/mac"><b>Download for Mac</b></a>
  &nbsp;·&nbsp;
  <a href="https://getvarp.app/download/mac/intel">Intel Mac</a>
  &nbsp;·&nbsp;
  <a href="https://getvarp.app/releases/#linux-windows">Linux</a>
  &nbsp;·&nbsp;
  <a href="https://getvarp.app/docs/">Docs</a>
  &nbsp;·&nbsp;
  <a href="https://getvarp.app/releases/">Releases</a>
  &nbsp;·&nbsp;
  <a href="https://getvarp.app">getvarp.app</a>
</p>

<p align="center">
  <a href="https://getvarp.app/releases/latest"><img src="https://img.shields.io/github/v/release/iherdt/varp?label=release&labelColor=151518&color=c6ff4d" alt="Latest release"></a>
  <a href="/LICENSE-AGPL"><img src="https://img.shields.io/badge/license-AGPL%20v3-19d3c5?labelColor=151518" alt="License: GNU AGPL v3"></a>
  <a href="https://getvarp.app/privacy/"><img src="https://img.shields.io/badge/account-none-19d3c5?labelColor=151518" alt="No account"></a>
  <a href="https://getvarp.app/docs/help/privacy-and-security/"><img src="https://img.shields.io/badge/usage%20data-none-19d3c5?labelColor=151518" alt="No usage data"></a>
</p>

## Set it up once. Then walk away.

Coding agents grind away for an hour, then stop dead on one question. Varp makes sure that question finds you, wherever you are.

<p align="center">
  <img src="readme/varp-how.png" width="100%" alt="1. Install Varp: one download, or one command. It is a real terminal from the first second: tabs, tab groups, split panes, and the agents you already use. 2. Pair your phone: Varp shows a QR code. Scan it, click the six matching digits on the computer, done. About a minute, and no account. 3. Walk away: when an agent asks or finishes, your phone lets you know. Tap an answer or type one. Varp stays quiet while you are at the keyboard.">
</p>

```sh
curl -fsSL https://getvarp.app/install.sh | bash
```

The command downloads the newest version for your Mac's processor, checks its SHA-256 and puts Varp in Applications. [What it does](https://getvarp.app/releases/#install). Or take the disk image for [Apple silicon](https://getvarp.app/download/mac) (macOS 14 or later) or [Intel](https://getvarp.app/download/mac/intel) (macOS 10.15 or later).

Every release is built from a tagged commit, signed with a Developer ID, notarized by Apple and listed with its SHA-256 on the [releases page](https://getvarp.app/releases/). Varp tells you when a new version is out and never updates itself.

## Your terminal, thumb-sized.

Not a second terminal, and not a picture of your screen: the very same tabs and tab groups, with every coding agent as a chat you can answer. It runs over your own SSH connection, with no account and no cloud in between.

<p align="center">
  <img src="readme/varp-phone.png" width="100%" alt="Varp for iPhone. Agents you can talk to: a coding agent in a tab reads as a chat, with its questions as choices you tap. Every session, one list. A nudge when you are needed: notifications and a Live Activity that travel sealed. Say it, hear it back. Show it what you see: photos and videos in a message. The keys your phone forgot. Favorites and search. Answer from the Lock Screen, and three Home Screen widgets. All your computers, one app.">
</p>

Varp for iPhone is in testing and pairs with Varp for Mac today. It is not on the App Store yet. Varp for Android follows. More about [conversations](https://getvarp.app/docs/phone/conversations/) and [widgets](https://getvarp.app/docs/phone/widgets/) is in the docs.

## First, a seriously good terminal.

Varp is a desktop app first: a full terminal with tabs, tab groups, split panes and coding agents such as Claude Code and Codex. It is built from the open-source code of the Warp terminal, without Warp's account, sign in or cloud features. [First steps](https://getvarp.app/docs/start/first-steps/).

<p align="center">
  <img src="readme/varp-mac.png" width="860" alt="Varp for Mac: tab groups on the left, a coding agent asking a question on the right">
</p>

| Tabs in groups | Layouts | Sessions that keep running | Scripting |
| --- | --- | --- | --- |
| Names, colors, pins, search and filters, in a list at the side or a row at the top. | Save the tabs of a window and open them again, with their names, folders and commands. | Varp understands tmux, screen, zellij, dtach and abduco, and a tab finds its way back. | Control windows, tabs and settings from a script with `varpctrl`. |

The terminal also runs on Linux (AppImage, .deb, .rpm), as a [preview](https://getvarp.app/releases/#linux-windows). The preview for Windows is being made anew and cannot be downloaded at the moment. The previews cannot be paired with a phone yet.

## Bring your own agents.

Varp ships no agent of its own. Start yours in a tab as you always do. Every agent works, because it is just a program in a tab.

| In the tab | On the phone |
| --- | --- |
| Claude Code, Codex, OpenCode | A conversation: answers as messages, steps as short lines, questions as choices you tap |
| Anything else that runs in a tab | Followed and typed into as a terminal |

The full table is in [Supported agents](https://getvarp.app/docs/agents/overview/). An agent of your own can report to Varp in an [open format](https://getvarp.app/docs/agents/report-your-own-agent/) and is then a conversation too.

## Your computer, your network, nothing in between.

Varp has no cloud of its own. The phone connects straight to Varp on your computer, over an encrypted SSH connection. Notifications only: sealed on the computer, passed on by a relay that cannot read them.

- **A key that stays on the phone.** The phone signs in with a key it made itself. The key is kept in the Secure Enclave, cannot be copied out and is in no backup. There is no password to guess.
- **Pairing you can check.** The phone shows six digits, and the computer offers three codes. Click the one that matches; any other turns the phone away. Pairing stays open for 3 minutes.
- **One port, for paired phones only.** While Remote Control is on, Varp listens on port 8278. A phone gets the functions of Varp and nothing else: no login shell, no SFTP, no forwarding.
- **No account, no usage data.** There is nothing to sign up for. Varp sends no usage data and no crash reports, and has no contact with Warp's servers.
- **You decide who gets in.** Remote Control is off until you turn it on or pair a phone. Remove a phone in Settings › Remote Control and it is shut out at once.
- **Open to inspection.** The source of Varp for Mac is public under the GNU AGPL v3. [`PATCHES.md`](/PATCHES.md) lists every change Varp makes and why.

A paired phone can do in Varp what you can do there, typing commands included, so pair only your own.

[Every connection Varp makes](https://getvarp.app/docs/help/privacy-and-security/) · [Privacy policy](https://getvarp.app/privacy/) · [Report a security problem](https://github.com/iherdt/varp/security/advisories/new)

## Fair questions.

<details>
<summary><b>What does Varp cost?</b></summary>

Varp on the computer is free, and its source is public under the GNU Affero General Public License v3. The companion apps for iPhone and Android cost US$9.99 once in their stores. There is no subscription and nothing to buy inside the app.
</details>

<details>
<summary><b>What do I need?</b></summary>

A computer with Varp and a phone that can reach that computer: on the same network, or from outside over a VPN you already use. Today that computer is a Mac with Varp for Mac. The computer has to be awake, with Varp open and Remote Control on.
</details>

<details>
<summary><b>When can I get the phone app?</b></summary>

Varp for iPhone is in testing on real devices and is not on the App Store yet. It runs on iPhone and iPad with iOS 17 or later. Varp for Android follows the iPhone app.
</details>

<details>
<summary><b>Is my terminal reachable from the internet?</b></summary>

Only as far as your network allows. While Remote Control is on, Varp waits for paired phones on port 8278. Only a phone you paired gets in. By default that port is reachable on your own network only. On the road, use a VPN, and do not forward the port from your router.
</details>

<details>
<summary><b>Is Varp the same as Warp?</b></summary>

No. Varp is built from Warp's open-source code and adds the phone connection. Varp is an independent project and is not affiliated with or endorsed by Warp.
</details>

More answers are in the [documentation](https://getvarp.app/docs/) and on the [support page](https://getvarp.app/support/).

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
