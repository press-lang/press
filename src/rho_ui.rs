//! Terminal UI for `rho`: the no-argument command menu and the live progress
//! view for `rho build`. The build pipeline reports through [`Progress`]; the
//! interactive view (or a plain printer when stdout is not a terminal, e.g. CI)
//! consumes those updates.

use std::collections::VecDeque;
use std::ffi::OsStr;
use std::fs;
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::mpsc::{channel, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::rho_plugin::pin_hint;
use press::environment::{EnvironmentStore, LanguageEnvironment};
use press::plugins::{self, InstallPlan};
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, List, ListItem, ListState, Paragraph, Wrap};
use ratatui::{DefaultTerminal, Frame};

const LOG_CAPACITY: usize = 2000;
const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// One update from the build pipeline to whoever is watching it.
pub enum Update {
    Start(String),
    Log(String),
    Done { label: String, error: Option<String> },
    Finish(Result<PathBuf, String>),
}

/// Sending half handed to the build pipeline.
#[derive(Clone)]
pub struct Progress {
    tx: Sender<Update>,
    /// Label of the first step that failed, for structured error reports.
    failed: Arc<Mutex<Option<String>>>,
}

impl Progress {
    pub fn new() -> (Progress, Receiver<Update>) {
        let (tx, rx) = channel();
        (
            Progress {
                tx,
                failed: Arc::new(Mutex::new(None)),
            },
            rx,
        )
    }

    /// The step that failed first, if any.
    pub fn failed_stage(&self) -> Option<String> {
        self.failed.lock().ok().and_then(|stage| stage.clone())
    }

    fn send(&self, update: Update) {
        // The watcher may already be gone (e.g. cancelled); ignore that.
        let _ = self.tx.send(update);
    }

    pub fn log(&self, line: impl AsRef<str>) {
        self.send(Update::Log(sanitize(line.as_ref())));
    }

    /// Run `f` as a named step, reporting when it starts and how it ends.
    pub fn step<T>(
        &self,
        label: impl Into<String>,
        f: impl FnOnce() -> Result<T, String>,
    ) -> Result<T, String> {
        let label = label.into();
        self.send(Update::Start(label.clone()));
        let result = f();
        if result.is_err() {
            if let Ok(mut failed) = self.failed.lock() {
                if failed.is_none() {
                    *failed = Some(label.clone());
                }
            }
        }
        self.send(Update::Done {
            label,
            error: result.as_ref().err().cloned(),
        });
        result
    }

    pub fn finish(&self, result: Result<PathBuf, String>) {
        self.send(Update::Finish(result));
    }

    /// Run a child process, streaming its stdout and stderr into the log.
    pub fn run(&self, cmd: &mut Command) -> io::Result<ExitStatus> {
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = cmd.spawn()?;
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        std::thread::scope(|scope| {
            if let Some(out) = stdout {
                scope.spawn(move || self.pump(out));
            }
            if let Some(err) = stderr {
                scope.spawn(move || self.pump(err));
            }
            child.wait()
        })
    }

    fn pump(&self, reader: impl Read) {
        for line in BufReader::new(reader).lines().map_while(Result::ok) {
            self.log(line);
        }
    }
}

/// Strip ANSI escapes and control characters so child output can't disturb the screen.
fn sanitize(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\x1b' => {
                if chars.peek() == Some(&'[') {
                    chars.next();
                    for n in chars.by_ref() {
                        if n.is_ascii_alphabetic() {
                            break;
                        }
                    }
                }
            }
            '\t' => out.push_str("    "),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

/// Show the build's progress until it finishes. Returns `None` if the user cancels.
pub fn watch_build(
    rx: Receiver<Update>,
    interactive: bool,
    project: &Path,
) -> Option<Result<PathBuf, String>> {
    if !interactive {
        return Some(print_updates(rx));
    }
    match build_view(rx, project) {
        Ok(outcome) => outcome,
        Err(e) => Some(Err(format!("terminal error: {}", e))),
    }
}

/// Consume the build updates without printing anything and return the result.
/// Used for machine-readable (`--json`) runs.
pub fn collect_build(rx: Receiver<Update>) -> Result<PathBuf, String> {
    for update in rx {
        if let Update::Finish(outcome) = update {
            return outcome;
        }
    }
    Err("build thread stopped unexpectedly".to_string())
}

fn print_updates(rx: Receiver<Update>) -> Result<PathBuf, String> {
    for update in rx {
        match update {
            Update::Start(label) => println!("==> {}", label),
            Update::Log(line) => println!("    {}", line),
            Update::Done {
                label,
                error: Some(e),
            } => eprintln!("==> {} failed: {}", label, e),
            Update::Done { .. } => {}
            Update::Finish(result) => return result,
        }
    }
    Err("build thread stopped unexpectedly".to_string())
}

// ---------------------------------------------------------------------------
// Build progress view
// ---------------------------------------------------------------------------

struct Step {
    label: String,
    started: Instant,
    ended: Option<Instant>,
    error: Option<String>,
}

struct BuildView {
    project: String,
    steps: Vec<Step>,
    log: VecDeque<String>,
    result: Option<Result<PathBuf, String>>,
    frame: usize,
}

impl BuildView {
    fn new(project: &Path) -> Self {
        BuildView {
            project: project.display().to_string(),
            steps: Vec::new(),
            log: VecDeque::new(),
            result: None,
            frame: 0,
        }
    }

    fn push_log(&mut self, line: String) {
        if self.log.len() == LOG_CAPACITY {
            self.log.pop_front();
        }
        self.log.push_back(line);
    }

