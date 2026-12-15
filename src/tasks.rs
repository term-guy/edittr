//! Workspace task discovery, dependency ordering, and translation into terminal launches.

use crate::diagnostics::{Diagnostic, Severity};
use regex::Regex;
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::{env, fs, io};

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Group {
    Build,
    Test,
    Other(String),
}

#[derive(Clone, Debug)]
pub(crate) struct Task {
    pub label: String,
    pub detail: Option<String>,
    pub source: &'static str,
    pub group: Option<Group>,
    pub is_default: bool,
    pub hide: bool,
    pub background: bool,
    pub depends_on: Vec<String>,
    pub sequence: bool,
    pub presentation: Presentation,
    kind: String,
    command: Option<Word>,
    args: Vec<Word>,
    options: Value,
    matchers: Value,
    unsupported_dependency: bool,
    default_build: Option<String>,
}

#[derive(Clone, Debug)]
pub(crate) struct Presentation {
    pub reveal: Reveal,
    pub focus: bool,
    pub echo: bool,
    pub close: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Reveal {
    Always,
    Silent,
    Never,
}

#[derive(Clone, Debug)]
pub(crate) struct File {
    pub tasks: Vec<Task>,
    pub inputs: Vec<Input>,
}

#[derive(Clone, Debug)]
pub(crate) struct Input {
    pub id: String,
    pub description: String,
    pub kind: InputKind,
}

#[derive(Clone, Debug)]
pub(crate) enum InputKind {
    Prompt {
        default: String,
        password: bool,
    },
    Pick {
        options: Vec<(String, String)>,
        default: Option<String>,
    },
    Unsupported(String),
}

#[derive(Clone, Copy, Debug)]
enum Quoting {
    Auto,
    Escape,
    Strong,
    Weak,
}

#[derive(Clone, Debug)]
struct Word {
    value: String,
    quoting: Quoting,
}

impl Word {
    fn parse(value: &Value) -> Option<Self> {
        let quoting = match value["quoting"].as_str() {
            Some("escape") => Quoting::Escape,
            Some("strong") => Quoting::Strong,
            Some("weak") => Quoting::Weak,
            _ => Quoting::Auto,
        };
        Some(Self {
            value: value.as_str().or_else(|| value["value"].as_str())?.into(),
            quoting,
        })
    }

    fn plain(value: impl Into<String>) -> Self {
        Self {
            value: value.into(),
            quoting: Quoting::Auto,
        }
    }
}

fn string(value: &Value) -> Option<String> {
    value.as_str().map(str::to_owned)
}

fn flag(value: &Value) -> bool {
    value.as_bool() == Some(true)
}

fn items(value: &Value) -> &[Value] {
    match value {
        Value::Array(array) => array,
        Value::Null => &[],
        item => std::slice::from_ref(item),
    }
}

/// Mask JSONC syntax with spaces so serde's error positions still refer to the original file.
fn jsonc(text: &str) -> Result<Value, String> {
    let text = text.trim_start_matches('\u{feff}');
    let bytes = text.as_bytes();
    let mut clean = bytes.to_vec();
    let mut i = 0;
    let mut previous = None;
    let mut comma = None;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => {
                i += 1;
                while i < bytes.len() {
                    let byte = bytes[i];
                    i += 1;
                    match byte {
                        b'\\' => i = (i + 1).min(bytes.len()),
                        b'"' => break,
                        _ => {}
                    }
                }
                previous = Some(b'"');
                comma = None;
                continue;
            }
            b'/' if bytes.get(i + 1) == Some(&b'/') => {
                let end = bytes[i..]
                    .iter()
                    .position(|&b| b == b'\n' || b == b'\r')
                    .map_or(bytes.len(), |n| i + n);
                clean[i..end].fill(b' ');
                i = end;
                continue;
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                let Some(end) = bytes[i + 2..].windows(2).position(|pair| pair == b"*/") else {
                    let line = bytes[..i].iter().filter(|&&b| b == b'\n').count() + 1;
                    return Err(format!("unterminated block comment at line {line}"));
                };
                let end = i + end + 4;
                for byte in &mut clean[i..end] {
                    if !matches!(*byte, b'\r' | b'\n') {
                        *byte = b' ';
                    }
                }
                i = end;
                continue;
            }
            byte if byte.is_ascii_whitespace() => {}
            byte => {
                if matches!(byte, b']' | b'}')
                    && let Some(index) = comma
                {
                    clean[index] = b' ';
                }
                comma = if byte == b',' && !matches!(previous, None | Some(b'[' | b'{' | b',' | b':')) {
                    Some(i)
                } else {
                    None
                };
                previous = Some(byte);
            }
        }
        i += 1;
    }
    serde_json::from_slice(&clean).map_err(|err| err.to_string())
}

/// Arrays and command words are replaced as units. Options and presentation inherit individual settings.
fn overlay(base: &mut Value, overrides: &Value) {
    fn merge(base: &mut Map<String, Value>, overrides: &Map<String, Value>, nested: &[&str]) {
        for (key, value) in overrides {
            if nested.contains(&key.as_str())
                && let Some(target) = base.get_mut(key).and_then(Value::as_object_mut)
                && let Some(properties) = value.as_object()
            {
                merge(target, properties, &["env", "shell"]);
            } else {
                base.insert(key.clone(), value.clone());
            }
        }
    }

    if let (Some(base), Some(overrides)) = (base.as_object_mut(), overrides.as_object()) {
        merge(base, overrides, &["options", "presentation"]);
    }
}

fn on_platform(value: &Value, platform: &str) -> Value {
    let mut merged = value.clone();
    overlay(&mut merged, &value[platform]);
    for key in ["windows", "osx", "linux"] {
        if let Some(object) = merged.as_object_mut() {
            object.remove(key);
        }
    }
    merged
}

impl Task {
    fn parse(value: &Value, source: &'static str) -> Self {
        let kind = value["type"].as_str().unwrap_or("shell");
        let mut options = value["options"].clone();
        let mut args: Vec<_> = items(&value["args"]).iter().filter_map(Word::parse).collect();
        let command = match kind {
            "npm" => {
                if options["cwd"].is_null()
                    && let Some(path) = value["path"].as_str()
                {
                    if !options.is_object() {
                        options = json!({});
                    }
                    options["cwd"] = json!(path);
                }
                value["script"].as_str().map(|script| {
                    args.splice(..0, [Word::plain("run"), Word::plain(script)]);
                    Word::plain("npm")
                })
            }
            "cargo" => Word::parse(&value["command"]).map(|subcommand| {
                args.insert(0, subcommand);
                Word::plain("cargo")
            }),
            "typescript" => value["tsconfig"].as_str().map(|config| {
                args.splice(..0, [Word::plain("tsc"), Word::plain("-p"), Word::plain(config)]);
                if value["option"] == "watch" {
                    args.push(Word::plain("--watch"));
                }
                Word::plain("npx")
            }),
            _ => Word::parse(&value["command"]),
        };
        let label = string(&value["label"]).or_else(|| string(&value["taskName"])).unwrap_or_else(|| {
            let target = match kind {
                "npm" => value["script"].as_str(),
                "typescript" => value["tsconfig"].as_str(),
                "cargo" => args.first().map(|word| word.value.as_str()),
                _ => command.as_ref().map(|word| word.value.as_str()),
            };
            target.map_or_else(|| kind.into(), |target| format!("{kind}: {target}"))
        });
        let group = &value["group"];
        let presentation = &value["presentation"];
        let dependencies = items(&value["dependsOn"]);
        Self {
            label,
            detail: string(&value["detail"]),
            source,
            group: group.as_str().or_else(|| group["kind"].as_str()).map(|kind| match kind {
                "build" => Group::Build,
                "test" => Group::Test,
                kind => Group::Other(kind.into()),
            }),
            is_default: flag(&group["isDefault"]),
            hide: flag(&value["hide"]),
            background: flag(&value["isBackground"]),
            depends_on: dependencies.iter().filter_map(string).collect(),
            unsupported_dependency: dependencies.iter().any(|item| !item.is_string()),
            sequence: value["dependsOrder"] == "sequence",
            presentation: Presentation {
                reveal: match presentation["reveal"].as_str() {
                    Some("silent") => Reveal::Silent,
                    Some("never") => Reveal::Never,
                    _ => Reveal::Always,
                },
                focus: flag(&presentation["focus"]),
                echo: presentation["echo"].as_bool().unwrap_or(true),
                close: flag(&presentation["close"]),
            },
            kind: kind.into(),
            command,
            args,
            options,
            matchers: value["problemMatcher"].clone(),
            default_build: None,
        }
    }

    fn error(&self, message: &str) -> String {
        format!("Task {:?}: {message}", self.label)
    }

    fn check_dependencies(&self) -> Result<(), String> {
        if self.unsupported_dependency {
            return Err(self.error("unsupported dependsOn entry (expected a task label)"));
        }
        Ok(())
    }

    fn compound(&self) -> bool {
        self.command.is_none() && matches!(self.kind.as_str(), "shell" | "process") && !self.depends_on.is_empty()
    }
}

fn parse_input(value: &Value) -> Option<Input> {
    let id = string(&value["id"])?;
    let default = string(&value["default"]);
    let kind = match value["type"].as_str().unwrap_or("") {
        "promptString" => InputKind::Prompt {
            default: default.unwrap_or_default(),
            password: flag(&value["password"]),
        },
        "pickString" => InputKind::Pick {
            options: items(&value["options"])
                .iter()
                .filter_map(|option| {
                    let value = option.as_str().or_else(|| option["value"].as_str())?;
                    Some((option["label"].as_str().unwrap_or(value).into(), value.into()))
                })
                .collect(),
            default,
        },
        kind => InputKind::Unsupported(kind.into()),
    };
    Some(Input {
        description: string(&value["description"]).unwrap_or_else(|| id.clone()),
        id,
        kind,
    })
}

