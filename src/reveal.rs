//! Show a file in the system file manager, selected (Finder, File Explorer, or the
//! Linux file manager through the FileManager1 D-Bus interface, else its folder).

use std::path::Path;
use std::process::{Command, Stdio};

/// The menu label for the platform's file manager.
pub(crate) const LABEL: &str = if cfg!(target_os = "macos") {
    "Reveal in Finder"
} else if cfg!(windows) {
    "Reveal in File Explorer"
} else {
    "Open Containing Folder"
};

fn quiet(mut command: Command) -> Command {
    command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
}

#[cfg(target_os = "macos")]
fn commands(path: &Path) -> Vec<Command> {
    let mut open = Command::new("open");
    open.arg("-R").arg(path);
    vec![open]
}

#[cfg(windows)]
fn commands(path: &Path) -> Vec<Command> {
    use std::os::windows::process::CommandExt;
    let mut explorer = Command::new("explorer.exe");
    // explorer wants /select,"C:\path with spaces" as written: no quoting around the whole argument.
    explorer.raw_arg(format!("/select,\"{}\"", path.display()));
    vec![explorer]
}

#[cfg(not(any(target_os = "macos", windows)))]
fn commands(path: &Path) -> Vec<Command> {
    let mut list = Vec::new();
    if let Ok(url) = url::Url::from_file_path(path) {
        let mut dbus = Command::new("dbus-send");
        dbus.args([
            "--session",
            "--print-reply",
            "--dest=org.freedesktop.FileManager1",
            "--type=method_call",
            "/org/freedesktop/FileManager1",
            "org.freedesktop.FileManager1.ShowItems",
        ])
        .arg(format!("array:string:{url}"))
        .arg("string:");
        list.push(dbus);
    }
    let folder = if path.is_dir() { path } else { path.parent().unwrap_or(path) };
    let mut open = Command::new("xdg-open");
    open.arg(folder);
    list.push(open);
    list
}

/// Show `path` in the file manager. Blocks until the launcher returns: run it off the UI thread.
pub(crate) fn reveal(path: &Path) -> Result<(), String> {
    let mut last = String::from("no file manager found");
    for command in commands(path) {
        let mut command = quiet(command);
        match command.status() {
            // explorer.exe exits with 1 even when it showed the file.
            Ok(status) if status.success() || cfg!(windows) => return Ok(()),
            Ok(status) => last = format!("{} exited with {status}", command.get_program().to_string_lossy()),
            Err(err) => last = format!("{}: {err}", command.get_program().to_string_lossy()),
        }
    }
    Err(format!("Could not show {} in the file manager: {last}", path.display()))
}