    fn apply(&mut self, update: Update) {
        match update {
            Update::Start(label) => self.steps.push(Step {
                label,
                started: Instant::now(),
                ended: None,
                error: None,
            }),
            Update::Log(line) => self.push_log(line),
            Update::Done { label, error } => {
                if let Some(step) = self
                    .steps
                    .iter_mut()
                    .rev()
                    .find(|s| s.ended.is_none() && s.label == label)
                {
                    step.ended = Some(Instant::now());
                    step.error = error.clone();
                }
                if let Some(e) = error {
                    self.push_log(format!("failed: {}: {}", label, e));
                }
            }
            Update::Finish(result) => self.result = Some(result),
        }
    }

    fn render(&self, frame: &mut Frame) {
        let [header, steps_area, log_area, footer] = Layout::vertical([
            Constraint::Length(3),
            Constraint::Percentage(40),
            Constraint::Min(5),
            Constraint::Length(1),
        ])
        .areas(frame.area());

        let (status, color) = match &self.result {
            None => ("running", Color::Yellow),
            Some(Ok(_)) => ("succeeded", Color::Green),
            Some(Err(_)) => ("failed", Color::Red),
        };
        let title = Line::from(vec![
            Span::styled(" rho build ", Style::new().add_modifier(Modifier::BOLD)),
            Span::styled(
                format!(" {} ", self.project),
                Style::new().add_modifier(Modifier::DIM),
            ),
            Span::styled(
                status,
                Style::new().fg(color).add_modifier(Modifier::BOLD),
            ),
        ]);
        frame.render_widget(Paragraph::new(title).block(Block::bordered()), header);

        let visible = steps_area.height.saturating_sub(2) as usize;
        let skip = self.steps.len().saturating_sub(visible);
        let items: Vec<ListItem> = self
            .steps
            .iter()
            .skip(skip)
            .map(|step| self.step_item(step))
            .collect();
        frame.render_widget(
            List::new(items).block(Block::bordered().title(" steps ")),
            steps_area,
        );

        let visible = log_area.height.saturating_sub(2) as usize;
        let skip = self.log.len().saturating_sub(visible);
        let lines: Vec<Line> = self
            .log
            .iter()
            .skip(skip)
            .map(|l| Line::from(l.as_str()))
            .collect();
        frame.render_widget(
            Paragraph::new(lines).block(Block::bordered().title(" output ")),
            log_area,
        );

        let hint = if self.result.is_some() {
            "closing"
        } else {
            "q / Esc / Ctrl+C: cancel"
        };
        frame.render_widget(
            Paragraph::new(hint).style(Style::new().add_modifier(Modifier::DIM)),
            footer,
        );
    }

    fn step_item(&self, step: &Step) -> ListItem<'static> {
        let (icon, color) = match (step.ended, step.error.is_some()) {
            (None, _) => (SPINNER[self.frame % SPINNER.len()], Color::Yellow),
            (Some(_), false) => ("✔", Color::Green),
            (Some(_), true) => ("✘", Color::Red),
        };
        let end = step.ended.unwrap_or_else(Instant::now);
        let secs = end.duration_since(step.started).as_secs_f64();
        ListItem::new(Line::from(vec![
            Span::styled(format!(" {} ", icon), Style::new().fg(color)),
            Span::raw(step.label.clone()),
            Span::styled(
                format!("  {:.1}s", secs),
                Style::new().add_modifier(Modifier::DIM),
            ),
        ]))
    }
}

fn build_view(rx: Receiver<Update>, project: &Path) -> io::Result<Option<Result<PathBuf, String>>> {
    let mut terminal = ratatui::init();
    let outcome = build_loop(&mut terminal, rx, project);
    ratatui::restore();
    outcome
}

fn build_loop(
    terminal: &mut DefaultTerminal,
    rx: Receiver<Update>,
    project: &Path,
) -> io::Result<Option<Result<PathBuf, String>>> {
    let mut view = BuildView::new(project);
    loop {
        loop {
            match rx.try_recv() {
                Ok(update) => view.apply(update),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    if view.result.is_none() {
                        view.result = Some(Err("build thread stopped unexpectedly".to_string()));
                    }
                    break;
                }
            }
        }

        view.frame = view.frame.wrapping_add(1);
        terminal.draw(|frame| view.render(frame))?;

        // A finished build closes the view by itself. On failure the error is
        // printed as JSON after the terminal is restored, so no key press is
        // needed and a scripted run cannot block here.
        if view.result.is_some() {
            return Ok(view.result.take());
        }

        if !event::poll(Duration::from_millis(100))? {
            continue;
        }
        let Event::Key(key) = event::read()? else {
            continue;
        };
        if key.kind != KeyEventKind::Press {
            continue;
        }
        let ctrl_c = key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl_c || matches!(key.code, KeyCode::Char('q') | KeyCode::Esc) {
            return Ok(None);
        }
    }
}

// ---------------------------------------------------------------------------
// No-argument command menu
// ---------------------------------------------------------------------------

struct MenuCommand {
    name: &'static str,
    arg: Option<&'static str>,
    description: &'static str,
}

const COMMANDS: [MenuCommand; 6] = [
    MenuCommand {
        name: "build",
        arg: None,
        description: "Find a main.pressl anywhere on the disk, then build it",
    },
    MenuCommand {
        name: "index",
        arg: None,
        description: "Write pressINDEX/<lang>/<lib>.json member lists",
    },
    MenuCommand {
        name: "sandbox",
        arg: Some("<language>"),
        description: "Print the global sandbox path for a language",
    },
    MenuCommand {
        name: "env",
        arg: None,
        description: "Manage global language environments",
    },
    MenuCommand {
        name: "plugin",
        arg: None,
        description: "Find, review and install plugins",
    },
    MenuCommand {
        name: "help",
        arg: None,
        description: "Show command-line usage",
    },
];

