use super::*;
use std::io::{IsTerminal, Write};
pub(super) const LOG_CAPACITY: usize = 2000;
pub(super) const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// One update from the build pipeline to whoever is watching it.
pub enum Update {
    Start(String),
    Log(String),
    Done {
        label: String,
        error: Option<String>,
    },
    /// The build pipeline needs the user's permission to install something.
    /// The viewer shows a y/n box and sends the answer back.
    Confirm {
        prompt: String,
        reply: Sender<bool>,
    },
    Finish(Result<PathBuf, String>),
}

/// Sending half handed to the build pipeline.
#[derive(Clone)]
pub struct Progress {
    tx: Sender<Update>,
    /// Label of the first step that failed, for structured error reports.
    failed: Arc<Mutex<Option<String>>>,
    /// Per-stage durations in milliseconds, in completion order (§21.4).
    timings: Arc<Mutex<Vec<(String, u128)>>>,
    /// Ordered diagnostic queue collected during the build (§8). Shared with
    /// the build thread so codegen/shim errors are recorded as they occur.
    diagnostics: Arc<Mutex<DiagnosticQueue>>,
    /// When true, each finished step writes one JSON line to stderr.
    emit_timings: bool,
}

impl Progress {
    pub fn new() -> (Progress, Receiver<Update>) {
        let (tx, rx) = channel();
        (
            Progress {
                tx,
                failed: Arc::new(Mutex::new(None)),
                timings: Arc::new(Mutex::new(Vec::new())),
                diagnostics: Arc::new(Mutex::new(DiagnosticQueue::new())),
                emit_timings: false,
            },
            rx,
        )
    }

    /// Enable `rho build --timings=json` output (§21.4 first slice).
    /// When on, every finished `step` writes one JSON line to stderr.
    /// Clones made after this call inherit the flag and share the records.
    pub fn set_timings(&mut self, enabled: bool) {
        self.emit_timings = enabled;
    }

    /// Recorded stage durations in completion order. Test helper only.
    #[cfg(test)]
    pub fn timings(&self) -> Vec<(String, u128)> {
        self.timings
            .lock()
            .ok()
            .map(|v| v.clone())
            .unwrap_or_default()
    }

    /// Push one diagnostic into the shared queue, e.g. a codegen or shim error
    /// encountered while building. Exact duplicates are dropped (§8).
    pub fn diagnostic(&self, d: Diagnostic) {
        if let Ok(mut q) = self.diagnostics.lock() {
            q.push(d);
        }
    }

    /// A snapshot of everything recorded so far, in pipeline order.
    pub fn diagnostics(&self) -> DiagnosticQueue {
        self.diagnostics
            .lock()
            .ok()
            .map(|q| q.clone())
            .unwrap_or_default()
    }

    /// The step that failed first, if any.
    pub fn failed_stage(&self) -> Option<String> {
        self.failed.lock().ok().and_then(|stage| stage.clone())
    }

