//! What Linux itself says about processes, in `/proc`. It does not say who is at the other end of
//! a Unix socket: keepers that are told apart by that are found by the name on the screen only.

use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _};
use std::path::{Path, PathBuf};

use super::Open;

fn process(pid: u32) -> PathBuf {
    Path::new("/proc").join(pid.to_string())
}

pub(super) fn open_files(pid: u32) -> Vec<Open> {
    let files = std::fs::read_dir(process(pid).join("fd"));
    let sockets = std::fs::read_to_string("/proc/net/unix").unwrap_or_default();
    files
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|file| {
            let leads_to = std::fs::read_link(file.path()).ok()?;
            let kind = std::fs::metadata(file.path()).ok()?;
            if kind.file_type().is_char_device() {
                return Some(Open::Device(kind.rdev()));
            }
            if kind.file_type().is_fifo() && leads_to.is_absolute() {
                return Some(Open::Pipe(leads_to));
            }
            let inode = leads_to
                .to_str()?
                .strip_prefix("socket:[")?
                .strip_suffix(']')?;
            Some(Open::Socket {
                own: inode.parse().ok()?,
                peer: 0,
                bound: bound(&sockets, inode)?.to_owned(),
                there: String::new(),
            })
        })
        .collect()
}

/// The path of a listening socket. (`Num RefCount Protocol Flags Type St Inode Path`)
fn bound<'a>(sockets: &'a str, inode: &str) -> Option<&'a str> {
    sockets.lines().find_map(|line| {
        let mut words = line.split_whitespace().skip(6);
        (words.next()? == inode).then(|| words.next())?
    })
}

/// What `ps` is asked for, a column each. (All in one `-o pid=,ppid=` would be one column to
/// procps: the process id under the heading ",ppid=".)
pub(super) const LISTED: [&str; 5] = ["pid=", "ppid=", "stat=", "tty=", "comm="];

pub(super) fn terminal(listed: &str) -> Option<String> {
    (!matches!(listed, "?" | "-")).then(|| listed.to_owned())
}

pub(super) fn device(number: u64) -> u64 {
    number
}

pub(super) fn program(pid: u32) -> Option<PathBuf> {
    std::fs::read_link(process(pid).join("exe")).ok()
}

pub(super) fn args(pid: u32) -> Option<String> {
    let all = std::fs::read(process(pid).join("cmdline")).ok()?;
    let line = String::from_utf8_lossy(&all).replace('\0', " ");
    Some(line.trim_end().to_owned())
}

pub(super) fn variable(pid: u32, name: &str) -> Option<String> {
    let all = std::fs::read(process(pid).join("environ")).ok()?;
    all.split(|b| *b == 0).find_map(|word| {
        let (key, value) = std::str::from_utf8(word).ok()?.split_once('=')?;
        (key == name).then(|| value.to_owned())
    })
}
