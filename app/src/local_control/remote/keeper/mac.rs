//! What macOS itself says about processes.

use std::ffi::{c_int, c_void};
use std::os::unix::ffi::OsStringExt as _;
use std::path::PathBuf;

use super::Open;

/// Of `sys/proc_info.h`, which libc does not have: what is asked about an open file, and where in
/// the answer things stand. The same on both processors, and since macOS 10.11 at least.
const FILE: c_int = 1;
const FILE_AND_PATH: c_int = 2;
const SOCKET: c_int = 3;
const FILE_MODE: usize = 28;
const FILE_DEVICE: usize = 140;
const FILE_PATH: usize = 176;
const SOCKET_NUMBER: usize = 160;
const SOCKET_KIND: usize = 256;
const SOCKET_PEER: usize = 264;
/// The path in a `sockaddr_un`: of this end, and of the other.
const SOCKET_BOUND: usize = 282;
const SOCKET_THERE: usize = 537;
/// `SOCKINFO_UN`
const UNIX: u32 = 3;
const PATH_LONGEST: usize = 104;

/// An answer about an open file. Zeros where it was shorter.
struct Answer([u8; 1536]);

impl Answer {
    fn about(pid: u32, fd: i32, what: c_int) -> Option<Self> {
        let mut answer = Self([0; 1536]);
        let size = answer.0.len() as c_int;
        // SAFETY: the buffer is as large as is said, and written to only during the call.
        let got = unsafe {
            libc::proc_pidfdinfo(pid as c_int, fd, what, answer.0.as_mut_ptr().cast(), size)
        };
        (got > 0).then_some(answer)
    }

    fn part<const N: usize>(&self, at: usize) -> [u8; N] {
        self.0[at..at + N].try_into().unwrap_or([0; N])
    }

    fn number(&self, at: usize) -> u32 {
        u32::from_ne_bytes(self.part(at))
    }

    fn text(&self, at: usize, longest: usize) -> Vec<u8> {
        let end = (at + longest).min(self.0.len());
        let text = &self.0[at..end];
        let length = text.iter().position(|b| *b == 0).unwrap_or(text.len());
        text[..length].to_vec()
    }
}

pub(super) fn open_files(pid: u32) -> Vec<Open> {
    let each = size_of::<libc::proc_fdinfo>();
    let mut room = 256;
    let files = loop {
        let mut files = vec![
            libc::proc_fdinfo {
                proc_fd: 0,
                proc_fdtype: 0
            };
            room
        ];
        let size = (room * each) as c_int;
        // SAFETY: as above.
        let got = unsafe {
            libc::proc_pidinfo(
                pid as c_int,
                libc::PROC_PIDLISTFDS,
                0,
                files.as_mut_ptr().cast(),
                size,
            )
        };
        if got < size || room > 100_000 {
            files.truncate(usize::try_from(got).unwrap_or(0) / each);
            break files;
        }
        room *= 4;
    };
    let one = |file: &libc::proc_fdinfo| match file.proc_fdtype as c_int {
        libc::PROX_FDTYPE_SOCKET => {
            let said = Answer::about(pid, file.proc_fd, SOCKET)?;
            let path = |at| String::from_utf8_lossy(&said.text(at, PATH_LONGEST)).into_owned();
            (said.number(SOCKET_KIND) == UNIX).then(|| Open::Socket {
                own: u64::from_ne_bytes(said.part(SOCKET_NUMBER)),
                peer: u64::from_ne_bytes(said.part(SOCKET_PEER)),
                bound: path(SOCKET_BOUND),
                there: path(SOCKET_THERE),
            })
        }
        libc::PROX_FDTYPE_VNODE => {
            let said = Answer::about(pid, file.proc_fd, FILE)?;
            match u16::from_ne_bytes(said.part(FILE_MODE)) & libc::S_IFMT {
                libc::S_IFCHR => Some(Open::Device(said.number(FILE_DEVICE).into())),
                libc::S_IFIFO => {
                    let said = Answer::about(pid, file.proc_fd, FILE_AND_PATH)?;
                    let path = said.text(FILE_PATH, libc::PATH_MAX as usize);
                    Some(Open::Pipe(PathBuf::from(std::ffi::OsString::from_vec(
                        path,
                    ))))
                }
                _ => None,
            }
        }
        _ => None,
    };
    files.iter().filter_map(one).collect()
}

/// What `ps` is asked for. Not for a terminal's name: it looks each one up among all there are,
/// which takes it a second where many tabs are open.
pub(super) const LISTED: &str = "pid=,ppid=,stat=,tdev=,comm=";

/// The name of a terminal from the number of its device: `16/3` is `ttys003`.
pub(super) fn terminal(listed: &str) -> Option<String> {
    let (major, minor) = listed.split_once('/')?;
    let (major, minor): (i32, u32) = (major.parse().ok()?, minor.parse().ok()?);
    static OF_TABS: std::sync::LazyLock<Option<i32>> = std::sync::LazyLock::new(|| {
        use std::os::unix::fs::MetadataExt as _;
        let first = std::fs::metadata("/dev/ttys000").ok()?;
        Some(libc::major(first.rdev() as libc::dev_t))
    });
    Some(match *OF_TABS == Some(major) {
        true => format!("ttys{minor:03}"),
        false => listed.to_owned(),
    })
}

/// The number of a device, as `open_files` gives it.
pub(super) fn device(number: u64) -> u64 {
    number & u64::from(u32::MAX)
}

/// The file a process was started from.
pub(super) fn program(pid: u32) -> Option<PathBuf> {
    let mut path = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: as above.
    let got =
        unsafe { libc::proc_pidpath(pid as c_int, path.as_mut_ptr().cast(), path.len() as u32) };
    path.truncate(usize::try_from(got).ok().filter(|got| *got > 0)?);
    Some(PathBuf::from(std::ffi::OsString::from_vec(path)))
}

/// One variable of a process's environment.
pub(super) fn variable(pid: u32, name: &str) -> Option<String> {
    let mut what = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid as c_int];
    let mut ask = |out: *mut c_void, size: &mut usize| {
        // SAFETY: `size` says how large `out` is; without one only the size is asked for.
        unsafe { libc::sysctl(what.as_mut_ptr(), 3, out, size, std::ptr::null_mut(), 0) == 0 }
    };
    let mut size = 0;
    if !ask(std::ptr::null_mut(), &mut size) {
        return None;
    }
    let mut all = vec![0u8; size];
    if !ask(all.as_mut_ptr().cast(), &mut size) {
        return None;
    }
    all.truncate(size);
    // How many arguments, the program's path and zeros, the arguments, the environment.
    let count = i32::from_ne_bytes(all.get(..4)?.try_into().ok()?);
    let mut words = all.get(4..)?.split(|b| *b == 0);
    words.next()?;
    words
        .skip_while(|word| word.is_empty())
        .skip(usize::try_from(count).ok()?)
        .find_map(|word| {
            let (key, value) = std::str::from_utf8(word).ok()?.split_once('=')?;
            (key == name).then(|| value.to_owned())
        })
}