/// Directories skipped while searching for projects.
const SEARCH_SKIP_DIRS: [&str; 9] = [
    "target",
    "node_modules",
    "proc",
    "sys",
    "dev",
    "run",
    "boot",
    "lost+found",
    "snap",
];

const MAIN_PROJECTS: SearchLabels = SearchLabels {
    noun: "project",
    heading: " projects ",
    marker: "main.pressl",
};
/// How deep below the home directory the project search descends.
const SEARCH_MAX_DEPTH: usize = 12;

/// Let the user pick a command and the project it runs in. Returns the
/// command's arguments (command name first), or `None` to quit.
pub fn run_menu() -> io::Result<Option<Vec<String>>> {
    let mut terminal = ratatui::init();
    let choice = menu_loop(&mut terminal);
    ratatui::restore();
    choice
}

struct Menu {
    commands: ListState,
    /// Directory the chosen command runs in.
    project: PathBuf,
    home: PathBuf,
    /// Pending argument prompt for a command that needs one.
    input: Option<String>,
    /// Open project search, if any.
    search: Option<ProjectSearch>,
    /// Command to run as soon as the open search picks a project.
    search_command: Option<String>,
    /// Open plugin installer, if any.
    plugin: Option<PluginBrowser>,
}

fn menu_loop(terminal: &mut DefaultTerminal) -> io::Result<Option<Vec<String>>> {
    let mut commands = ListState::default();
    commands.select(Some(0));
    let mut menu = Menu {
        commands,
        project: std::env::current_dir()?,
        home: home_dir(),
        input: None,
        search: None,
        search_command: None,
        plugin: None,
    };

    loop {
        terminal.draw(|frame| draw(frame, &mut menu))?;

        let Event::Key(key) = event::read()? else {
            continue;
        };
        if key.kind != KeyEventKind::Press {
            continue;
        }

        if let Some(search) = menu.search.as_mut() {
            match search.key(key.code) {
                SearchStep::Continue => {}
                SearchStep::Cancel => {
                    menu.search = None;
                    menu.search_command = None;
                }
                SearchStep::Pick(path) => {
                    menu.project = path;
                    menu.search = None;
                    if let Some(command) = menu.search_command.take() {
                        let project = menu.project.display().to_string();
                        return start(&menu, vec![command, project]);
                    }
                }
            }
            continue;
        }

        if let Some(browser) = menu.plugin.as_mut() {
            if let PluginStep::Exit = browser.key(key.code) {
                menu.plugin = None;
            }
            continue;
        }

        let selected = menu.commands.selected().unwrap_or(0);

        if menu.input.is_some() {
            match key.code {
                KeyCode::Esc => menu.input = None,
                KeyCode::Backspace => {
                    if let Some(text) = menu.input.as_mut() {
                        text.pop();
                    }
                }
                KeyCode::Char(c) => {
                    if let Some(text) = menu.input.as_mut() {
                        text.push(c);
                    }
                }
                KeyCode::Enter => {
                    let argument = menu.input.as_deref().unwrap_or_default().trim();
                    if !argument.is_empty() {
                        let mut argv = vec![COMMANDS[selected].name.to_string()];
                        argv.extend(argument.split_whitespace().map(str::to_string));
                        return start(&menu, argv);
                    }
                }
                _ => {}
            }
            continue;
        }

        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => return Ok(None),
            KeyCode::Char('/') => {
                terminal.draw(|frame| draw_status(frame, "Searching for projects..."))?;
                menu.search_command = None;
                menu.search = Some(ProjectSearch::new(
                    find_with_marker(&menu.home, is_project_marker),
                    menu.home.clone(),
                    PROJECTS,
                ));
            }
            KeyCode::Up | KeyCode::Char('k') => {
                menu.commands.select(Some(selected.saturating_sub(1)));
            }
            KeyCode::Down | KeyCode::Char('j') => {
                menu.commands
                    .select(Some((selected + 1).min(COMMANDS.len() - 1)));
            }
            KeyCode::Enter => {
                let name = COMMANDS[selected].name;
                if name == "plugin" {
                    menu.plugin = Some(PluginBrowser::new(
                        menu.home.clone(),
                        menu.project.clone(),
                    ));
                    continue;
                }
                if name == "build" {
                    // A build needs a main.pressl. Search the whole file system
                    // and build whichever project the user selects.
                    terminal.draw(|frame| {
                        draw_status(frame, "Searching the file system for main.pressl...")
                    })?;
                    menu.search_command = Some("build".to_string());
                    menu.search = Some(ProjectSearch::new(
                        find_build_projects(),
                        menu.home.clone(),
                        MAIN_PROJECTS,
                    ));
                    continue;
                }
                if COMMANDS[selected].arg.is_none() {
                    return start(&menu, vec![name.to_string()]);
                }
                menu.input = Some(String::new());
            }
            _ => {}
        }
    }
}

/// Make the chosen project the working directory, then hand back the command.
fn start(menu: &Menu, argv: Vec<String>) -> io::Result<Option<Vec<String>>> {
    std::env::set_current_dir(&menu.project)?;
    Ok(Some(argv))
}

fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Every directory under `root` that directly holds a file `marker` accepts.
/// Hidden directories, symlinks and build/cache directories are not followed.
fn find_with_marker(root: &Path, marker: fn(&OsStr) -> bool) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut stack = vec![(root.to_path_buf(), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        let mut is_project = false;
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let name = entry.file_name();
            if kind.is_dir() {
                if depth < SEARCH_MAX_DEPTH && !skip_search_dir(&name) {
                    stack.push((entry.path(), depth + 1));
                }
            } else if kind.is_file() && marker(&name) {
                is_project = true;
            }
        }
        if is_project {
            found.push(dir);
        }
    }
    found.sort();
    found
}

fn is_project_marker(name: &OsStr) -> bool {
    name.to_str()
        .is_some_and(|n| n.ends_with(".pressl") || n == "rho.list")
}

fn is_main_marker(name: &OsStr) -> bool {
    name.to_str() == Some("main.pressl")
}

/// Every project with a `main.pressl` entry point, searched from the
/// filesystem root. A `pressSRC` directory maps to its project directory.
fn find_build_projects() -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = find_with_marker(Path::new("/"), is_main_marker)
        .into_iter()
        .map(|dir| match dir.file_name().and_then(|name| name.to_str()) {
            Some("pressSRC") => dir.parent().map(Path::to_path_buf).unwrap_or(dir),
            _ => dir,
        })
        .collect();
    found.sort();
    found.dedup();
    found
}

fn is_plugin_marker(name: &OsStr) -> bool {
    name.to_str() == Some("plugin.json")
}

fn skip_search_dir(name: &OsStr) -> bool {
    name.to_str()
        .is_none_or(|n| n.starts_with('.') || SEARCH_SKIP_DIRS.contains(&n))
}

/// Show a path relative to the home directory as `~/...`.
fn display_path(path: &Path, home: &Path) -> String {
    match path.strip_prefix(home) {
        Ok(rest) if rest.as_os_str().is_empty() => "~".to_string(),
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => path.display().to_string(),
    }
}

/// Projects whose path contains every whitespace-separated term of `query`.
fn filter_projects<'a>(found: &'a [PathBuf], query: &str) -> Vec<&'a PathBuf> {
    let terms: Vec<String> = query
        .to_lowercase()
        .split_whitespace()
        .map(str::to_string)
        .collect();
    found
        .iter()
        .filter(|path| {
            let text = path.display().to_string().to_lowercase();
            terms.iter().all(|term| text.contains(term))
        })
        .collect()
}

enum SearchStep {
    Continue,
    Cancel,
    Pick(PathBuf),
}

/// Wording for a search: what is being found, and what marks it on disk.
struct SearchLabels {
    noun: &'static str,
    heading: &'static str,
    marker: &'static str,
}

const PROJECTS: SearchLabels = SearchLabels {
    noun: "project",
    heading: " projects ",
    marker: ".pressl files or rho.list",
};

const PLUGINS: SearchLabels = SearchLabels {
    noun: "plugin",
    heading: " plugins ",
    marker: "plugin.json",
};

struct ProjectSearch {
    found: Vec<PathBuf>,
    query: String,
    state: ListState,
    home: PathBuf,
    labels: SearchLabels,
}

impl ProjectSearch {
    fn new(found: Vec<PathBuf>, home: PathBuf, labels: SearchLabels) -> Self {
        let mut state = ListState::default();
        state.select(Some(0));
        ProjectSearch {
            found,
            query: String::new(),
            state,
            home,
            labels,
        }
    }

    fn key(&mut self, code: KeyCode) -> SearchStep {
        let count = filter_projects(&self.found, &self.query).len();
        let selected = self.state.selected().unwrap_or(0);
        match code {
            KeyCode::Esc => return SearchStep::Cancel,
            KeyCode::Enter => {
                if let Some(path) = filter_projects(&self.found, &self.query).get(selected) {
                    return SearchStep::Pick((*path).clone());
                }
            }
            KeyCode::Up => self.state.select(Some(selected.saturating_sub(1))),
            KeyCode::Down => self
                .state
                .select(Some((selected + 1).min(count.saturating_sub(1)))),
            KeyCode::Backspace => {
                self.query.pop();
                self.state.select(Some(0));
            }
            KeyCode::Char(c) => {
                self.query.push(c);
                self.state.select(Some(0));
            }
            _ => {}
        }
        SearchStep::Continue
    }
}

// ---------------------------------------------------------------------------
// Plugin installer
// ---------------------------------------------------------------------------

enum PluginStep {
    Continue,
    Exit,
}

/// A filesystem search over directories that hold a plugin manifest. Picking
/// one shows the same install plan the CLI prints, and only then runs the
/// install (the executable handshake is third-party code, so it stays behind
/// an explicit confirmation).
struct PluginBrowser {
    store: EnvironmentStore,
    found: Vec<PathBuf>,
    query: String,
    state: ListState,
    home: PathBuf,
    plan: Option<plugins::InstallPlan>,
    message: Option<String>,
}

impl PluginBrowser {
    fn new(home: PathBuf, project: PathBuf) -> Self {
        let mut found = find_plugin_dirs(&home);
        if project != home {
            found.extend(find_plugin_dirs(&project));
        }
        found.sort();
        found.dedup();
        let mut state = ListState::default();
        if !found.is_empty() {
            state.select(Some(0));
        }
        Self {
            store: EnvironmentStore::from_env(),
            found,
            query: String::new(),
            state,
            home,
            plan: None,
            message: None,
        }
    }