fn parse_file(value: &Value, platform: &str) -> Result<File, String> {
    if !value.is_object() {
        return Err("expected a task configuration object at line 1".into());
    }
    let value = on_platform(value, platform);
    if !value["version"].is_null() && value["version"] != "2.0.0" {
        return Err(format!("unsupported task schema version {} (expected 2.0.0)", value["version"]));
    }
    if !value["tasks"].is_null() && !value["tasks"].is_array() {
        return Err("expected a tasks array".into());
    }
    let defaults: Map<_, _> = [
        "type",
        "command",
        "args",
        "options",
        "presentation",
        "problemMatcher",
        "group",
        "isBackground",
    ]
    .into_iter()
    .filter_map(|key| value.get(key).map(|entry| (key.to_owned(), entry.clone())))
    .collect();
    let defaults = Value::Object(defaults);
    let tasks = items(&value["tasks"])
        .iter()
        .filter(|task| task.is_object())
        .map(|task| {
            let mut merged = defaults.clone();
            overlay(&mut merged, &on_platform(task, platform));
            Task::parse(&merged, "tasks.json")
        })
        .collect();
    Ok(File {
        tasks,
        inputs: items(&value["inputs"]).iter().filter_map(parse_input).collect(),
    })
}

/// Reads the workspace configuration and appends the top-level detected tasks.
pub(crate) fn load(root: &Path) -> Result<File, String> {
    let path = root.join(".vscode/tasks.json");
    let platform = if cfg!(target_os = "macos") { "osx" } else { env::consts::OS };
    let mut file = match fs::read_to_string(&path) {
        Ok(text) => jsonc(&text).and_then(|value| parse_file(&value, platform)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(File {
            tasks: vec![],
            inputs: vec![],
        }),
        Err(err) => Err(err.to_string()),
    }
    .map_err(|err| format!("{}: {err}", path.display()))?;
    detect(root, &mut file.tasks);
    let default_build = file
        .tasks
        .iter()
        .find(|task| task.group == Some(Group::Build) && task.is_default)
        .map(|task| task.label.clone());
    for task in &mut file.tasks {
        task.default_build.clone_from(&default_build);
    }
    Ok(file)
}

fn detect(root: &Path, tasks: &mut Vec<Task>) {
    let mut labels: HashSet<_> = tasks.iter().map(|task| task.label.clone()).collect();
    let mut add = |value: Value, source| {
        let task = Task::parse(&value, source);
        if labels.insert(task.label.clone()) {
            tasks.push(task);
        }
    };
    if let Ok(text) = fs::read_to_string(root.join("package.json"))
        && let Ok(package) = serde_json::from_str::<Value>(&text)
        && let Some(scripts) = package["scripts"].as_object()
    {
        for (script, body) in scripts {
            if body.is_string() {
                let group = match script.as_str() {
                    "build" | "compile" => Some("build"),
                    "test" => Some("test"),
                    _ => None,
                };
                add(json!({"type": "npm", "script": script, "detail": body, "group": group}), "npm");
            }
        }
    }
    if root.join("Cargo.toml").is_file() {
        for command in ["build", "check", "test", "run", "clippy"] {
            let group = match command {
                "build" => Some("build"),
                "test" => Some("test"),
                _ => None,
            };
            add(
                json!({"type": "cargo", "command": command, "group": group, "problemMatcher": "$rustc"}),
                "cargo",
            );
        }
    }
    if let Ok(text) = fs::read_to_string(root.join("Makefile")) {
        let mut targets = HashSet::new();
        for line in text.lines().filter(|line| !line.starts_with('\t')) {
            let Some((name, suffix)) = line.split_once(':') else {
                continue;
            };
            let name = name.trim();
            if name.is_empty()
                || name.starts_with('.')
                || suffix.starts_with('=')
                || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.-/+".contains(&b))
                || !targets.insert(name)
            {
                continue;
            }
            add(
                json!({"label": format!("make: {name}"), "type": "process", "command": "make", "args": ["--", name], "problemMatcher": "$gcc"}),
                "make",
            );
            if targets.len() == 50 {
                break;
            }
        }
    }
}

fn task_index(file: &File) -> HashMap<&str, usize> {
    let mut labels = HashMap::new();
    for (index, task) in file.tasks.iter().enumerate() {
        labels.entry(task.label.as_str()).or_insert(index);
    }
    labels
}

/// Shares the token boundaries between substitution and input discovery.
fn variables() -> &'static Regex {
    use std::sync::LazyLock;
    static VARIABLES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\$\{([^}\r\n]*)\}").expect("constant variable regex"));
    &VARIABLES
}

/// Visits the requested task first, then each dependency in declaration order.
pub(crate) fn inputs_needed(file: &File, label: &str) -> Vec<String> {
    let labels = task_index(file);
    let mut pending = vec![label];
    let mut visited = HashSet::new();
    let mut seen = HashSet::new();
    let mut inputs = Vec::new();
    let mut scan = |text: &str| {
        for capture in variables().captures_iter(text) {
            if let Some(id) = capture[1].strip_prefix("input:")
                && seen.insert(id.to_owned())
            {
                inputs.push(id.to_owned());
            }
        }
    };
    while let Some(label) = pending.pop() {
        let Some(&index) = labels.get(label) else { continue };
        if !visited.insert(index) {
            continue;
        }
        let task = &file.tasks[index];
        let shell = &task.options["shell"];
        for value in task.command.iter().chain(&task.args).map(|word| word.value.as_str()).chain(
            [&task.options["cwd"], &shell["executable"]]
                .into_iter()
                .chain(items(&shell["args"]))
                .chain(task.options["env"].as_object().into_iter().flat_map(Map::values))
                .chain(items(&task.matchers).iter().filter_map(|matcher| matcher["fileLocation"].get(1)))
                .filter_map(Value::as_str),
        ) {
            scan(value);
        }
        pending.extend(task.depends_on.iter().rev().map(String::as_str));
    }
    inputs
}

#[derive(Default)]
struct Node {
    successors: Vec<usize>,
    incoming: usize,
    stage: usize,
}

fn order_before(graph: &mut [Node], first: usize, second: usize) {
    graph[first].successors.push(second);
    graph[second].incoming += 1;
}

