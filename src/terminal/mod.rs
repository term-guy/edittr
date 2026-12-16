//! The built-in terminal: a program in a pseudoterminal and its screen. `alacritty_terminal`
//! reads and writes the PTY on its own thread; the UI only draws the screen (`view.rs`).

mod front;
pub(crate) mod keys;
mod lines;
pub(crate) mod links;
pub(crate) mod view;

use alacritty_terminal::event::{Event, EventListener, OnResize, WindowSize};
use alacritty_terminal::event_loop::{EventLoop, EventLoopSender, Msg};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::sync::FairMutex;
use alacritty_terminal::term::{self, Term, TermMode};
use alacritty_terminal::tty::{self, ChildEvent, EventedPty, EventedReadWrite};
use alacritty_terminal::vte::ansi::{Processor, Rgb};
use eframe::egui;
use std::collections::HashMap;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

const SCROLLBACK: usize = 10_000;
/// A hidden terminal still needs a frame now and then (its title, its exit, task output).
const HIDDEN_REPAINT: Duration = Duration::from_millis(250);
/// How long a shell may take to its first prompt before it is typed to anyway.
const PROMPT_TIMEOUT: Duration = Duration::from_secs(2);

/// Called on the PTY thread with every finished line of output, without escape sequences.
pub(crate) type OnLine = Box<dyn FnMut(&str) + Send>;

#[derive(Default)]
pub(crate) struct Launch {
    /// Program and arguments; `None`: the user's shell.
    pub command: Option<(String, Vec<String>)>,
    pub cwd: PathBuf,
    pub env: Vec<(String, String)>,
    pub on_line: Option<OnLine>,
    /// Shown above the program's output.
    pub banner: Option<String>,
}

pub(crate) struct Terminal {
    ctx: egui::Context,
    term: Arc<FairMutex<Term<Proxy>>>,
    sender: EventLoopSender,
    events: Receiver<Event>,
    visible: Arc<AtomicBool>,
    size: (usize, usize),
    pub(crate) cwd: PathBuf,
    /// Set by the program (shells show the folder or the running command).
    pub(crate) title: Option<String>,
    exit: Option<Option<i32>>,
    started: Instant,
    /// Lines to run once the shell shows its prompt.
    queued: Vec<String>,
    /// It got that far.
    prompted: bool,
    view: view::State,
    /// The PTY, to ask which program is in front.
    #[cfg(unix)]
    pty: Option<std::fs::File>,
    /// The process that was started.
    pid: u32,
}

/// Passes the terminal's events on to the UI. Its methods run on the PTY thread.
#[derive(Clone)]
struct Proxy {
    ctx: egui::Context,
    events: Sender<Event>,
    /// Replies to the program's queries go straight back, also while no frame is drawn.
    reply: Arc<OnceLock<EventLoopSender>>,
    visible: Arc<AtomicBool>,
}

impl EventListener for Proxy {
    fn send_event(&self, event: Event) {
        match event {
            Event::PtyWrite(text) => {
                if let Some(pty) = self.reply.get() {
                    let _ = pty.send(Msg::Input(text.into_bytes().into()));
                }
                return;
            }
            Event::Wakeup | Event::MouseCursorDirty | Event::CursorBlinkingChange => {}
            event => {
                let _ = self.events.send(event);
            }
        }
        if self.visible.load(Ordering::Relaxed) {
            self.ctx.request_repaint();
        } else {
            self.ctx.request_repaint_after(HIDDEN_REPAINT);
        }
    }
}

/// The PTY, also passing what the program prints to a task's problem matcher.
struct Tee {
    pty: tty::Pty,
    lines: Option<lines::Lines>,
}

impl Read for Tee {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let read = self.pty.reader().read(buf);
        // Linux reports the end of the program as an error, on which the PTY thread drops what it
        // has read but not shown yet (the screen was locked): its last output. Nothing more to
        // read keeps that, and the program's exit is reported separately.
        #[cfg(target_os = "linux")]
        let read = read.map_err(|err| match err.raw_os_error() {
            Some(libc::EIO) => io::ErrorKind::WouldBlock.into(),
            _ => err,
        });
        let n = read?;
        if let Some(lines) = &mut self.lines {
            lines.feed(&buf[..n]);
        }
        Ok(n)
    }
}

impl EventedReadWrite for Tee {
    type Reader = Self;
    type Writer = <tty::Pty as EventedReadWrite>::Writer;