    fn key(&mut self, code: KeyCode) -> PluginStep {
        // Confirmation step: only y runs anything. Any other key returns to
        // the browser without side effects.
        if let Some(plan) = self.plan.take() {
            match code {
                KeyCode::Char('y') | KeyCode::Char('Y') => {
                    let tag = plan.manifest.tag.clone();
                    let version = plan.manifest.version.clone();
                    match plugins::install(&self.store, &plan.source.directory, true, false) {
                        Ok(plugin) => {
                            self.message = Some(format!(
                                "installed plugin {} {} -> {}\npin it for a project with: rho plugin pin {} {}",
                                plugin.tag(),
                                plugin.version(),
                                plugin.exe.display(),
                                tag,
                                version
                            ));
                        }
                        Err(error) => self.message = Some(format!("Error: {}", error)),
                    }
                }
                KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                    self.message = Some("Install cancelled".to_string());
                }
                _ => self.plan = Some(plan),
            }
            return PluginStep::Continue;
        }

        let matches = filter_projects(&self.found, &self.query);
        let selected = self.state.selected().unwrap_or(0);
        match code {
            KeyCode::Esc => return PluginStep::Exit,
            KeyCode::Up => {
                self.state.select(Some(selected.saturating_sub(1)));
            }
            KeyCode::Down => {
                self.state
                    .select(Some((selected + 1).min(matches.len().saturating_sub(1))));
            }
            KeyCode::Backspace => {
                self.query.pop();
                self.state.select(Some(0));
            }
            KeyCode::Char(c) => {
                self.query.push(c);
                self.state.select(Some(0));
            }
            KeyCode::Enter => {
                let path = matches.get(selected).map(|path| (*path).clone());
                if let Some(path) = path {
                    self.message = None;
                    match plugins::plan_install(&self.store, &path) {
                        Ok(plan) => self.plan = Some(plan),
                        Err(error) => self.message = Some(format!("Error: {}", error)),
                    }
                }
            }
            _ => {}
        }
        PluginStep::Continue
    }
}

/// Every directory under `root` that directly holds `plugin.json`.
fn find_plugin_dirs(root: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut stack = vec![(root.to_path_buf(), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        let mut is_plugin = false;
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let name = entry.file_name();
            if kind.is_dir() {
                if depth < SEARCH_MAX_DEPTH && !skip_search_dir(&name) {
                    stack.push((entry.path(), depth + 1));
                }
            } else if kind.is_file()
                && name
                    .to_str()
                    .is_some_and(|name| name == plugins::MANIFEST_FILE)
            {
                is_plugin = true;
            }
        }
        if is_plugin {
            found.push(dir);
        }
    }
    found.sort();
    found
}

fn draw_plugin(frame: &mut Frame, browser: &mut PluginBrowser) {
    let [header, body_area, footer] = Layout::vertical([
        Constraint::Length(3),
        Constraint::Min(3),
        Constraint::Length(4),
    ])
    .areas(frame.area());

    let matches = filter_projects(&browser.found, &browser.query);
    let title = format!(" install plugin · {} found ", matches.len());
    let query_line = Line::from(vec![
        Span::styled("Search: ", Style::new().add_modifier(Modifier::BOLD)),
        Span::raw(browser.query.clone()),
        Span::styled("█", Style::new().fg(Color::Cyan)),
    ]);
    frame.render_widget(
        Paragraph::new(query_line).block(Block::bordered().title(title)),
        header,
    );

    if let Some(plan) = &browser.plan {
        frame.render_widget(
            Paragraph::new(plugins::describe_install(plan))
                .block(Block::bordered().title(" install plan ")),
            body_area,
        );
        frame.render_widget(
            Paragraph::new("y install   n / Esc back").block(Block::bordered()),
            footer,
        );
        return;
    }

    let items: Vec<ListItem> = if matches.is_empty() {
        vec![ListItem::new(Line::from(Span::styled(
            "no plugin directories found (a plugin.json marks one)",
            Style::new().add_modifier(Modifier::DIM),
        )))]
    } else {
        matches
            .iter()
            .map(|p| ListItem::new(Line::from(display_path(p, &browser.home))))
            .collect()
    };
    let list = List::new(items)
        .block(Block::bordered().title(" plugins "))
        .highlight_style(
            Style::new()
                .fg(Color::Yellow)
                .add_modifier(Modifier::REVERSED),
        )
        .highlight_symbol("> ");
    frame.render_stateful_widget(list, body_area, &mut browser.state);

    let footer_text = browser
        .message
        .clone()
        .unwrap_or_else(|| "type to filter   ↑/↓ move   Enter review   Esc back".to_string());
    frame.render_widget(Paragraph::new(footer_text).block(Block::bordered()), footer);
}

// ---------------------------------------------------------------------------
// Global language-environment manager
// ---------------------------------------------------------------------------

enum ClearTarget {
    Language(String),
    All,
}

struct EnvironmentManager {
    store: EnvironmentStore,
    environments: Vec<LanguageEnvironment>,
    state: ListState,
    confirmation: Option<ClearTarget>,
    message: Option<String>,
}

impl EnvironmentManager {
    fn new() -> Self {
        let store = EnvironmentStore::from_env();
        let environments = store.environments();
        let mut state = ListState::default();
        if !environments.is_empty() {
            state.select(Some(0));
        }
        Self {
            store,
            environments,
            state,
            confirmation: None,
            message: None,
        }
    }

    fn refresh(&mut self) {
        self.environments = self.store.environments();
        let selected = self.state.selected().unwrap_or(0);
        if self.environments.is_empty() {
            self.state.select(None);
        } else {
            self.state.select(Some(selected.min(self.environments.len() - 1)));
        }
    }