/// Builds a stage plan with zero-duration barriers for compound tasks and sequence boundaries.
pub(crate) fn plan(file: &File, label: &str) -> Result<Vec<Vec<usize>>, String> {
    let labels = task_index(file);
    let &root = labels.get(label).ok_or_else(|| format!("Unknown task {label:?}"))?;
    let count = file.tasks.len();
    let mut dependencies = vec![Vec::new(); count];
    let mut graph: Vec<Node> = (0..count).map(|_| Node::default()).collect();
    let mut reachable = vec![root];
    let mut seen = HashSet::from([root]);
    let mut cursor = 0;
    while let Some(&index) = reachable.get(cursor) {
        cursor += 1;
        let task = &file.tasks[index];
        task.check_dependencies()?;
        for label in &task.depends_on {
            let &child = labels
                .get(label.as_str())
                .ok_or_else(|| task.error(&format!("unknown dependency {label:?}")))?;
            dependencies[index].push(child);
            order_before(&mut graph, child, index);
            if seen.insert(child) {
                reachable.push(child);
            }
        }
    }

    for &index in &reachable {
        let branches = &dependencies[index];
        if !file.tasks[index].sequence || branches.len() < 2 {
            continue;
        }
        let mut earlier = HashSet::new();
        let mut previous = None;
        for (position, &branch) in branches.iter().enumerate() {
            let mut pending = vec![branch];
            while let Some(child) = pending.pop() {
                if earlier.insert(child) {
                    pending.extend(&dependencies[child]);
                    if let Some(barrier) = previous {
                        order_before(&mut graph, barrier, child);
                    }
                }
            }
            if position + 1 < branches.len() {
                let barrier = graph.len();
                graph.push(Node::default());
                order_before(&mut graph, branch, barrier);
                if let Some(previous) = previous {
                    order_before(&mut graph, previous, barrier);
                }
                previous = Some(barrier);
            }
        }
    }

    let mut ready: std::collections::VecDeque<_> = reachable.iter().copied().filter(|&index| graph[index].incoming == 0).collect();
    let mut stages: Vec<Vec<usize>> = Vec::new();
    while let Some(index) = ready.pop_front() {
        let stage = graph[index].stage;
        let runs = index < count && !file.tasks[index].compound();
        if runs {
            if stages.len() <= stage {
                stages.resize_with(stage + 1, Vec::new);
            }
            stages[stage].push(index);
        }
        for successor in std::mem::take(&mut graph[index].successors) {
            let node = &mut graph[successor];
            node.stage = node.stage.max(stage + usize::from(runs));
            node.incoming -= 1;
            if node.incoming == 0 {
                ready.push_back(successor);
            }
        }
    }
    let blocked: Vec<_> = reachable
        .into_iter()
        .filter(|&index| graph[index].incoming > 0)
        .map(|index| file.tasks[index].label.as_str())
        .collect();
    if !blocked.is_empty() {
        return Err(format!("Task dependency cycle blocks {}", blocked.join(", ")));
    }
    Ok(stages)
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Context {
    pub root: PathBuf,
    pub file: Option<PathBuf>,
    /// One-based cursor coordinates.
    pub line: usize,
    pub column: usize,
    pub selected_text: String,
    pub inputs: HashMap<String, String>,
    pub shell: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Spawn {
    pub program: String,
    /// A shell launch has its complete command line in the final argument. Cmd's launcher
    /// needs that argument verbatim because cmd.exe parses its own command line.
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub env: Vec<(String, String)>,
    /// Command line to echo before the task output.
    pub display: String,
}

struct Resolver<'a> {
    task: &'a Task,
    cx: &'a Context,
    settings: std::cell::OnceCell<Result<Value, String>>,
}

impl<'a> Resolver<'a> {
    fn new(task: &'a Task, cx: &'a Context) -> Self {
        Self {
            task,
            cx,
            settings: std::cell::OnceCell::new(),
        }
    }

    fn text(&self, text: &str, cwd: &Path) -> Result<String, String> {
        let mut result = String::with_capacity(text.len());
        let mut end = 0;
        for capture in variables().captures_iter(text) {
            let token = capture.get(0).expect("whole match");
            result.push_str(&text[end..token.start()]);
            let value = self
                .variable(&capture[1], cwd)
                .map_err(|reason| self.task.error(&format!("{}: {reason}", token.as_str())))?;
            result.push_str(&value);
            end = token.end();
        }
        result.push_str(&text[end..]);
        Ok(result)
    }

    fn cwd(&self) -> Result<PathBuf, String> {
        let root = &self.cx.root;
        let folder = self.task.options["cwd"].as_str().unwrap_or("${workspaceFolder}");
        let resolved = PathBuf::from(self.text(folder, root)?);
        Ok(if resolved == *root { resolved } else { root.join(resolved) })
    }

    fn variable(&self, name: &str, cwd: &Path) -> Result<String, String> {
        let cx = self.cx;
        let path = |path: &Path| path.to_string_lossy().into_owned();
        let component = |value: Option<&std::ffi::OsStr>| value.map_or_else(String::new, |value| value.to_string_lossy().into_owned());
        Ok(match name {
            "workspaceFolder" | "workspaceRoot" => path(&cx.root),
            "workspaceFolderBasename" => component(cx.root.file_name()),
            "cwd" => path(cwd),
            "lineNumber" => cx.line.max(1).to_string(),
            "columnNumber" => cx.column.max(1).to_string(),
            "selectedText" => cx.selected_text.clone(),
            "execPath" => path(&env::current_exe().map_err(|err| err.to_string())?),
            "pathSeparator" | "/" => std::path::MAIN_SEPARATOR.to_string(),
            "userHome" => path(&dirs::home_dir().ok_or("home directory is unavailable")?),
            "defaultBuildTask" => self.task.default_build.clone().ok_or("no default build task")?,
            "file"
            | "fileWorkspaceFolder"
            | "relativeFile"
            | "relativeFileDirname"
            | "fileBasename"
            | "fileBasenameNoExtension"
            | "fileExtname"
            | "fileDirname"
            | "fileDirnameBasename" => {
                let file = cx.file.as_deref().ok_or("no open file")?;
                let dirname = file.parent().unwrap_or_else(|| Path::new(""));
                match name {
                    "file" => path(file),
                    "fileWorkspaceFolder" if file.starts_with(&cx.root) => path(&cx.root),
                    "fileWorkspaceFolder" => return Err("open file is outside the workspace".into()),
                    "relativeFile" => path(&relative_to(file, &cx.root)),
                    "relativeFileDirname" => {
                        let relative = relative_to(dirname, &cx.root);
                        if relative.as_os_str().is_empty() {
                            ".".into()
                        } else {
                            path(&relative)
                        }
                    }
                    "fileBasename" => component(file.file_name()),
                    "fileBasenameNoExtension" => component(file.file_stem()),
                    "fileExtname" => file
                        .extension()
                        .map_or_else(String::new, |ext| format!(".{}", ext.to_string_lossy())),
                    "fileDirname" => path(dirname),
                    _ => component(dirname.file_name()),
                }
            }
            _ => match name.split_once(':') {
                Some(("workspaceFolder", folder)) if cx.root.file_name().is_some_and(|name| name == folder) => path(&cx.root),
                Some(("workspaceFolder", _)) => return Err("workspace folder was not found".into()),
                Some(("env", name)) => env::var(name).unwrap_or_default(),
                Some(("input", id)) => cx.inputs.get(id).cloned().ok_or("input value was not supplied")?,
                Some(("config", key)) => self.setting(key)?,
                Some(("command", _)) => return Err("VS Code command variables are unsupported".into()),
                _ => return Err("unknown variable".into()),
            },
        })
    }

    fn setting(&self, key: &str) -> Result<String, String> {
        let value = self.settings.get_or_init(|| {
            let text = fs::read_to_string(self.cx.root.join(".vscode/settings.json")).map_err(|err| err.to_string())?;
            jsonc(&text)
        });
        let settings = value
            .as_ref()
            .map_err(|err| format!("could not read .vscode/settings.json: {err}"))?;
        let setting = settings
            .get(key)
            .or_else(|| key.split('.').try_fold(settings, |value, segment| value.get(segment)));
        match setting {
            Some(Value::String(string)) => Ok(string.clone()),
            Some(value @ (Value::Bool(_) | Value::Number(_))) => Ok(value.to_string()),
            _ => Err("expected a string, number, or boolean in .vscode/settings.json".into()),
        }
    }
}

fn relative_to(path: &Path, base: &Path) -> PathBuf {
    let mut path_parts = path.components().peekable();
    let mut base_parts = base.components().peekable();
    while path_parts.peek().is_some() && path_parts.peek() == base_parts.peek() {
        path_parts.next();
        base_parts.next();
    }
    if matches!(
        path_parts.peek(),
        Some(std::path::Component::Prefix(_) | std::path::Component::RootDir)
    ) || matches!(
        base_parts.peek(),
        Some(std::path::Component::Prefix(_) | std::path::Component::RootDir)
    ) {
        return path.to_owned();
    }
    base_parts
        .map(|_| std::ffi::OsStr::new(".."))
        .chain(path_parts.map(|part| part.as_os_str()))
        .collect()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ShellFamily {
    Posix,
    PowerShell,
    Cmd,
}

impl ShellFamily {
    fn family(executable: &str) -> Self {
        let name = executable.rsplit(['/', '\\']).next().unwrap_or(executable).to_ascii_lowercase();
        match name.strip_suffix(".exe").unwrap_or(&name) {
            "powershell" | "pwsh" => Self::PowerShell,
            "cmd" => Self::Cmd,
            _ => Self::Posix,
        }
    }

    fn flags(self) -> &'static [&'static str] {
        match self {
            Self::Posix if cfg!(target_os = "macos") => &["-l", "-c"],
            Self::Posix => &["-c"],
            Self::PowerShell => &["-Command"],
            Self::Cmd => &["/d", "/c"],
        }
    }

    fn quote(self, value: &str, quoting: Quoting) -> (String, bool) {
        let quoting = match quoting {
            Quoting::Auto if self.needs_quotes(value) => Quoting::Strong,
            Quoting::Auto => return (value.into(), false),
            Quoting::Escape
                if value.is_empty()
                    || (self == Self::Posix && value.contains('\n'))
                    || (self == Self::Cmd && value.chars().any(char::is_whitespace)) =>
            {
                Quoting::Strong
            }
            quoting => quoting,
        };
        let quoted = match (self, quoting) {
            (Self::Posix, Quoting::Strong) => format!("'{}'", value.replace('\'', "'\\''")),
            (Self::PowerShell, Quoting::Strong) => format!("'{}'", value.replace('\'', "''")),
            (Self::Posix, Quoting::Weak) => format!("\"{}\"", escape_chars(value, '\\', |c| matches!(c, '\\' | '"'))),
            (Self::PowerShell, Quoting::Weak) => format!("\"{}\"", escape_chars(value, '`', |c| matches!(c, '`' | '"'))),
            (Self::Cmd, Quoting::Strong | Quoting::Weak) => cmd_quote(value),
            (Self::Posix, _) => escape_chars(value, '\\', |c| c.is_whitespace() || "\\'\"`$&;|<>*?[](){}!#~".contains(c)),
            (Self::PowerShell, _) => escape_chars(value, '`', |c| c.is_whitespace() || "`'\"$&;|<>*?[](){}#,@".contains(c)),
            (Self::Cmd, _) => escape_chars(value, '^', |c| "^&|<>()!\"".contains(c)),
        };
        (quoted, true)
    }

    fn needs_quotes(self, value: &str) -> bool {
        if value.is_empty() {
            return true;
        }
        let mut quote = None;
        let escape = match self {
            Self::Posix => '\\',
            Self::PowerShell => '`',
            Self::Cmd => '^',
        };
        let mut chars = value.chars();
        while let Some(c) = chars.next() {
            if Some(c) == quote {
                quote = None;
            } else if c == escape && quote != Some('\'') {
                chars.next();
            } else if quote.is_none() {
                if c == '"' || (c == '\'' && self != Self::Cmd) {
                    quote = Some(c);
                } else if c.is_whitespace() {
                    return true;
                }
            }
        }
        quote.is_some()
    }

    fn command_line(self, command: &str, quoting: Quoting, args: &[(String, Quoting)]) -> String {
        if args.is_empty() && matches!(quoting, Quoting::Auto) {
            return command.into();
        }
        let (mut text, command_quoted) = self.quote(command, quoting);
        let mut arg_quoted = false;
        for (arg, quoting) in args {
            let (arg, quoted) = self.quote(arg, *quoting);
            text.push(' ');
            text.push_str(&arg);
            arg_quoted |= quoted || arg.contains('"');
        }
        match self {
            Self::PowerShell if command_quoted || text.starts_with(['\'', '"']) => format!("& {text}"),
            Self::Cmd if (command_quoted || text.starts_with('"')) && arg_quoted => format!("\"{text}\""),
            _ => text,
        }
    }
}

fn escape_chars(value: &str, escape: char, needs_escape: impl Fn(char) -> bool) -> String {
    let mut output = String::with_capacity(value.len());
    for c in value.chars() {
        if needs_escape(c) {
            output.push(escape);
        }
        output.push(c);
    }
    output
}

/// Preserve backslashes next to quotes for native Windows programs' argument parser.
fn cmd_quote(value: &str) -> String {
    let mut output = String::from("\"");
    let mut backslashes = 0;
    for c in value.chars() {
        if c == '\\' {
            backslashes += 1;
            continue;
        }
        if c == '"' {
            output.extend(std::iter::repeat_n('\\', backslashes + 1));
        }
        output.extend(std::iter::repeat_n('\\', backslashes));
        output.push(c);
        backslashes = 0;
    }
    output.extend(std::iter::repeat_n('\\', backslashes * 2));
    output.push('"');
    output
}

fn npm_manager(cwd: &Path, root: &Path) -> &'static str {
    for folder in [cwd, root] {
        for (lock, manager) in [
            ("yarn.lock", "yarn"),
            ("pnpm-lock.yaml", "pnpm"),
            ("bun.lockb", "bun"),
            ("bun.lock", "bun"),
        ] {
            if folder.join(lock).is_file() {
                return manager;
            }
        }
        if folder.join("package-lock.json").is_file() {
            return "npm";
        }
    }
    "npm"
}