    unsafe fn register(&mut self, poll: &Arc<polling::Poller>, event: polling::Event, mode: polling::PollMode) -> io::Result<()> {
        // SAFETY: the caller keeps `self`, and with it the PTY's handles, alive while registered.
        unsafe { self.pty.register(poll, event, mode) }
    }

    fn reregister(&mut self, poll: &Arc<polling::Poller>, event: polling::Event, mode: polling::PollMode) -> io::Result<()> {
        self.pty.reregister(poll, event, mode)
    }

    fn deregister(&mut self, poll: &Arc<polling::Poller>) -> io::Result<()> {
        self.pty.deregister(poll)
    }

    fn reader(&mut self) -> &mut Self {
        self
    }

    fn writer(&mut self) -> &mut Self::Writer {
        self.pty.writer()
    }
}

impl EventedPty for Tee {
    fn next_child_event(&mut self) -> Option<ChildEvent> {
        self.pty.next_child_event()
    }
}

impl OnResize for Tee {
    fn on_resize(&mut self, size: WindowSize) {
        self.pty.on_resize(size);
    }
}

fn print(term: &FairMutex<Term<Proxy>>, text: &str) {
    Processor::<alacritty_terminal::vte::ansi::StdSyncHandler>::new().advance(&mut *term.lock(), text.as_bytes());
}

struct Size(usize, usize);

impl Dimensions for Size {
    fn total_lines(&self) -> usize {
        self.1
    }

    fn screen_lines(&self) -> usize {
        self.1
    }

    fn columns(&self) -> usize {
        self.0
    }
}

fn window_size((cols, rows): (usize, usize)) -> WindowSize {
    WindowSize {
        num_lines: rows as u16,
        num_cols: cols as u16,
        cell_width: 8,
        cell_height: 16,
    }
}

fn environment(extra: Vec<(String, String)>) -> HashMap<String, String> {
    let mut env = HashMap::from([
        ("TERM".to_owned(), "xterm-256color".to_owned()),
        ("COLORTERM".to_owned(), "truecolor".to_owned()),
        ("TERM_PROGRAM".to_owned(), "edittr".to_owned()),
        ("TERM_PROGRAM_VERSION".to_owned(), env!("CARGO_PKG_VERSION").to_owned()),
    ]);
    // An app opened from the Dock has no locale, and programs then print "?" for non-ASCII text.
    if cfg!(target_os = "macos") && ["LC_ALL", "LC_CTYPE", "LANG"].iter().all(|name| std::env::var_os(name).is_none()) {
        env.insert("LANG".to_owned(), "en_US.UTF-8".to_owned());
    }
    env.extend(extra);
    env
}

impl Terminal {
    pub(crate) fn start(ctx: &egui::Context, launch: Launch) -> Result<Self, String> {
        // The PTY ignores a folder it can't enter, and the program would run in edittr's own.
        if !launch.cwd.is_dir() {
            return Err(format!("no folder {}", launch.cwd.display()));
        }
        // The first frame sets the real size.
        let size = (80, 24);
        // cmd.exe doesn't understand escaped quotes: its command line goes through as it is.
        #[cfg(windows)]
        let escape_args = !launch
            .command
            .as_ref()
            .and_then(|(program, _)| Path::new(program).file_stem())
            .is_some_and(|name| name.eq_ignore_ascii_case("cmd"));
        let options = tty::Options {
            shell: launch.command.map(|(program, args)| tty::Shell::new(program, args)),
            working_directory: Some(launch.cwd.clone()),
            drain_on_exit: true,
            env: environment(launch.env),
            #[cfg(windows)]
            escape_args,
        };
        let pty = tty::new(&options, window_size(size), 0).map_err(|err| format!("Could not start the terminal: {err}"))?;
        #[cfg(unix)]
        let (pty_file, pid) = (pty.file().try_clone().ok(), pty.child().id());
        #[cfg(windows)]
        let pid = pty.child_watcher().pid().map_or(0, |pid| pid.get());
        let (tx, events) = channel();
        let visible = Arc::new(AtomicBool::new(true));
        let proxy = Proxy {
            ctx: ctx.clone(),
            events: tx,
            reply: Arc::default(),
            visible: visible.clone(),
        };
        let config = term::Config {
            scrolling_history: SCROLLBACK,
            ..Default::default()
        };
        let term = Arc::new(FairMutex::new(Term::new(config, &Size(size.0, size.1), proxy.clone())));
        if let Some(banner) = &launch.banner {
            print(&term, banner);
        }
        let tee = Tee {
            pty,
            lines: launch.on_line.map(lines::Lines::new),
        };
        let pump =
            EventLoop::new(term.clone(), proxy.clone(), tee, true, false).map_err(|err| format!("Could not start the terminal: {err}"))?;
        let sender = pump.channel();
        let _ = proxy.reply.set(sender.clone());
        // Not joined: the thread hangs up the program and waits for it when told to shut down.
        drop(pump.spawn());
        Ok(Self {
            ctx: ctx.clone(),
            term,
            sender,
            events,
            visible,
            size,
            cwd: launch.cwd,
            title: None,
            exit: None,
            started: Instant::now(),
            queued: Vec::new(),
            prompted: false,
            view: view::State::default(),
            #[cfg(unix)]
            pty: pty_file,
            pid,
        })
    }