    fn clear(&mut self, target: ClearTarget) {
        let result = match target {
            ClearTarget::Language(language) => self
                .store
                .clear_language(&language)
                .map(|_| format!("Removed environment: {}", language)),
            ClearTarget::All => self
                .store
                .clear_all()
                .map(|_| "Removed all language environments".to_string()),
        };
        self.message = match result {
            Ok(message) => Some(message),
            Err(error) => Some(format!("Error: {}", error)),
        };
        self.refresh();
    }
}

pub fn run_environment_manager() -> io::Result<()> {
    let mut terminal = ratatui::init();
    let result = environment_loop(&mut terminal);
    ratatui::restore();
    result
}

fn environment_loop(terminal: &mut DefaultTerminal) -> io::Result<()> {
    let mut manager = EnvironmentManager::new();
    loop {
        terminal.draw(|frame| draw_environments(frame, &mut manager))?;
        let Event::Key(key) = event::read()? else {
            continue;
        };
        if key.kind != KeyEventKind::Press {
            continue;
        }

        if let Some(target) = manager.confirmation.take() {
            match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') => manager.clear(target),
                KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Char('q') | KeyCode::Esc => {
                    manager.message = Some("Clear cancelled".to_string());
                }
                _ => manager.confirmation = Some(target),
            }
            continue;
        }

        let selected = manager.state.selected().unwrap_or(0);
        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => return Ok(()),
            KeyCode::Char('r') | KeyCode::Char('R') => {
                manager.message = Some("Environment list refreshed".to_string());
                manager.refresh();
            }
            KeyCode::Char('a') | KeyCode::Char('A') => {
                manager.confirmation = Some(ClearTarget::All);
            }
            KeyCode::Char('d') | KeyCode::Char('D') | KeyCode::Delete => {
                if let Some(environment) = manager.environments.get(selected) {
                    manager.confirmation = Some(ClearTarget::Language(environment.name.clone()));
                }
            }
            KeyCode::Up | KeyCode::Char('k') => {
                manager
                    .state
                    .select(Some(selected.saturating_sub(1)));
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if manager.environments.is_empty() {
                    manager.state.select(None);
                } else {
                    manager.state.select(Some(
                        (selected + 1).min(manager.environments.len().saturating_sub(1)),
                    ));
                }
            }
            _ => {}
        }
    }
}