/// Resolve shell tasks to one command-line argument, and process tasks to an executable and argv.
pub(crate) fn resolve(task: &Task, cx: &Context) -> Result<Spawn, String> {
    task.check_dependencies()?;
    let shell_task = match task.kind.as_str() {
        "shell" => true,
        "npm" | "typescript" => cfg!(windows),
        "process" | "cargo" => false,
        kind => return Err(task.error(&format!("unsupported task type {kind:?}"))),
    };
    let command = task.command.as_ref().ok_or_else(|| {
        let field = match task.kind.as_str() {
            "npm" => "script",
            "typescript" => "tsconfig",
            _ => "command",
        };
        task.error(&format!("missing {field}"))
    })?;
    let resolver = Resolver::new(task, cx);
    let cwd = resolver.cwd()?;
    let mut executable = resolver.text(&command.value, &cwd)?;
    if executable.trim().is_empty() {
        return Err(task.error("empty command"));
    }
    if task.kind == "npm" {
        executable = npm_manager(&cwd, &cx.root).into();
    }
    let mut args = task
        .args
        .iter()
        .map(|word| Ok((resolver.text(&word.value, &cwd)?, word.quoting)))
        .collect::<Result<Vec<_>, String>>()?;
    let env = task.options["env"]
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(key, value)| Some((key, value.as_str()?)))
        .map(|(key, value)| Ok((key.clone(), resolver.text(value, &cwd)?)))
        .collect::<Result<Vec<_>, String>>()?;

    if shell_task {
        let shell = &task.options["shell"];
        let program = if let Some(executable) = shell["executable"].as_str() {
            resolver.text(executable, &cwd)?
        } else if let Some(shell) = cx.shell.as_deref().filter(|shell| !shell.is_empty()) {
            shell.to_owned()
        } else if cfg!(windows) {
            "powershell.exe".into()
        } else {
            std::env::var("SHELL")
                .ok()
                .filter(|shell| !shell.is_empty())
                .unwrap_or_else(|| "/bin/sh".into())
        };
        if program.trim().is_empty() {
            return Err(task.error("empty shell executable"));
        }
        let family = ShellFamily::family(&program);
        let mut flags = if let Some(flags) = shell["args"].as_array() {
            flags
                .iter()
                .filter_map(Value::as_str)
                .map(|flag| resolver.text(flag, &cwd))
                .collect::<Result<Vec<_>, _>>()?
        } else {
            family.flags().iter().copied().map(str::to_owned).collect()
        };
        if task.kind != "shell" {
            for (_, quoting) in &mut args {
                *quoting = Quoting::Strong;
            }
        }
        let display = family.command_line(&executable, command.quoting, &args);
        flags.push(display.clone());
        Ok(Spawn {
            program,
            args: flags,
            cwd,
            env,
            display,
        })
    } else {
        let quote = |text: &str| ShellFamily::Posix.quote(text, Quoting::Strong).0;
        let display = std::iter::once(executable.as_str())
            .chain(args.iter().map(|(arg, _)| arg.as_str()))
            .map(|text| {
                if !text.is_empty() && text.chars().all(|c| c.is_ascii_alphanumeric() || "_+-./:\\".contains(c)) {
                    text.to_owned()
                } else {
                    quote(text)
                }
            })
            .collect::<Vec<_>>()
            .join(" ");
        Ok(Spawn {
            program: executable,
            args: args.into_iter().map(|(arg, _)| arg).collect(),
            cwd,
            env,
            display,
        })
    }
}

pub(crate) struct Matcher {
    rules: Vec<Rule>,
    started: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Event {
    Problem(PathBuf, Diagnostic),
    Begin,
    End,
}

const FIELDS: [&str; 9] = [
    "file",
    "location",
    "line",
    "column",
    "endLine",
    "endColumn",
    "severity",
    "code",
    "message",
];
const FILE: usize = 0;
const LOCATION: usize = 1;
const LINE: usize = 2;
const COLUMN: usize = 3;
const END_LINE: usize = 4;
const END_COLUMN: usize = 5;
const SEVERITY: usize = 6;
const CODE: usize = 7;
const MESSAGE: usize = 8;

type Captured = [Option<String>; FIELDS.len()];

struct Pattern {
    regex: Regex,
    indices: [Option<usize>; FIELDS.len()],
    file_only: bool,
    repeat: bool,
}

impl Pattern {
    fn new(regex: &str, options: &Value, single: bool) -> Option<Self> {
        let regex = Regex::new(regex).ok()?;
        let mut indices = [None; FIELDS.len()];
        for (slot, name) in regex.capture_names().enumerate() {
            if let Some(index) = FIELDS.iter().position(|&field| Some(field) == name) {
                indices[index] = Some(slot);
            }
        }
        for (index, field) in FIELDS.iter().enumerate() {
            let setting = options.get(field).or_else(|| match index {
                COLUMN => options.get("character"),
                END_COLUMN => options.get("endCharacter"),
                _ => None,
            });
            if let Some(setting) = setting {
                indices[index] = setting.as_u64().and_then(|slot| usize::try_from(slot).ok());
            }
        }
        let file_only = options["kind"] == "file";
        if single && options.is_object() {
            indices[FILE] = indices[FILE].or(Some(1));
            if !file_only && indices[LOCATION].is_none() {
                indices[LINE] = indices[LINE].or(Some(2));
                indices[COLUMN] = indices[COLUMN].or(Some(3));
            }
            indices[MESSAGE] = indices[MESSAGE].or(Some(0));
        }
        for index in &mut indices {
            if index.is_some_and(|index| index >= regex.captures_len()) {
                *index = None;
            }
        }
        Some(Self {
            regex,
            indices,
            file_only,
            repeat: flag(&options["loop"]),
        })
    }

    fn read(&self, line: &str) -> Option<Captured> {
        let matched = self.regex.captures(line)?;
        Some(std::array::from_fn(|index| {
            self.indices[index]
                .and_then(|index| matched.get(index))
                .map(|capture| capture.as_str().trim().to_owned())
        }))
    }
}

struct Watch {
    begin: Option<Regex>,
    end: Option<Regex>,
    active: bool,
}

impl Watch {
    fn new(value: &Value, fallback: &Value) -> Result<Option<Self>, ()> {
        let get = |key| value.get(key).unwrap_or(&fallback[key]);
        let compile = |key| {
            let pattern = get(key);
            if pattern.is_null() {
                return Ok(None);
            }
            let pattern = pattern.as_str().or_else(|| pattern["regexp"].as_str()).ok_or(())?;
            Regex::new(pattern).map(Some).map_err(|_| ())
        };
        let begin = compile("beginsPattern")?;
        let end = compile("endsPattern")?;
        if begin.is_none() && end.is_none() {
            return Ok(None);
        }
        let active = get("activeOnStart").as_bool().unwrap_or(begin.is_none());
        Ok(Some(Self { begin, end, active }))
    }
}

struct Rule {
    patterns: Vec<Pattern>,
    next: usize,
    prefix: Captured,
    base: Option<PathBuf>,
    source: Option<String>,
    severity: Severity,
    watch: Option<Watch>,
}

impl Rule {
    fn new(value: &Value, resolver: &Resolver<'_>, cwd: &Path) -> Option<Self> {
        let base_name = value.as_str().or_else(|| value["base"].as_str());
        let builtin = match base_name {
            Some(name) => builtin(name)?,
            None => json!({}),
        };

        let pattern = value.get("pattern").unwrap_or(&builtin["pattern"]);
        let patterns = if let Some(name) = pattern.as_str() {
            builtin_patterns(name)?
        } else {
            let patterns = items(pattern);
            patterns
                .iter()
                .map(|pattern| Pattern::new(pattern["regexp"].as_str()?, pattern, patterns.len() == 1))
                .collect::<Option<_>>()?
        };

        let location = value.get("fileLocation").unwrap_or(&builtin["fileLocation"]);
        let mode = location
            .as_str()
            .or_else(|| location.get(0).and_then(Value::as_str))
            .unwrap_or("relative");
        let base = match mode.to_ascii_lowercase().as_str() {
            "absolute" => None,
            "relative" | "autodetect" => {
                let prefix = location.get(1).and_then(Value::as_str).unwrap_or("${workspaceFolder}");
                Some(resolver.cx.root.join(resolver.text(prefix, cwd).ok()?))
            }
            _ => return None,
        };
        let watch = match value.get("background") {
            Some(Value::Null) => None,
            background => Watch::new(background.unwrap_or(&Value::Null), &builtin["background"]).ok()?,
        };
        if !patterns.iter().any(|pattern| pattern.indices[FILE].is_some()) && watch.is_none() {
            return None;
        }
        Some(Self {
            patterns,
            next: 0,
            prefix: Captured::default(),
            base,
            source: string(&value["source"])
                .or_else(|| string(&value["owner"]))
                .or_else(|| string(&builtin["source"])),
            severity: value
                .get("severity")
                .unwrap_or(&builtin["severity"])
                .as_str()
                .and_then(severity)
                .unwrap_or(Severity::Error),
            watch,
        })
    }