    /// Whether the program still runs.
    pub(crate) fn running(&self) -> bool {
        self.exit.is_none()
    }

    /// The exit code, once the program ended (`None` inside: killed by a signal).
    pub(crate) fn exit_code(&self) -> Option<Option<i32>> {
        self.exit
    }

    pub(crate) fn set_visible(&self, visible: bool) {
        self.visible.store(visible, Ordering::Relaxed);
    }

    /// Show `text` as if the program had printed it.
    pub(crate) fn print(&self, text: &str) {
        print(&self.term, text);
    }

    /// Handle what the program asked for since the last frame. True once it has ended and all
    /// its output is on the screen.
    pub(crate) fn poll(&mut self, colors: &view::Colors) -> bool {
        let mut ended = false;
        while let Ok(event) = self.events.try_recv() {
            match event {
                Event::Title(title) => self.title = Some(title).filter(|t| !t.trim().is_empty()),
                Event::ResetTitle => self.title = None,
                // OSC 52: a program (tmux, vim over ssh) copies. Reading the clipboard stays off.
                Event::ClipboardStore(_, text) => self.ctx.copy_text(text),
                Event::ColorRequest(index, format) => {
                    let c = colors.index(index);
                    self.write(format(Rgb {
                        r: c.r(),
                        g: c.g(),
                        b: c.b(),
                    }));
                }
                Event::TextAreaSizeRequest(format) => self.write(format(window_size(self.size))),
                Event::ChildExit(status) => self.exit = Some(status.code()),
                // Without a status (Windows can't always tell): still ended.
                Event::Exit => {
                    self.exit = self.exit.or(Some(None));
                    ended = true;
                }
                _ => {}
            }
        }
        self.run_queued();
        ended
    }

    /// Run `line` in this shell. One that is still starting drops what is typed to it, so the
    /// line waits for the prompt: shells turn bracketed paste on there.
    pub(crate) fn run_line(&mut self, line: String) {
        self.queued.push(line);
        self.run_queued();
    }

    fn run_queued(&mut self) {
        if self.queued.is_empty() {
            return;
        }
        if !self.prompted {
            let waited = self.started.elapsed();
            // Windows keeps early input, and PowerShell never turns bracketed paste on.
            if cfg!(unix) && !self.mode().contains(TermMode::BRACKETED_PASTE) && waited < PROMPT_TIMEOUT {
                self.ctx.request_repaint_after(PROMPT_TIMEOUT - waited);
                return;
            }
            self.prompted = true;
        }
        for line in std::mem::take(&mut self.queued) {
            self.paste(&line);
            self.write("\r");
        }
    }

    /// Send bytes to the program.
    pub(crate) fn write(&self, bytes: impl Into<Vec<u8>>) {
        let bytes = bytes.into();
        if !bytes.is_empty() && self.running() {
            let _ = self.sender.send(Msg::Input(bytes.into()));
        }
    }

    /// Keyboard input: also goes back to the prompt and drops the selection.
    pub(crate) fn input(&self, bytes: impl Into<Vec<u8>>) {
        {
            let mut term = self.term.lock();
            term.scroll_display(Scroll::Bottom);
            term.selection = None;
        }
        self.write(bytes);
    }

    pub(crate) fn paste(&self, text: &str) {
        let bracketed = self.mode().contains(TermMode::BRACKETED_PASTE);
        self.input(keys::paste(text, bracketed));
    }

