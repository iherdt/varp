# Varp for Windows

With `VARP` set, `script/windows/bundle.ps1 -CHANNEL stable` builds the stable channel as Varp
and packs it with `varp-installer.iss` here, not with Warp's installer:

- the app is `varp.exe`, app id `app.getvarp.windows` (also its taskbar id), without crash reporting;
- the installer is `Varp-<version>-x64-setup.exe`, Inno Setup id `app.getvarp.windows`, publisher
  Varp, installed for the current user in `%LOCALAPPDATA%\Programs\Varp`;
- its own single-instance lock (`Local\Varp_SingleInstance`) and its own folders, so it runs next to
  a Warp and shares nothing with it;
- "Open Varp in new tab / window" in a folder's menu; with "Add varp to PATH", `varp` starts it.

`icon.ico` and `images/` are made from Varp's icon (`script/personal/linux/icon/`).
The installer is not signed yet: Windows SmartScreen warns on first run.