    /// The last looping pattern reuses captures from the preceding lines, usually a file header.
    fn problem(&mut self, line: &str) -> Option<Event> {
        let pattern = self.patterns.get(self.next)?;
        let (pattern, captured) = match pattern.read(line) {
            Some(captured) => (pattern, captured),
            None if self.next > 0 => {
                self.next = 0;
                self.prefix = Captured::default();
                let pattern = self.patterns.first()?;
                (pattern, pattern.read(line)?)
            }
            None => return None,
        };
        if self.next + 1 < self.patterns.len() {
            merge_captures(&mut self.prefix, captured);
            self.next += 1;
            return None;
        }
        let mut fields = if pattern.repeat && self.next > 0 {
            self.prefix.clone()
        } else {
            self.next = 0;
            std::mem::take(&mut self.prefix)
        };
        merge_captures(&mut fields, captured);
        self.diagnostic(&fields)
    }

    fn diagnostic(&self, fields: &Captured) -> Option<Event> {
        let field = |index: usize| fields[index].as_deref().filter(|value| !value.is_empty());
        let filename = Path::new(field(FILE)?);
        let path = self.base.as_ref().map_or_else(|| filename.to_owned(), |base| base.join(filename));
        let path = crate::workspace::plain_path(&normalize_path(&path));
        let zero_based = |value: &str| value.trim().parse::<usize>().ok().map(|value| value.saturating_sub(1));
        let mut location = field(LOCATION).into_iter().flat_map(|location| location.split(',')).map(zero_based);
        let mut position = |index| location.next().flatten().or_else(|| field(index).and_then(zero_based));
        let (line, col_start, end_line, col_end) = if self.patterns.iter().any(|pattern| pattern.file_only) {
            (0, 0, 0, 1)
        } else {
            let line = position(LINE).unwrap_or(0);
            let col_start = position(COLUMN).unwrap_or(0);
            let end_line = position(END_LINE).unwrap_or(line).max(line);
            let col_end = position(END_COLUMN).unwrap_or_else(|| if end_line == line { col_start.saturating_add(1) } else { 0 });
            (
                line,
                col_start,
                end_line,
                if end_line == line { col_end.max(col_start) } else { col_end },
            )
        };
        let message = field(MESSAGE).unwrap_or("Problem reported here");
        let message = field(CODE).map_or_else(|| message.into(), |code| format!("{code}: {message}"));
        Some(Event::Problem(
            path,
            Diagnostic {
                line,
                col_start,
                end_line,
                col_end,
                severity: field(SEVERITY).and_then(severity).unwrap_or(self.severity),
                message,
                source: self.source.clone(),
            },
        ))
    }
}

fn merge_captures(fields: &mut Captured, captured: Captured) {
    for (field, capture) in fields.iter_mut().zip(captured) {
        if capture.is_some() {
            *field = capture;
        }
    }
}

fn normalize_path(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut result = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir if matches!(result.components().next_back(), Some(Component::Normal(_))) => {
                result.pop();
            }
            Component::ParentDir if result.has_root() => {}
            component => result.push(component.as_os_str()),
        }
    }
    result
}

fn severity(value: &str) -> Option<Severity> {
    match value.trim().to_ascii_lowercase().as_str() {
        "e" | "error" | "fatal error" => Some(Severity::Error),
        "w" | "warn" | "warning" => Some(Severity::Warning),
        "i" | "info" | "information" | "note" | "remark" => Some(Severity::Info),
        "hint" => Some(Severity::Hint),
        _ => None,
    }
}

impl Matcher {
    /// Compile each rule independently so an unsupported regex cannot disable valid siblings.
    pub(crate) fn new(task: &Task, cx: &Context) -> Option<Self> {
        let resolver = Resolver::new(task, cx);
        let cwd = resolver.cwd().ok()?;
        let rules: Vec<_> = items(&task.matchers)
            .iter()
            .filter_map(|rule| Rule::new(rule, &resolver, &cwd))
            .collect();
        (!rules.is_empty()).then_some(Self { rules, started: false })
    }

    /// Background tasks with a completion pattern can gate the next dependency stage.
    pub(crate) fn waits_for_end(&self) -> bool {
        self.rules
            .iter()
            .any(|rule| rule.watch.as_ref().is_some_and(|watch| watch.end.is_some()))
    }

    /// Accepts one output line after the caller strips terminal escape sequences.
    pub(crate) fn line(&mut self, line: &str) -> Vec<Event> {
        let line = line[..line.floor_char_boundary(4096)].trim_end_matches(['\r', '\n']);
        let mut events = Vec::new();
        let active = |rules: &[Rule]| rules.iter().any(|rule| rule.watch.as_ref().is_some_and(|watch| watch.active));
        if !self.started && active(&self.rules) {
            events.push(Event::Begin);
        }
        self.started = true;
        let was_active = active(&self.rules);
        for watch in self.rules.iter_mut().filter_map(|rule| rule.watch.as_mut()) {
            watch.active |= watch.begin.as_ref().is_some_and(|regex| regex.is_match(line));
        }
        let began = active(&self.rules);
        if began && !was_active {
            events.push(Event::Begin);
        }
        events.extend(self.rules.iter_mut().filter_map(|rule| rule.problem(line)));
        for watch in self.rules.iter_mut().filter_map(|rule| rule.watch.as_mut()) {
            watch.active &= !watch.end.as_ref().is_some_and(|regex| regex.is_match(line));
        }
        if began && !active(&self.rules) {
            events.push(Event::End);
        }
        events
    }
}

fn builtin(name: &str) -> Option<Value> {
    let (source, pattern, prefix) = match name.strip_prefix('$').unwrap_or(name) {
        "gcc" => ("gcc", "gcc", "${cwd}"),
        "tsc" | "tsc-watch" => ("ts", "tsc", "${cwd}"),
        "rustc" | "rustc-watch" => ("rustc", "rustc", "${workspaceFolder}"),
        "go" => ("go", "go", "${cwd}"),
        "eslint-compact" => ("eslint", "eslint-compact", "${cwd}"),
        "eslint-stylish" => ("eslint", "eslint-stylish", "${cwd}"),
        "msCompile" => ("cpp", "msCompile", "${cwd}"),
        "lessCompile" => ("less", "lessCompile", "${cwd}"),
        "jshint" => ("jshint", "jshint", "${cwd}"),
        "python" => ("python", "python", "${cwd}"),
        "cmake" => ("cmake", "cmake", "${cwd}"),
        _ => return None,
    };
    let mut value = json!({"source": source, "pattern": pattern, "fileLocation": ["autoDetect", prefix]});
    match name.trim_start_matches('$') {
        "tsc-watch" => {
            value["background"] = json!({
                "activeOnStart": true,
                "beginsPattern": r"(?i)(?:Starting compilation in watch mode|Starting incremental compilation)",
                "endsPattern": r"(?i)(?:Found \d+ errors?\.|Compilation complete\.)\s+Watching for file changes\."
            })
        }
        "rustc-watch" => {
            value["background"] = json!({
                "beginsPattern": r"^\[Running\b",
                "endsPattern": r"^\[Finished running\b"
            })
        }
        _ => {}
    }
    Some(value)
}

