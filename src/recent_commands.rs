//! The commands last run from the command palette, saved by title (most recent first).

use crate::commands::{self, COMMANDS, Command};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Few enough that the rest of the palette keeps its familiar order.
const MAX: usize = 10;

#[derive(Default)]
pub(crate) struct RecentCommands(Vec<String>);

/// The list's file. Neither the tests nor the screenshot tour touch the user's.
fn file() -> Option<PathBuf> {
    if cfg!(test) || !crate::session::enabled() {
        return None;
    }
    Some(dirs::config_dir()?.join("edittr").join("recent-commands.txt"))
}

impl RecentCommands {
    pub(crate) fn load() -> Self {
        Self(file().map(|file| read(&file)).unwrap_or_default())
    }

    /// Put `command` first, and save it in the background.
    pub(crate) fn record(&mut self, command: Command) {
        // Choosing the palette inside the palette says nothing.
        if command == Command::Palette {
            return;
        }
        let title = commands::entry(command).title;
        touch(&mut self.0, title);
        if let Some(file) = file() {
            std::thread::spawn(move || save(&file, title));
        }
    }

    /// Position of a command in the list (0: the last one used).
    pub(crate) fn position(&self, title: &str) -> Option<usize> {
        self.0.iter().position(|recent| recent == title)
    }
}

fn touch(list: &mut Vec<String>, title: &str) {
    list.retain(|recent| recent != title);
    list.insert(0, title.to_owned());
    list.truncate(MAX);
}

/// The saved titles that are still commands (a title can change between versions).
fn read(file: &Path) -> Vec<String> {
    let text = std::fs::read_to_string(file).unwrap_or_default();
    let mut list: Vec<String> = Vec::new();
    for title in text.lines() {
        if list.len() < MAX && COMMANDS.iter().any(|entry| entry.title == title) && !list.iter().any(|recent| recent == title) {
            list.push(title.to_owned());
        }
    }
    list
}

/// Adds to what the file holds now, so windows don't drop each other's commands.
fn save(file: &Path, title: &str) {
    static SAVING: Mutex<()> = Mutex::new(());
    let _guard = SAVING.lock().unwrap_or_else(|e| e.into_inner());
    let mut list = read(file);
    touch(&mut list, title);
    let _ = crate::workspace::write_config(file, &(list.join("\n") + "\n"));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_commands_are_most_recent_first_capped_and_valid() {
        let dir = std::env::temp_dir().join(format!("edittr-recent-commands-{}", std::process::id()));
        let file = dir.join("recent-commands.txt");
        assert!(read(&file).is_empty());
        for entry in &COMMANDS[1..=MAX + 2] {
            save(&file, entry.title);
        }
        save(&file, COMMANDS[MAX].title);
        let list = read(&file);
        assert_eq!(list.len(), MAX);
        assert_eq!(list[..2], [COMMANDS[MAX].title, COMMANDS[MAX + 2].title]);

        std::fs::write(&file, format!("No such command\n{0}\n{0}\n", COMMANDS[2].title)).unwrap();
        assert_eq!(read(&file), [COMMANDS[2].title]);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