    /// The folder the program in front (usually the shell) is in now, when the system tells.
    pub(crate) fn current_dir(&self) -> Option<PathBuf> {
        #[cfg(unix)]
        return self.front_group().filter(|pid| *pid > 0).and_then(process_dir);
        #[cfg(not(unix))]
        None
    }

    /// The process group in front.
    #[cfg(unix)]
    fn front_group(&self) -> Option<i32> {
        use std::os::fd::AsRawFd;
        let pty = self.pty.as_ref().filter(|_| self.running())?;
        // SAFETY: the file keeps the descriptor open.
        Some(unsafe { libc::tcgetpgrp(pty.as_raw_fd()) })
    }

    /// The name of the command that runs in this shell. `None`: it waits for one, or has ended.
    pub(crate) fn command(&self) -> Option<String> {
        #[cfg(unix)]
        return front::program(self.pid as i32, self.front_group()?);
        #[cfg(windows)]
        return (self.running() && self.pid != 0).then(|| front::program(self.pid)).flatten();
    }

    pub(crate) fn mode(&self) -> TermMode {
        *self.term.lock().mode()
    }

    /// Forget the scrollback, and have the program redraw its prompt at the top.
    pub(crate) fn clear(&self) {
        {
            let mut term = self.term.lock();
            term.selection = None;
            if !term.mode().contains(TermMode::ALT_SCREEN) {
                term.grid_mut().clear_history();
            }
        }
        // Ctrl+L: the shell knows its prompt, possibly several lines high, better than we do.
        self.write("\x0c");
    }

    fn resize(&mut self, size: (usize, usize)) {
        if size == self.size {
            return;
        }
        self.size = size;
        self.term.lock().resize(Size(size.0, size.1));
        if self.running() {
            let _ = self.sender.send(Msg::Resize(window_size(size)));
        }
    }

    /// End the program, as closing a terminal window does. Its output stays.
    pub(crate) fn stop(&mut self) {
        let _ = self.sender.send(Msg::Shutdown);
        #[cfg(unix)]
        {
            // The program is only hung up once nobody holds the PTY.
            self.pty = None;
        }
        if self.running() {
            // The PTY thread stops listening, so nothing else reports the end.
            self.exit = Some(None);
            self.term.lock().exit();
        }
    }

    #[cfg(all(test, unix))]
    pub(crate) fn text(&self) -> String {
        let term = self.term.lock();
        let (top, bottom) = (term.topmost_line(), term.bottommost_line());
        let last = term.last_column();
        term.bounds_to_string(
            alacritty_terminal::index::Point::new(top, alacritty_terminal::index::Column(0)),
            alacritty_terminal::index::Point::new(bottom, last),
        )
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(target_os = "macos")]
fn process_dir(pid: i32) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let size = std::mem::size_of::<libc::proc_vnodepathinfo>();
    // SAFETY: plain data, for which zeroes are valid; the kernel fills at most `size` bytes.
    let (info, filled) = unsafe {
        let mut info: libc::proc_vnodepathinfo = std::mem::zeroed();
        let filled = libc::proc_pidinfo(pid, libc::PROC_PIDVNODEPATHINFO, 0, (&raw mut info).cast(), size as i32);
        (info, filled)
    };
    if filled != size as i32 {
        return None;
    }
    let path: Vec<u8> = info
        .pvi_cdir
        .vip_path
        .iter()
        .flatten()
        .map(|c| *c as u8)
        .take_while(|c| *c != 0)
        .collect();
    (!path.is_empty()).then(|| PathBuf::from(std::ffi::OsStr::from_bytes(&path)))
}

#[cfg(all(unix, not(target_os = "macos")))]
fn process_dir(pid: i32) -> Option<PathBuf> {
    std::fs::read_link(format!("/proc/{pid}/cwd")).ok()
}

/// The file `path`, as printed in a terminal, in the first of `dirs` that has it.
pub(crate) fn resolve_path<'a>(path: &str, dirs: impl IntoIterator<Item = &'a Path>) -> Option<PathBuf> {
    let expanded = match path.strip_prefix("~/") {
        Some(rest) => dirs::home_dir()?.join(rest),
        None => PathBuf::from(path),
    };
    dirs.into_iter()
        .map(|dir| dir.join(&expanded))
        .find(|path| path.is_file())
        .and_then(|path| crate::workspace::canonical(&path).ok())
}