fn builtin_patterns(name: &str) -> Option<Vec<Pattern>> {
    let patterns: &[&str] = match name.strip_prefix('$').unwrap_or(name) {
        "gcc" => &[
            r"^(?P<file>.*?):(?P<line>\d+)(?::(?P<column>\d+))?:\s*(?P<severity>fatal error|error|warning|note|remark):\s*(?P<message>.+)$",
        ],
        "tsc" | "tsc-watch" => &[
            r"^(?P<file>.+?)[(:](?P<line>\d+)[,:](?P<column>\d+)(?:\):\s*|\s+-\s+)\s*(?P<severity>error|warning|info)\s+(?P<code>TS\d+)\s*:\s*(?P<message>.*)$",
        ],
        "rustc" | "rustc-watch" => &[
            r"^\s*(?P<severity>warning|warn|error|note)(?:\[(?P<code>[^\]]+)\])?:\s*(?P<message>.+)$",
            r"^[\s>=─╭├▸-]+(?P<file>[^:]+(?::[^:]+)*?):(?P<line>\d+):(?P<column>\d+)\s*$",
        ],
        "go" => &[r"^(?:[^:]+: )?(?P<file>.+?\.go):(?P<line>\d+)(?::(?P<column>\d+))?:\s*(?P<message>.+)$"],
        "eslint-compact" => &[
            r"(?i)^(?P<file>.+):\s+line\s+(?P<line>\d+),\s+col\s+(?P<column>\d+),\s+(?P<severity>error|warning|info)\s+-\s+(?P<message>.+?)(?:\s+\((?P<code>[^()]+)\))?$",
        ],
        "eslint-stylish" => &[
            r"^(?P<file>(?:[A-Za-z]:)?[./\\][^\r\n]*\S)$",
            r"^\s+(?P<line>\d+):(?P<column>\d+)\s+(?P<severity>error|warning|info)\s+(?P<message>.+?)(?:\s{2,}(?P<code>\S+))?\s*$",
        ],
        "msCompile" | "cpp" => &[
            r"^\s*(?:\d+>)?(?P<file>\S.*?)(?:\((?P<location>\d+(?:,\s*\d+){0,3})\))?\s*:\s*(?:\S+\s+)?(?P<severity>fatal error|error|warning|info)\s*(?P<code>[A-Z]+\d+)?\s*:\s*(?P<message>.*)$",
        ],
        "lessCompile" => &[r"^\s*(?P<message>.+) in file (?P<file>.+) line no\.? (?P<line>\d+)\s*$"],
        "jshint" => &[
            r"^(?P<file>.+):\s+line\s+(?P<line>\d+),\s+col\s+(?P<column>\d+),\s+(?P<message>.+?)(?:\s+\((?P<severity>[EWI])(?P<code>\d+)\))?$",
        ],
        "python" => &[r#"^\s*File "(?P<file>[^"]+)", line (?P<line>\d+)(?:,\s*(?P<message>.*))?$"#],
        "cmake" => &[r"^CMake (?P<severity>Error|Warning)(?: \(dev\))? at (?P<file>.+):(?P<line>\d+) (?P<message>.+):$"],
        _ => return None,
    };
    let mut result: Vec<_> = patterns
        .iter()
        .map(|regex| Pattern::new(regex, &Value::Null, false))
        .collect::<Option<_>>()?;
    if name.trim_start_matches('$') == "eslint-stylish" {
        result.last_mut()?.repeat = true;
    }
    Some(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Workspace(PathBuf);

    impl Workspace {
        fn new() -> Self {
            use std::sync::atomic::{AtomicUsize, Ordering};
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let target = Path::new(env!("CARGO_MANIFEST_DIR")).join("target");
            fs::create_dir_all(&target).unwrap();
            loop {
                let root = target.join(format!(
                    "tasks-test-{}-{}",
                    std::process::id(),
                    NEXT.fetch_add(1, Ordering::Relaxed)
                ));
                match fs::create_dir(&root) {
                    Ok(()) => return Self(root),
                    Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(err) => panic!("creating fixture {root:?}: {err}"),
                }
            }
        }

        fn write(&self, path: &str, text: &str) {
            let path = self.0.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }

        fn context(&self) -> Context {
            Context {
                root: self.0.clone(),
                ..Context::default()
            }
        }
    }

    impl Drop for Workspace {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn task(value: Value) -> Task {
        Task::parse(&value, "tasks.json")
    }

    fn file(value: Value) -> File {
        parse_file(&value, "linux").unwrap()
    }

    #[test]
    fn jsonc_preserves_strings_and_error_lines() {
        let value = jsonc(concat!(
            "\u{feff}",
            r#"{
            // whole line
            "url": "https://example.test/a/*b*/,]",
            "escaped": "a\"//b",
            "array": [1, 2, /* comment */],
            "object": {"nested": true,},
        }"#
        ))
        .unwrap();
        assert_eq!(
            value,
            json!({"url":"https://example.test/a/*b*/,]", "escaped":"a\"//b", "array":[1,2], "object":{"nested":true}})
        );
        assert!(jsonc("{\n// ok\n/*\n*/\n\"x\": }\n").unwrap_err().contains("line 5"));
        assert!(jsonc("{\n/* missing end").unwrap_err().contains("line 2"));
        for invalid in ["[,]", "[1,,]", "{\"x\":,}"] {
            assert!(jsonc(invalid).is_err(), "{invalid}");
        }
        let workspace = Workspace::new();
        workspace.write(".vscode/tasks.json", "{\n  \"version\": }");
        let error = load(&workspace.0).unwrap_err();
        assert!(error.contains("tasks.json") && error.contains("line 2"));
    }

    #[test]
    fn platform_layers_inherit_defaults_and_replace_words() {
        let value = json!({
            "version": "2.0.0",
            "type": "process", "command": "global", "args": ["default"],
            "options": {"cwd": "output", "env": {"A": "one", "C": "keep"}},
            "group": {"kind": "build", "isDefault": true},
            "problemMatcher": "$gcc",
            "presentation": {"focus": true, "echo": false},
            "linux": {"command": "linux", "options": {"env": {"B": "global"}}},
            "windows": {"command": "windows"},
            "osx": {"command": "mac"},
            "tasks": [
                {"taskName":"legacy", "detail":"hello", "hide":true, "isBackground":true, "linux": {
                    "args": ["local"], "options": {"env": {"B":"local","C":null}}, "presentation": {"focus":false,"reveal":"silent","close":true,"panel":"dedicated"}
                }},
                {}
            ]
        });
        for (platform, executable) in [("linux", "linux"), ("osx", "mac"), ("windows", "windows")] {
            let parsed = parse_file(&value, platform).unwrap();
            let workspace = Workspace::new();
            let legacy = &parsed.tasks[0];
            let output = resolve(legacy, &workspace.context()).unwrap();
            assert_eq!(output.program, executable);
            assert_eq!(output.cwd, workspace.0.join("output"));
            assert_eq!(legacy.label, "legacy");
            assert_eq!(legacy.detail.as_deref(), Some("hello"));
            assert_eq!(legacy.group, Some(Group::Build));
            assert!(legacy.is_default && legacy.hide && legacy.background);
            assert!(Matcher::new(legacy, &workspace.context()).is_some());
            assert!(!legacy.presentation.echo);
            assert_eq!(parsed.tasks[1].label, format!("process: {executable}"));
            if platform == "linux" {
                assert_eq!(output.args, ["local"]);
                assert_eq!(output.env, [("A".into(), "one".into()), ("B".into(), "local".into())]);
                assert_eq!(legacy.presentation.reveal, Reveal::Silent);
                assert!(legacy.presentation.close && !legacy.presentation.focus);
            } else {
                assert_eq!(output.args, ["default"]);
                assert!(legacy.presentation.focus);
            }
        }
    }

    #[test]
    fn input_definitions_and_dependency_discovery() {
        let parsed = file(json!({
            "inputs": [
                {"id":"first", "description":"Secret", "type":"promptString", "default":"abc", "password":true},
                {"id":"second", "type":"pickString", "options":["a", {"label":"Bee", "value":"b"}], "default":"b"},
                {"id":"third", "type":"command"},
                {"type":"promptString"}
            ],
            "tasks":[
                {"label":"all", "command":"${input:first}", "args":[{"value":"${input:second} ${input:first}", "quoting":"weak"}],
                 "options":{"cwd":"${input:cwd}","env":{"NAME":"${input:env}"}},"dependsOn":["child","second child"]},
                {"label":"child", "command":"${input:third}", "dependsOn":"all", "problemMatcher":{"fileLocation":["relative","${input:matcher}"]}},
                {"label":"second child","command":"${input:third} ${input:last}"}
            ]
        }));
        assert_eq!(parsed.inputs.len(), 3);
        assert_eq!(parsed.inputs[0].description, "Secret");
        assert!(matches!(&parsed.inputs[0].kind, InputKind::Prompt { default, password: true } if default == "abc"));
        assert!(
            matches!(&parsed.inputs[1].kind, InputKind::Pick { options, default } if options == &[("a".into(), "a".into()), ("Bee".into(), "b".into())] && default.as_deref() == Some("b"))
        );
        assert!(matches!(&parsed.inputs[2].kind, InputKind::Unsupported(kind) if kind == "command"));
        assert_eq!(
            inputs_needed(&parsed, "all"),
            ["first", "second", "cwd", "env", "third", "matcher", "last"]
        );
        assert!(inputs_needed(&parsed, "unknown").is_empty());
    }

    #[test]
    fn plans_diamond_parallel_branches_and_nested_sequence() {
        let mut parsed = file(json!({"tasks":[
            {"label":"all","dependsOn":["left","right"]},
            {"label":"left","command":"left","dependsOn":"shared"},
            {"label":"right","command":"right","dependsOn":["shared","prepare"]},
            {"label":"shared","command":"shared"},
            {"label":"prepare","command":"prepare"}
        ]}));
        assert_eq!(plan(&parsed, "all").unwrap(), [vec![3, 4], vec![1, 2]]);
        parsed.tasks[0].sequence = true;
        assert_eq!(plan(&parsed, "all").unwrap(), [vec![3], vec![1], vec![4], vec![2]]);
        parsed
            .tasks
            .push(task(json!({"label":"outer","dependsOn":["right","all"],"command":"finish"})));
        assert_eq!(plan(&parsed, "outer").unwrap(), [vec![3], vec![1], vec![4], vec![2], vec![5]]);
        parsed.tasks[0].depends_on = vec!["left".into(), "shared".into(), "right".into()];
        assert_eq!(plan(&parsed, "all").unwrap(), [vec![3], vec![1], vec![4], vec![2]]);
    }

    #[test]
    fn plan_rejects_cycles_unknown_and_object_dependencies() {
        let parsed = file(json!({"tasks":[
            {"label":"a","dependsOn":"b"},
            {"label":"b","dependsOn":"a"},
            {"label":"missing","dependsOn":"unknown"},
            {"label":"object","dependsOn":["b",{"type":"npm","script":"test"}]}
        ]}));
        let cycle = plan(&parsed, "a").unwrap_err();
        assert!(cycle.contains("cycle") && cycle.contains("a, b"));
        let missing = plan(&parsed, "missing").unwrap_err();
        assert!(missing.contains("missing") && missing.contains("unknown"));
        assert!(plan(&parsed, "other").unwrap_err().contains("other"));
        assert!(plan(&parsed, "object").unwrap_err().contains("object"));
        assert_eq!(parsed.tasks[3].depends_on, ["b"]);
        assert!(resolve(&parsed.tasks[3], &Context::default()).unwrap_err().contains("dependsOn"));
    }

    #[test]
    fn quotes_shell_families_and_preserves_shell_fragments() {
        let value = json!({
            "label":"quote", "command":"my tool",
            "args":["a b", "", {"value":"O'Reilly", "quoting":"strong"}, {"value":"expand $name","quoting":"weak"}, {"value":"x y","quoting":"escape"}]
        });
        let mut task = task(value);
        let mut cx = Context {
            shell: Some("/bin/bash".into()),
            ..Context::default()
        };
        let resolved = resolve(&task, &cx).unwrap();
        assert_eq!(resolved.program, "/bin/bash");
        assert_eq!(resolved.args.last(), Some(&resolved.display));
        assert_eq!(resolved.display, "'my tool' 'a b' '' 'O'\\''Reilly' \"expand $name\" x\\ y");
        assert_eq!(resolved.args[..resolved.args.len() - 1], *ShellFamily::Posix.flags());
        cx.shell = Some(r"C:\Program Files\PowerShell\7\PWsh.EXE".into());
        let resolved = resolve(&task, &cx).unwrap();
        assert_eq!(
            resolved.args,
            ["-Command", "& 'my tool' 'a b' '' 'O''Reilly' \"expand $name\" x\x60 y"]
        );
        cx.shell = Some("cmd.exe".into());
        let resolved = resolve(&task, &cx).unwrap();
        assert_eq!(
            resolved.args,
            ["/d", "/c", "\"\"my tool\" \"a b\" \"\" \"O'Reilly\" \"expand $name\" \"x y\"\""]
        );
        task.command = Some(Word::plain("echo this && echo that"));
        task.args.clear();
        task.options = json!({"shell":{"executable":"/opt/bash", "args":["--noprofile","-c"]}});
        let resolved = resolve(&task, &cx).unwrap();
        assert_eq!(resolved.program, "/opt/bash");
        assert_eq!(resolved.args, ["--noprofile", "-c", "echo this && echo that"]);
        assert_eq!(ShellFamily::Cmd.quote(r"C:\space here\", Quoting::Strong).0, r#""C:\space here\\""#);
        assert_eq!(ShellFamily::Cmd.quote("x&y", Quoting::Escape).0, "x^&y");
        assert_eq!(ShellFamily::Posix.quote("'already quoted'", Quoting::Auto).0, "'already quoted'");
    }

    #[test]
    fn resolves_variables_once_with_paths_options_and_settings() {
        let workspace = Workspace::new();
        workspace.write(
            ".vscode/settings.json",
            r#"{"task.number": 42, "task": {"flag": true}, "literal": "${input:again}", /* end */}"#,
        );
        workspace.write(
            ".vscode/tasks.json",
            r#"{"tasks":[
            {"label":"build me","type":"process","command":"builder","group":{"kind":"build","isDefault":true}},
            {"label":"vars","type":"process","command":"${workspaceFolder}/tool","args":[
                "${workspaceRoot}","${workspaceFolderBasename}","${file}","${fileWorkspaceFolder}",
                "${relativeFile}","${relativeFileDirname}","${fileBasename}","${fileBasenameNoExtension}","${fileExtname}",
                "${fileDirname}","${fileDirnameBasename}","${lineNumber}:${columnNumber}","${selectedText}",
                "${execPath}","${userHome}","${env:PATH}","${env:EDITTR_TEST_NONEXISTENT_TASK_ENV}",
                "${input:name}","${defaultBuildTask}","${pathSeparator}${/}",
                "${config:task.number}","${config:task.flag}","${config:literal}","${cwd}"
            ],"options":{"cwd":"build","env":{"SOURCE":"${fileBasename}", "IGNORED":null}}}
        ]}"#,
        );
        let parsed = load(&workspace.0).unwrap();
        let cx = Context {
            file: Some(workspace.0.join("src/main.rs")),
            line: 27,
            column: 3,
            selected_text: "a b\nc".into(),
            inputs: HashMap::from([("name".into(), "${fileBasename}".into())]),
            ..workspace.context()
        };
        let resolved = resolve(&parsed.tasks[1], &cx).unwrap();
        let root = workspace.0.to_string_lossy();
        let base = workspace.0.file_name().unwrap().to_string_lossy();
        let slash = std::path::MAIN_SEPARATOR;
        assert_eq!(resolved.program, format!("{root}/tool"));
        assert_eq!(resolved.cwd, workspace.0.join("build"));
        assert_eq!(resolved.env, [("SOURCE".into(), "main.rs".into())]);
        let expected = [
            root.into_owned(),
            base.clone().into_owned(),
            cx.file.as_ref().unwrap().display().to_string(),
            workspace.0.display().to_string(),
            Path::new("src").join("main.rs").display().to_string(),
            "src".into(),
            "main.rs".into(),
            "main".into(),
            ".rs".into(),
            workspace.0.join("src").display().to_string(),
            "src".into(),
            "27:3".into(),
            "a b\nc".into(),
            env::current_exe().unwrap().display().to_string(),
            dirs::home_dir().unwrap().display().to_string(),
            env::var("PATH").unwrap_or_default(),
            String::new(),
            "${fileBasename}".into(),
            "build me".into(),
            format!("{slash}{slash}"),
            "42".into(),
            "true".into(),
            "${input:again}".into(),
            workspace.0.join("build").display().to_string(),
        ];
        assert_eq!(resolved.args, expected);
        let named = task(json!({"type":"process","command":"echo","args":[format!("${{workspaceFolder:{base}}}")]}));
        assert_eq!(resolve(&named, &cx).unwrap().args, [workspace.0.display().to_string()]);
    }

    #[test]
    fn names_unavailable_variables_and_task_types_in_errors() {
        let cx = Context::default();
        for variable in [
            "file",
            "relativeFile",
            "workspaceFolder:missing",
            "input:missing",
            "command:extension.run",
            "config:missing",
            "unrecognized",
        ] {
            let task = task(json!({"label":"failure", "command":format!("${{{variable}}}")}));
            let error = resolve(&task, &cx).unwrap_err();
            assert!(error.contains("failure") && error.contains(variable), "{error}");
        }
        let extension = task(json!({"label":"extension","type":"customExtension"}));
        let error = resolve(&extension, &cx).unwrap_err();
        assert!(error.contains("extension") && error.contains("customExtension"));
    }

    #[test]
    fn detects_top_level_projects_and_resolves_task_types() {
        let workspace = Workspace::new();
        workspace.write(
            ".vscode/tasks.json",
            r#"{"version":"2.0.0","tasks":[{"label":"npm: build","command":"custom"}]}"#,
        );
        workspace.write("package.json", r#"{"scripts":{"build":"tsc","compile":"tsc","test":"test"}}"#);
        workspace.write("yarn.lock", "");
        workspace.write("sub/pnpm-lock.yaml", "");
        workspace.write("Cargo.toml", "[workspace]");
        let mut make = ".PHONY: all\nall: build\n%: special\n$(NAME): rule\nSOME := value\n\tignored: recipe\n".to_owned();
        for n in 0..100 {
            make.push_str(&format!("target-{n}:\n"));
        }
        workspace.write("Makefile", &make);
        let parsed = load(&workspace.0).unwrap();
        assert_eq!(parsed.tasks[0].source, "tasks.json");
        assert_eq!(parsed.tasks.iter().filter(|task| task.label == "npm: build").count(), 1);
        let get = |label| parsed.tasks.iter().find(|task| task.label == label).unwrap();
        assert_eq!(get("npm: compile").group, Some(Group::Build));
        assert_eq!(get("npm: test").group, Some(Group::Test));
        assert_eq!(parsed.tasks.iter().filter(|task| task.source == "cargo").count(), 5);
        assert_eq!(parsed.tasks.iter().filter(|task| task.source == "make").count(), 50);
        assert_eq!(get("make: all").source, "make");
        assert_eq!(resolve(get("make: all"), &workspace.context()).unwrap().args, ["--", "all"]);
        assert!(Matcher::new(get("cargo: build"), &workspace.context()).is_some());
        assert_eq!(resolve(get("cargo: test"), &workspace.context()).unwrap().args, ["test"]);
        let watch = task(json!({"type":"typescript", "tsconfig":"configs/tsconfig.json", "option":"watch"}));
        let watch = resolve(&watch, &workspace.context()).unwrap();
        assert!(watch.display.contains("configs/tsconfig.json") && watch.display.contains("--watch"));
        let npm = task(json!({"type":"npm", "script":"compile", "path":"sub"}));
        let npm = resolve(&npm, &workspace.context()).unwrap();
        assert_eq!(npm.cwd, workspace.0.join("sub"));
        assert!(npm.display.starts_with("pnpm run") || npm.display.starts_with("pnpm 'run'"));
        assert_eq!(npm_manager(&workspace.0, &workspace.0), "yarn");
        let missing = Workspace::new();
        missing.write("child/package.json", r#"{"scripts":{"build":"tsc"}}"#);
        assert!(load(&missing.0).unwrap().tasks.is_empty());
        missing.write("bun.lockb", "");
        assert_eq!(npm_manager(&missing.0, &missing.0), "bun");
    }

    fn matcher(value: Value, cx: &Context) -> Matcher {
        Matcher::new(&task(json!({"command":"build", "problemMatcher":value})), cx).unwrap()
    }

    fn one_problem(events: Vec<Event>) -> (PathBuf, Diagnostic) {
        let mut events = events.into_iter();
        let Some(Event::Problem(path, diagnostic)) = events.next() else {
            panic!("expected problem event");
        };
        assert!(events.next().is_none());
        (path, diagnostic)
    }

    #[test]
    fn every_builtin_matches_real_tool_output() {
        let workspace = Workspace::new();
        let cx = workspace.context();
        type Sample = (
            &'static str,
            &'static [&'static str],
            &'static str,
            usize,
            usize,
            Severity,
            &'static str,
        );
        let cases: &[Sample] = &[
            (
                "$gcc",
                &["src/main.c:7:13: error: expected ';' before 'return'"],
                "src/main.c",
                6,
                12,
                Severity::Error,
                "expected ';'",
            ),
            (
                "$tsc",
                &["src/index.ts(2,9): error TS2322: Type 'number' is not assignable to type 'string'."],
                "src/index.ts",
                1,
                8,
                Severity::Error,
                "TS2322",
            ),
            (
                "$tsc-watch",
                &["src/index.ts:3:11 - error TS2304: Cannot find name 'greet'."],
                "src/index.ts",
                2,
                10,
                Severity::Error,
                "TS2304",
            ),
            (
                "$rustc",
                &["error[E0308]: mismatched types", " --> src/main.rs:3:16"],
                "src/main.rs",
                2,
                15,
                Severity::Error,
                "E0308",
            ),
            (
                "$rustc-watch",
                &["warning: unused variable: \x60x\x60", " --> src/main.rs:2:9"],
                "src/main.rs",
                1,
                8,
                Severity::Warning,
                "unused variable",
            ),
            (
                "$go",
                &["./main.go:6:2: undefined: fmt"],
                "main.go",
                5,
                1,
                Severity::Error,
                "undefined: fmt",
            ),
            (
                "$eslint-compact",
                &["/project/main.js: line 2, col 7, Error - 'x' is assigned a value but never used. (no-unused-vars)"],
                "/project/main.js",
                1,
                6,
                Severity::Error,
                "no-unused-vars",
            ),
            (
                "$eslint-stylish",
                &[
                    "/project/main.js",
                    "  2:7  error  'x' is assigned a value but never used  no-unused-vars",
                ],
                "/project/main.js",
                1,
                6,
                Severity::Error,
                "no-unused-vars",
            ),
            (
                "$msCompile",
                &["1>src\\main.cpp(12,5): error C2143: syntax error: missing ';' before '}'"],
                "src\\main.cpp",
                11,
                4,
                Severity::Error,
                "C2143",
            ),
            (
                "$lessCompile",
                &["NameError: variable @primary is undefined in file styles.less line no. 4"],
                "styles.less",
                3,
                0,
                Severity::Error,
                "undefined",
            ),
            (
                "$jshint",
                &["app.js: line 4, col 12, Missing semicolon. (W033)"],
                "app.js",
                3,
                11,
                Severity::Warning,
                "Missing semicolon",
            ),
            (
                "$python",
                &["  File \"main.py\", line 12, in <module>"],
                "main.py",
                11,
                0,
                Severity::Error,
                "in <module>",
            ),
            (
                "$cmake",
                &["CMake Error at CMakeLists.txt:14 (add_executable):"],
                "CMakeLists.txt",
                13,
                0,
                Severity::Error,
                "(add_executable)",
            ),
        ];
        for &(name, lines, path, line, col, severity, message) in cases {
            let mut matcher = matcher(json!(name), &cx);
            let events = lines
                .iter()
                .flat_map(|line| matcher.line(line))
                .filter(|event| matches!(event, Event::Problem(..)))
                .collect();
            let (actual, diagnostic) = one_problem(events);
            assert_eq!(actual, normalize_path(&workspace.0.join(path)), "{name}");
            assert_eq!(
                (diagnostic.line, diagnostic.col_start, diagnostic.severity),
                (line, col, severity),
                "{name}"
            );
            assert!(diagnostic.message.contains(message), "{name}: {:?}", diagnostic.message);
            assert!(diagnostic.source.is_some(), "{name}");
        }
    }

    #[test]
    fn stylish_loop_resets_for_the_next_file() {
        let workspace = Workspace::new();
        let mut matcher = matcher(json!("$eslint-stylish"), &workspace.context());
        assert!(matcher.line("./one.js").is_empty());
        let first = one_problem(matcher.line("  1:5  error    Missing semicolon  semi"));
        let second = one_problem(matcher.line("  3:4  warning  Unexpected console statement  no-console"));
        assert_eq!(first.0, second.0);
        assert_eq!(second.1.line, 2);
        assert_eq!(second.1.severity, Severity::Warning);
        assert_eq!(second.1.message, "no-console: Unexpected console statement");
        assert!(matcher.line("./two.js").is_empty());
        assert_eq!(one_problem(matcher.line("  2:1  error  bad  rule")).0, workspace.0.join("two.js"));
        assert!(matcher.line("").is_empty());
        assert!(matcher.line("  1:1  error  unrelated").is_empty());
    }

    #[test]
    fn object_matchers_handle_locations_named_patterns_and_invalid_regs() {
        let workspace = Workspace::new();
        let cx = workspace.context();
        let mut matcher = matcher(
            json!([
                "$does-not-exist",
                {"pattern":{"regexp":"(?<=bad)x"}},
                {"pattern":{"regexp":r"(x)\1"}},
                {"base":"$gcc","owner":"custom-owner","source":"custom-source", "fileLocation":["relative","${workspaceFolder}/build"],
                 "pattern":{"regexp":r"^(.+)\s+(\d+,\d+,\d+,\d+)\s+(.*)$","file":1,"location":2,"message":3}, "severity":"warning"},
                {"owner":"typescript-owner","fileLocation":"absolute","pattern":"$tsc"},
                {"owner":"lint", "pattern":{"kind":"file","regexp":"^lint (.+): (.*)$", "file":1,"message":2}}
            ]),
            &cx,
        );
        let (path, diagnostic) = one_problem(matcher.line("src/../source.c 2,5,4,9 range"));
        assert_eq!(path, workspace.0.join("build/source.c"));
        assert_eq!(
            (diagnostic.line, diagnostic.col_start, diagnostic.end_line, diagnostic.col_end),
            (1, 4, 3, 8)
        );
        assert_eq!(diagnostic.source.as_deref(), Some("custom-source"));
        assert_eq!(diagnostic.severity, Severity::Warning);
        let (path, diagnostic) = one_problem(matcher.line("/some/index.ts(7,12): error TS1234: problem"));
        assert_eq!(path, PathBuf::from(std::path::MAIN_SEPARATOR.to_string()).join("some/index.ts"));
        assert_eq!(diagnostic.source.as_deref(), Some("typescript-owner"));
        let (_, diagnostic) = one_problem(matcher.line("lint README.md: missing heading"));
        assert_eq!((diagnostic.line, diagnostic.col_start, diagnostic.col_end), (0, 0, 1));
        let (_, diagnostic) = one_problem(matcher.line(&format!("lint README.md: {}", "🦀".repeat(2048))));
        assert!(diagnostic.message.len() < 4096);
        assert!(Matcher::new(&task(json!({"problemMatcher":{"pattern":{"regexp":r"(\d+)\1"}}})), &cx).is_none());
    }

    #[test]
    fn background_startup_and_repeated_watch_cycles() {
        let cx = Context::default();
        let mut custom = matcher(
            json!({"background":{"activeOnStart":true,"beginsPattern":{"regexp":"^BEGIN$"},"endsPattern":"^END$"}}),
            &cx,
        );
        assert!(custom.waits_for_end());
        assert_eq!(custom.line("END"), [Event::Begin, Event::End]);
        assert!(custom.line("END").is_empty());
        assert_eq!(custom.line("BEGIN"), [Event::Begin]);
        assert!(custom.line("BEGIN").is_empty());
        assert_eq!(custom.line("END"), [Event::End]);
        let mut tsc = matcher(json!("$tsc-watch"), &cx);
        assert_eq!(tsc.line("[12:37:14 PM] Starting compilation in watch mode..."), [Event::Begin]);
        assert_eq!(tsc.line("[12:37:15 PM] Found 0 errors. Watching for file changes."), [Event::End]);
        let mut rust = matcher(json!("$rustc-watch"), &cx);
        assert!(rust.line("waiting").is_empty());
        assert_eq!(rust.line("[Running 'cargo check']"), [Event::Begin]);
        assert_eq!(rust.line("[Finished running. Exit status: 0]"), [Event::End]);
        assert!(!matcher(json!("$gcc"), &cx).waits_for_end());
    }
}
