# Varp for Linux packaging

`script/linux/bundle` builds Warp's packages. With `VARP=1` and `--channel stable` it builds
Varp's instead (see PATCHES.md): command and package `varp`, app id `app.getvarp.linux`,
installed under `/opt/varp`. The hooks at the top of `script/linux/bundle_deb` and
`bundle_rpm` hand over to the scripts here, which, unlike Warp's, add no package repository and
no signing key to the system. `bundle_install` takes the desktop entry and the icons from here.
The AppImage is built by Warp's own script; only its file is renamed by the workflow.