    pub(super) fn send(&self, update: Update) {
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
        let started = Instant::now();
        let result = f();
        let duration_ms = started.elapsed().as_millis();
        if let Ok(mut records) = self.timings.lock() {
            records.push((label.clone(), duration_ms));
        }
        if self.emit_timings {
            eprintln!("{}", timing_line(&label, duration_ms));
        }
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

    /// Ask the user to allow an install. Returns `None` when stdin is not a
    /// terminal. In the build TUI the box is drawn by the viewer, so the
    /// prompt works while the terminal is in raw mode; otherwise the plain
    /// update printer asks on stdin.
    pub fn confirm(&self, prompt: &str) -> Option<bool> {
        if !std::io::stdin().is_terminal() {
            return None;
        }
        let (reply, answer) = channel();
        self.send(Update::Confirm {
            prompt: prompt.to_string(),
            reply,
        });
        answer.recv().ok()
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

    pub(super) fn pump(&self, reader: impl Read) {
        for line in BufReader::new(reader).lines().map_while(Result::ok) {
            self.log(line);
        }
    }
}

/// One `--timings=json` line (§21.4 first slice): the same stage names the
/// progress view already uses, with a millisecond duration. The shape matches
/// the existing JSON build errors (`command`, `stage`) so scripts can join
/// the two streams.
pub fn timing_line(stage: &str, duration_ms: u128) -> String {
    format!(
        "{{\"ok\":true,\"command\":\"build\",\"stage\":{},\"duration_ms\":{}}}",
        json_quote(stage),
        duration_ms
    )
}

pub(super) fn json_quote(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Ordered diagnostic queue (§8 first slice, headless part).
/// The TUI pager view is not built yet. This collects one entry per
/// diagnostic in pipeline order, drops exact duplicates, and renders
/// one plain-text line each for off-terminal and CI use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostic {
    pub stage: Option<String>,
    pub message: String,
    pub file: Option<String>,
    pub line: Option<u32>,
}

#[derive(Debug, Default, Clone)]
pub struct DiagnosticQueue {
    items: Vec<Diagnostic>,
}

impl DiagnosticQueue {
    pub fn new() -> Self {
        DiagnosticQueue { items: Vec::new() }
    }

    /// Add one diagnostic. An exact duplicate of an entry already
    /// in the queue is ignored so a repeated shim message does not
    /// fill the pager with copies.
    pub fn push(&mut self, entry: Diagnostic) {
        if !self.items.contains(&entry) {
            self.items.push(entry);
        }
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Borrow the underlying slice so a pager can index into it.
    pub fn items(&self) -> &[Diagnostic] {
        &self.items
    }

    /// One line per diagnostic, in queue order. The shape keeps the
    /// `stage` name so scripts can join this with `--timings=json`.
    pub fn render_text(&self) -> Vec<String> {
        self.items
            .iter()
            .enumerate()
            .map(|(index, item)| {
                let total = self.items.len();
                let place = match (&item.file, item.line) {
                    (Some(file), Some(line)) => format!("{}:{}", file, line),
                    (Some(file), None) => file.clone(),
                    _ => String::new(),
                };
                let stage = item.stage.as_deref().unwrap_or("build");
                if place.is_empty() {
                    format!("[{}/{}] [{}] {}", index + 1, total, stage, item.message)
                } else {
                    format!(
                        "[{}/{}] [{}] {}: {}",
                        index + 1,
                        total,
                        stage,
                        place,
                        item.message
                    )
                }
            })
            .collect()
    }
}

/// Strip ANSI escapes and control characters so child output can't disturb the screen.
pub(super) fn sanitize(line: &str) -> String {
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
        match update {
            Update::Confirm { reply, .. } => {
                // Machine-readable builds cannot ask; decline so the build
                // reports the exact install command instead of waiting.
                let _ = reply.send(false);
            }
            Update::Finish(outcome) => return outcome,
            _ => {}
        }
    }
    Err("build thread stopped unexpectedly".to_string())
}

pub(super) fn print_updates(rx: Receiver<Update>) -> Result<PathBuf, String> {
    for update in rx {
        match update {
            Update::Start(label) => println!("==> {}", label),
            Update::Log(line) => println!("    {}", line),
            Update::Done {
                label,
                error: Some(e),
            } => eprintln!("==> {} failed: {}", label, e),
            Update::Done { .. } => {}
            Update::Confirm { prompt, reply } => {
                let yes = if std::io::stdin().is_terminal() {
                    println!("{prompt} [Y/n] ");
                    let _ = std::io::stdout().flush();
                    let mut answer = String::new();
                    let _ = std::io::stdin().read_line(&mut answer);
                    let answer = answer.trim().to_ascii_lowercase();
                    answer.is_empty() || answer == "y" || answer == "yes"
                } else {
                    false
                };
                let _ = reply.send(yes);
            }
            Update::Finish(result) => return result,
        }
    }
    Err("build thread stopped unexpectedly".to_string())
}

// ---------------------------------------------------------------------------
// Build progress view
// ---------------------------------------------------------------------------

pub(super) struct Step {
    label: String,
    started: Instant,
    ended: Option<Instant>,
    error: Option<String>,
}

pub(super) struct BuildView {
    project: String,
    steps: Vec<Step>,
    log: VecDeque<String>,
    result: Option<Result<PathBuf, String>>,
    frame: usize,
    /// Open permission question waiting for y/n.
    confirm: Option<(String, Sender<bool>)>,
}

impl BuildView {
    pub(super) fn new(project: &Path) -> Self {
        BuildView {
            project: project.display().to_string(),
            steps: Vec::new(),
            log: VecDeque::new(),
            result: None,
            frame: 0,
            confirm: None,
        }
    }

    pub(super) fn push_log(&mut self, line: String) {
        if self.log.len() == LOG_CAPACITY {
            self.log.pop_front();
        }
        self.log.push_back(line);
    }

    pub(super) fn apply(&mut self, update: Update) {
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
            Update::Confirm { prompt, reply } => self.confirm = Some((prompt, reply)),
            Update::Finish(result) => self.result = Some(result),
        }
    }

    pub(super) fn render(&self, frame: &mut Frame) {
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
            Span::styled(status, Style::new().fg(color).add_modifier(Modifier::BOLD)),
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

        let hint = if self.confirm.is_some() {
            "y allow   n deny"
        } else if self.result.is_some() {
            "closing"
        } else {
            "q / Esc / Ctrl+C: cancel"
        };
        frame.render_widget(
            Paragraph::new(hint).style(Style::new().add_modifier(Modifier::DIM)),
            footer,
        );

        if let Some((prompt, _)) = &self.confirm {
            draw_confirm_modal(frame, prompt);
        }
    }

    pub(super) fn step_item(&self, step: &Step) -> ListItem<'static> {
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

pub(super) fn build_view(rx: Receiver<Update>, project: &Path) -> io::Result<Option<Result<PathBuf, String>>> {
    let mut terminal = ratatui::init();
    let outcome = build_loop(&mut terminal, rx, project);
    ratatui::restore();
    outcome
}

pub(super) fn build_loop(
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
        if view.result.is_some() {
            return Ok(view.result.take());
        }
        if view.confirm.is_some() {
            let (prompt, reply) = view.confirm.take().unwrap();
            match confirm_key(key.code) {
                Some(answer) => {
                    let _ = reply.send(answer);
                }
                // Unrelated key: keep the question open.
                None => view.confirm = Some((prompt, reply)),
            }
            continue;
        }
        let ctrl_c =
            key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl_c || matches!(key.code, KeyCode::Char('q') | KeyCode::Esc) {
            return Ok(None);
        }
    }
}

