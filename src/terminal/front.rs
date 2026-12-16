//! Which program runs in a terminal in front of its shell.

/// The program in front of the shell `shell`, whose terminal has the process group `group` in
/// front. `None`: the shell is at its prompt.
#[cfg(unix)]
pub(super) fn program(shell: i32, group: i32) -> Option<String> {
    if group <= 0 || group == shell {
        return None;
    }
    let (parent, name) = process(group).unzip();
    // On macOS the shell that was started is `login`, which runs the real one.
    if cfg!(target_os = "macos") && parent == Some(shell) && process(shell).is_none_or(|(_, name)| name == "login") {
        return None;
    }
    // The first program of a pipe may have ended, and those of other users don't tell.
    Some(name.filter(|name| !name.is_empty()).unwrap_or_else(|| "A program".to_owned()))
}

/// The parent and the name of a process.
#[cfg(target_os = "macos")]
fn process(pid: i32) -> Option<(i32, String)> {
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as i32;
    // SAFETY: plain data, for which zeroes are valid; the kernel fills at most `size` bytes.
    let (info, filled) = unsafe {
        let mut info: libc::proc_bsdinfo = std::mem::zeroed();
        let filled = libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, (&raw mut info).cast(), size);
        (info, filled)
    };
    if filled != size {
        return None;
    }
    let name: Vec<u8> = info.pbi_name.iter().map(|c| *c as u8).take_while(|c| *c != 0).collect();
    Some((info.pbi_ppid as i32, String::from_utf8_lossy(&name).into_owned()))
}

#[cfg(all(unix, not(target_os = "macos")))]
fn process(pid: i32) -> Option<(i32, String)> {
    // "pid (name) state parent …", where the name may hold spaces and parentheses.
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (start, rest) = stat.rsplit_once(')')?;
    let parent = rest.split_whitespace().nth(1)?.parse().ok()?;
    Some((parent, start.split_once('(')?.1.to_owned()))
}

/// Windows has no program in front: any that the shell started and that still runs.
#[cfg(windows)]
pub(super) fn program(shell: u32) -> Option<String> {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
    };
    // SAFETY: the snapshot is closed once, after its last use; `entry` says its size and outlives the calls.
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            return None;
        }
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut found = None;
        let mut more = Process32FirstW(snapshot, &mut entry) != 0;
        while more && found.is_none() {
            if entry.th32ParentProcessID == shell {
                let len = entry.szExeFile.iter().position(|c| *c == 0).unwrap_or(entry.szExeFile.len());
                let name = String::from_utf16_lossy(&entry.szExeFile[..len]);
                let name = name.strip_suffix(".exe").unwrap_or(&name);
                // The console itself, not a command.
                if !name.eq_ignore_ascii_case("conhost") && !name.eq_ignore_ascii_case("OpenConsole") {
                    found = Some(name.to_owned());
                }
            }
            more = Process32NextW(snapshot, &mut entry) != 0;
        }
        CloseHandle(snapshot);
        found
    }
}
