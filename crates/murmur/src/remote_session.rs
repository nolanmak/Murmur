//! Whether this Mac is being controlled from another machine right now.
//!
//! A remote-desktop client forwards its keyboard, Control included, so the
//! controlled Mac would start a dictation every time Control is held at the
//! other end and send its own microphone to the speech provider. Dictation
//! is refused while a session is open. The Mac doing the controlling is not
//! affected: there, dictating into the RustDesk window is a feature
//! (`remote_review`).

use std::path::PathBuf;

/// One running process: its executable and the arguments after it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Process {
    pub path: PathBuf,
    pub args: Vec<String>,
}

/// What is controlling this Mac.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemoteControl {
    RustDesk,
    ScreenSharing,
}

impl RemoteControl {
    /// Shown instead of starting a dictation.
    #[must_use]
    pub const fn message(self) -> &'static str {
        match self {
            Self::RustDesk => "Dictation is off while this Mac is controlled through RustDesk",
            Self::ScreenSharing => {
                "Dictation is off while this Mac is controlled through Screen Sharing"
            }
        }
    }
}

/// The remote session open on this Mac, if any, judged from its processes.
///
/// - RustDesk runs its connection manager (`RustDesk --cm`) only while a
///   peer is connected to this Mac. The main process alone means it is
///   waiting for connections, or that this Mac is the one controlling.
/// - macOS Screen Sharing runs `screensharingd` for a session. The Remote
///   Management agent (`ARDAgent`) runs whenever the service is on, so it
///   says nothing.
#[must_use]
pub fn controlled_by(processes: &[Process]) -> Option<RemoteControl> {
    let name = |p: &Process| {
        p.path
            .file_name()
            .map(|n| n.to_string_lossy().to_lowercase())
            .unwrap_or_default()
    };
    if processes
        .iter()
        .any(|p| name(p) == "rustdesk" && p.args.iter().any(|a| a == "--cm"))
    {
        return Some(RemoteControl::RustDesk);
    }
    if processes.iter().any(|p| name(p) == "screensharingd") {
        return Some(RemoteControl::ScreenSharing);
    }
    None
}

/// The remote session open on this Mac right now. Cheap enough to ask at
/// each dictation start (one process-table walk, a few milliseconds).
#[must_use]
pub fn current() -> Option<RemoteControl> {
    controlled_by(&running())
}

/// Every process this user can see. Arguments are read only where the
/// system allows it (not for other users' processes), which is all a
/// RustDesk session needs; `screensharingd` is matched by path.
#[cfg(target_os = "macos")]
#[must_use]
pub fn running() -> Vec<Process> {
    let mut pids = vec![0 as libc::pid_t; 8192];
    // SAFETY: the buffer is valid for its byte length.
    let count = unsafe {
        libc::proc_listallpids(
            pids.as_mut_ptr().cast(),
            i32::try_from(pids.len() * std::mem::size_of::<libc::pid_t>()).unwrap_or(i32::MAX),
        )
    };
    let count = usize::try_from(count).unwrap_or(0).min(pids.len());
    pids[..count]
        .iter()
        .filter(|&&pid| pid > 0)
        .filter_map(|&pid| {
            let path = path_of(pid)?;
            Some(Process {
                args: args_of(pid),
                path,
            })
        })
        .collect()
}

#[cfg(not(target_os = "macos"))]
#[must_use]
pub fn running() -> Vec<Process> {
    Vec::new()
}

#[cfg(target_os = "macos")]
fn path_of(pid: libc::pid_t) -> Option<PathBuf> {
    let mut buffer = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: the buffer is valid for its length.
    let len = unsafe {
        libc::proc_pidpath(
            pid,
            buffer.as_mut_ptr().cast(),
            u32::try_from(buffer.len()).ok()?,
        )
    };
    let len = usize::try_from(len).ok().filter(|&l| l > 0)?;
    buffer.truncate(len);
    Some(PathBuf::from(String::from_utf8(buffer).ok()?))
}

/// `KERN_PROCARGS2`: `argc`, the executable path, padding, then `argc`
/// NUL-terminated arguments starting with `argv[0]`, which is dropped.
#[cfg(target_os = "macos")]
fn args_of(pid: libc::pid_t) -> Vec<String> {
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    let mut size: libc::size_t = 0;
    // SAFETY: a size query with a null buffer.
    if unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            std::ptr::null_mut(),
            &raw mut size,
            std::ptr::null_mut(),
            0,
        )
    } != 0
        || size < 4
    {
        return Vec::new();
    }
    let mut buffer = vec![0u8; size];
    // SAFETY: the buffer is valid for `size` bytes.
    if unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            buffer.as_mut_ptr().cast(),
            &raw mut size,
            std::ptr::null_mut(),
            0,
        )
    } != 0
    {
        return Vec::new();
    }
    buffer.truncate(size);
    parse_procargs(&buffer)
}

/// The arguments after `argv[0]` in a `KERN_PROCARGS2` buffer.
#[must_use]
pub fn parse_procargs(buffer: &[u8]) -> Vec<String> {
    let Some(head) = buffer.get(..4) else {
        return Vec::new();
    };
    let argc = i32::from_ne_bytes([head[0], head[1], head[2], head[3]]);
    let Ok(argc) = usize::try_from(argc) else {
        return Vec::new();
    };
    let rest = &buffer[4..];
    // Skip the executable path and the NUL padding after it.
    let Some(end) = rest.iter().position(|&b| b == 0) else {
        return Vec::new();
    };
    let Some(start) = rest[end..].iter().position(|&b| b != 0) else {
        return Vec::new();
    };
    rest[end + start..]
        .split(|&b| b == 0)
        .take(argc)
        .skip(1)
        .map(|arg| String::from_utf8_lossy(arg).into_owned())
        .collect()
}