fn draw_environments(frame: &mut Frame, manager: &mut EnvironmentManager) {
    let [header, list_area, footer] = Layout::vertical([
        Constraint::Length(3),
        Constraint::Min(3),
        Constraint::Length(3),
    ])
    .areas(frame.area());

    let title = Line::from(vec![
        Span::styled(" Global environments ", Style::new().add_modifier(Modifier::BOLD)),
        Span::styled(
            manager.store.root().display().to_string(),
            Style::new().fg(Color::Cyan),
        ),
    ]);
    frame.render_widget(Paragraph::new(title).block(Block::bordered().title(" rho env ")), header);

    let items: Vec<ListItem> = if manager.environments.is_empty() {
        vec![ListItem::new(Line::from(Span::styled(
            "No language environments installed",
            Style::new().add_modifier(Modifier::DIM),
        )))]
    } else {
        manager
            .environments
            .iter()
            .map(|environment| {
                let libraries = if environment.libraries.is_empty() {
                    "no recorded libraries".to_string()
                } else {
                    environment.libraries.join(", ")
                };
                ListItem::new(Line::from(vec![
                    Span::styled(
                        format!("{:<16}", environment.name),
                        Style::new().add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        format!("{:>10}  ", format_environment_size(environment.size)),
                        Style::new().fg(Color::Yellow),
                    ),
                    Span::raw(libraries),
                ]))
            })
            .collect()
    };
    let list = List::new(items)
        .block(Block::bordered().title(" environments "))
        .highlight_style(
            Style::new()
                .fg(Color::Yellow)
                .add_modifier(Modifier::REVERSED),
        )
        .highlight_symbol("> ");
    frame.render_stateful_widget(list, list_area, &mut manager.state);

    let footer_text = if let Some(target) = &manager.confirmation {
        let question = match target {
            ClearTarget::Language(language) => format!("Clear environment '{}'?", language),
            ClearTarget::All => "Clear ALL language environments?".to_string(),
        };
        Line::from(vec![
            Span::styled(question, Style::new().fg(Color::Red).add_modifier(Modifier::BOLD)),
            Span::raw("  y confirm · n/q cancel"),
        ])
    } else if let Some(message) = &manager.message {
        Line::from(Span::raw(message.clone()))
    } else {
        Line::from("↑/↓ move   d clear selected   a clear all   r refresh   q quit")
    };
    frame.render_widget(Paragraph::new(footer_text).block(Block::bordered()), footer);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plugin_search_finds_only_manifest_directories() {
        let root = std::env::temp_dir().join(format!(
            "press_ui_plugin_search_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(root.join("a")).unwrap();
        fs::write(root.join("a").join(plugins::MANIFEST_FILE), "{}").unwrap();
        fs::create_dir_all(root.join("b")).unwrap();
        fs::write(root.join("b/main.pressl"), "1\n").unwrap();
        fs::create_dir_all(root.join("c/nested")).unwrap();
        fs::write(root.join("c/nested").join(plugins::MANIFEST_FILE), "{}").unwrap();

        let found = find_plugin_dirs(&root);
        assert_eq!(found, vec![root.join("a"), root.join("c/nested")]);

        fs::remove_dir_all(root).expect("remove test root");
    }
}

fn format_environment_size(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = KIB * 1024;
    const GIB: u64 = MIB * 1024;
    if bytes >= GIB {
        format!("{:.1} GiB", bytes as f64 / GIB as f64)
    } else if bytes >= MIB {
        format!("{:.1} MiB", bytes as f64 / MIB as f64)
    } else if bytes >= KIB {
        format!("{:.1} KiB", bytes as f64 / KIB as f64)
    } else {
        format!("{} B", bytes)
    }
}

fn draw(frame: &mut Frame, menu: &mut Menu) {
    if let Some(search) = menu.search.as_mut() {
        draw_search(frame, search);
    } else if let Some(plugin) = menu.plugin.as_mut() {
        draw_plugin(frame, plugin);
    } else {
        draw_menu(
            frame,
            &mut menu.commands,
            &menu.project,
            &menu.home,
            menu.input.as_deref(),
        );
    }
}

fn draw_status(frame: &mut Frame, text: &str) {
    frame.render_widget(
        Paragraph::new(text).block(Block::bordered().title(" rho ")),
        frame.area(),
    );
}

fn draw_menu(
    frame: &mut Frame,
    state: &mut ListState,
    project: &Path,
    home: &Path,
    input: Option<&str>,
) {
    let [header, list_area, footer] = Layout::vertical([
        Constraint::Length(3),
        Constraint::Min(3),
        Constraint::Length(3),
    ])
    .areas(frame.area());

    let header_line = Line::from(vec![
        Span::raw("Project: "),
        Span::styled(
            display_path(project, home),
            Style::new().add_modifier(Modifier::BOLD),
        ),
    ]);
    frame.render_widget(
        Paragraph::new(header_line).block(Block::bordered().title(" rho ")),
        header,
    );

    let items: Vec<ListItem> = COMMANDS
        .iter()
        .map(|c| {
            let mut spans = vec![Span::styled(
                format!("{:<9}", c.name),
                Style::new().add_modifier(Modifier::BOLD),
            )];
            spans.push(Span::styled(
                format!("{:<12}", c.arg.unwrap_or_default()),
                Style::new().fg(Color::Cyan),
            ));
            spans.push(Span::styled(
                c.description,
                Style::new().add_modifier(Modifier::DIM),
            ));
            ListItem::new(Line::from(spans))
        })
        .collect();
    let list = List::new(items)
        .block(Block::bordered().title(" commands "))
        .highlight_style(
            Style::new()
                .fg(Color::Yellow)
                .add_modifier(Modifier::REVERSED),
        )
        .highlight_symbol("> ");
    frame.render_stateful_widget(list, list_area, state);

    let selected = &COMMANDS[state.selected().unwrap_or(0)];
    let footer_line = match input {
        Some(text) => Line::from(vec![
            Span::styled(
                format!("rho {} ", selected.name),
                Style::new().add_modifier(Modifier::BOLD),
            ),
            Span::raw(text.to_string()),
            Span::styled("█", Style::new().fg(Color::Cyan)),
        ]),
        None => Line::from("↑/↓ move   Enter run   / find project   q quit"),
    };
    let footer_title = if input.is_some() {
        " Enter run · Esc cancel "
    } else {
        ""
    };
    frame.render_widget(
        Paragraph::new(footer_line).block(Block::bordered().title(footer_title)),
        footer,
    );
}

fn draw_search(frame: &mut Frame, search: &mut ProjectSearch) {
    let [header, list_area, footer] = Layout::vertical([
        Constraint::Length(3),
        Constraint::Min(3),
        Constraint::Length(3),
    ])
    .areas(frame.area());

    let matches = filter_projects(&search.found, &search.query);
    let title = format!(" find {} · {} found ", search.labels.noun, matches.len());
    let query_line = Line::from(vec![
        Span::styled("Search: ", Style::new().add_modifier(Modifier::BOLD)),
        Span::raw(search.query.clone()),
        Span::styled("█", Style::new().fg(Color::Cyan)),
    ]);
    frame.render_widget(
        Paragraph::new(query_line).block(Block::bordered().title(title)),
        header,
    );

    let items: Vec<ListItem> = if matches.is_empty() {
        vec![ListItem::new(Line::from(Span::styled(
            format!("no {}s match ({})", search.labels.noun, search.labels.marker),
            Style::new().add_modifier(Modifier::DIM),
        )))]
    } else {
        matches
            .iter()
            .map(|p| ListItem::new(Line::from(display_path(p, &search.home))))
            .collect()
    };
    let list = List::new(items)
        .block(Block::bordered().title(search.labels.heading))
        .highlight_style(
            Style::new()
                .fg(Color::Yellow)
                .add_modifier(Modifier::REVERSED),
        )
        .highlight_symbol("> ");
    frame.render_stateful_widget(list, list_area, &mut search.state);

    frame.render_widget(
        Paragraph::new("type to filter   ↑/↓ move   Enter choose   Esc back")
            .block(Block::bordered()),
        footer,
    );
}

// ---------------------------------------------------------------------------
// Plugin manager
// ---------------------------------------------------------------------------

/// Find a plugin on disk, review exactly what installing it runs, and install
/// it only after the user confirms. This is the only place plugins are
/// installed: the command line refuses to install.
pub fn run_plugin_manager() -> io::Result<()> {
    let mut terminal = ratatui::init();
    let result = plugin_loop(&mut terminal);
    ratatui::restore();
    result
}

enum PluginScreen {
    Search,
    /// A plugin chosen from the search, waiting for the user's decision.
    Review {
        source: PathBuf,
        plan: InstallPlan,
        scroll: u16,
    },
    /// The result of an install, or why a source cannot be reviewed.
    Outcome(String),
}

struct PluginManager {
    store: EnvironmentStore,
    home: PathBuf,
    project: PathBuf,
    search: ProjectSearch,
    screen: PluginScreen,
}

impl PluginManager {
    /// Review a plugin source. Only the manifest is read here; no plugin code runs.
    fn review(&self, source: &Path) -> PluginScreen {
        match plugins::plan_install(&self.store, source) {
            Ok(plan) => PluginScreen::Review {
                source: source.to_path_buf(),
                plan,
                scroll: 0,
            },
            Err(e) => PluginScreen::Outcome(format!(
                "Cannot install {}:\n{}",
                display_path(source, &self.home),
                e
            )),
        }
    }

    /// Build and install a reviewed plugin, returning the text to show.
    fn install(&self, source: &Path, plan: &InstallPlan) -> String {
        // `plan.replaces` was shown in the review, so confirming it replaces the old version.
        match plugins::install(&self.store, source, true, plan.replaces) {
            Ok(plugin) => {
                let mut text = format!(
                    "Installed {} {} into {}",
                    plugin.manifest.tag,
                    plugin.manifest.version,
                    display_path(&plugin.dir, &self.home)
                );
                if let Some(hint) = pin_hint(&plugin, &self.project) {
                    text.push('\n');
                    text.push_str(&hint);
                }
                text
            }
            Err(e) => format!("Install failed:\n{}", e),
        }
    }
}

fn plugin_loop(terminal: &mut DefaultTerminal) -> io::Result<()> {
    terminal.draw(|frame| draw_status(frame, "Searching for plugins..."))?;
    let home = home_dir();
    let mut manager = PluginManager {
        store: EnvironmentStore::from_env(),
        search: ProjectSearch::new(
            find_with_marker(&home, is_plugin_marker),
            home.clone(),
            PLUGINS,
        ),
        home,
        project: std::env::current_dir()?,
        screen: PluginScreen::Search,
    };

    loop {
        terminal.draw(|frame| draw_plugins(frame, &mut manager))?;
        let Event::Key(key) = event::read()? else {
            continue;
        };
        if key.kind != KeyEventKind::Press {
            continue;
        }

        let next = match std::mem::replace(&mut manager.screen, PluginScreen::Search) {
            PluginScreen::Search => match manager.search.key(key.code) {
                SearchStep::Continue => PluginScreen::Search,
                SearchStep::Cancel => return Ok(()),
                SearchStep::Pick(path) => manager.review(&path),
            },
            PluginScreen::Review {
                source,
                plan,
                scroll,
            } => match key.code {
                KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('N') => PluginScreen::Search,
                KeyCode::Up | KeyCode::Char('k') => PluginScreen::Review {
                    source,
                    plan,
                    scroll: scroll.saturating_sub(1),
                },
                KeyCode::Down | KeyCode::Char('j') => PluginScreen::Review {
                    source,
                    plan,
                    scroll: scroll.saturating_add(1),
                },
                KeyCode::Char('y') | KeyCode::Char('Y') => {
                    terminal.draw(|frame| {
                        draw_status(
                            frame,
                            &format!("Building and installing {}...", plan.manifest.tag),
                        )
                    })?;
                    PluginScreen::Outcome(manager.install(&source, &plan))
                }
                _ => PluginScreen::Review {
                    source,
                    plan,
                    scroll,
                },
            },
            // Any key dismisses the outcome and returns to the search.
            PluginScreen::Outcome(_) => PluginScreen::Search,
        };
        manager.screen = next;
    }
}

fn draw_plugins(frame: &mut Frame, manager: &mut PluginManager) {
    match &manager.screen {
        PluginScreen::Search => draw_search(frame, &mut manager.search),
        PluginScreen::Review { plan, scroll, .. } => draw_review(frame, plan, *scroll),
        PluginScreen::Outcome(text) => draw_outcome(frame, text),
    }
}

fn draw_review(frame: &mut Frame, plan: &InstallPlan, scroll: u16) {
    let [header, body, footer] = Layout::vertical([
        Constraint::Length(3),
        Constraint::Min(3),
        Constraint::Length(3),
    ])
    .areas(frame.area());

    let header_line = Line::from(vec![
        Span::raw("Plugin: "),
        Span::styled(
            format!("{} {}", plan.manifest.tag, plan.manifest.version),
            Style::new().add_modifier(Modifier::BOLD),
        ),
    ]);
    frame.render_widget(
        Paragraph::new(header_line).block(Block::bordered().title(" review plugin ")),
        header,
    );

    frame.render_widget(
        Paragraph::new(plugins::describe_install(plan))
            .wrap(Wrap { trim: false })
            .scroll((scroll, 0))
            .block(Block::bordered().title(" what installing runs ")),
        body,
    );

    let action = if plan.replaces { "y replace" } else { "y install" };
    frame.render_widget(
        Paragraph::new(format!("{}   ↑/↓ scroll   n/Esc back", action))
            .block(Block::bordered()),
        footer,
    );
}

fn draw_outcome(frame: &mut Frame, text: &str) {
    let [body, footer] =
        Layout::vertical([Constraint::Min(3), Constraint::Length(3)]).areas(frame.area());
    frame.render_widget(
        Paragraph::new(text)
            .wrap(Wrap { trim: false })
            .block(Block::bordered().title(" plugin ")),
        body,
    );
    frame.render_widget(
        Paragraph::new("press any key to continue").block(Block::bordered()),
        footer,
    );
}
