//! Show a file in the system file manager, selected (Finder, File Explorer, or the
//! Linux file manager through the FileManager1 D-Bus interface, else its folder).

use std::path::{Path, PathBuf};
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

/// `path` as the file manager needs it: absolute, with Windows separators and without the
/// `\\?\` prefix (File Explorer ignores `/select,` with anything else and opens a default
/// folder, often the Desktop). A file that is gone (renamed, deleted) gives its closest folder.
fn target(path: &Path) -> PathBuf {
    let mut path = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    if cfg!(windows) {
        path = crate::workspace::plain_path(Path::new(&path.to_string_lossy().replace('/', "\\")));
    }
    let mut shown = path.as_path();
    while !shown.exists()
        && let Some(parent) = shown.parent()
    {
        shown = parent;
    }
    shown.to_path_buf()
}

/// Show `path` in the file manager. Blocks until the launcher returns: run it off the UI thread.
pub(crate) fn reveal(path: &Path) -> Result<(), String> {
    let path = &target(path);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn targets_are_absolute_and_exist() {
        let dir = std::env::temp_dir().join(format!("edittr-reveal-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        let file = dir.join("sub").join("a.txt");
        std::fs::write(&file, "x").unwrap();
        assert_eq!(target(&file), file);
        // Gone: its closest existing folder.
        assert_eq!(target(&dir.join("sub").join("gone").join("b.txt")), dir.join("sub"));
        // Mixed separators, as from `repo.join("src/a.txt")`.
        let mixed = PathBuf::from(format!("{}/sub/a.txt", dir.display()));
        assert_eq!(target(&mixed), if cfg!(windows) { file.clone() } else { mixed.clone() });
        assert!(target(Path::new("relative-name")).is_absolute());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
