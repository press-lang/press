use super::*;
// ---------------------------------------------------------------------------
// Diagnostics pager view (plan §8 headless + TUI).
//
// Shows one diagnostic at a time (`1/20 … 20/20`), navigable with `n`/`p`,
// with `Enter` jumping to `file:line` when a span exists and `q` quitting.
// Off-terminal / CI use renders plain text lines instead.
// ---------------------------------------------------------------------------

pub(super) struct PagerView {
    queue: DiagnosticQueue,
    index: usize,
}

impl PagerView {
    pub(super) fn new(queue: DiagnosticQueue) -> Self {
        PagerView { index: 0, queue }
    }

    pub(super) fn len(&self) -> usize {
        self.queue.len()
    }

    pub(super) fn current(&self) -> Option<&Diagnostic> {
        self.queue.items().get(self.index)
    }

    pub(super) fn next(&mut self) {
        if self.index + 1 < self.queue.len() {
            self.index += 1;
        }
    }

    pub(super) fn prev(&mut self) {
        self.index = self.index.saturating_sub(1);
    }

    pub(super) fn render(&self, frame: &mut Frame) {
        let [header, body, help] = Layout::vertical([
            Constraint::Length(3),
            Constraint::Min(5),
            Constraint::Length(1),
        ])
        .areas(frame.area());

        let total = self.len();
        let place = self.index + 1;
        let status = if total == 0 {
            "no diagnostics"
        } else {
            "diagnostics"
        };
        let title = Line::from(vec![
            Span::styled(
                " rho diagnostics ",
                Style::new().add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!(" {} ", status),
                Style::new().add_modifier(Modifier::DIM),
            ),
            Span::styled(
                format!(
                    " {}/{} ",
                    place.max(1),
                    total.saturating_sub(1).max(1).max(1)
                ),
                Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD),
            ),
        ]);
        frame.render_widget(Paragraph::new(title).block(Block::bordered()), header);

        if total == 0 {
            frame.render_widget(
                Paragraph::new("The build produced no diagnostics.")
                    .block(Block::bordered().title(" pager ")),
                body,
            );
        } else {
            let d = self.current().unwrap();
            let mut text = String::new();
            if let Some(stage) = &d.stage {
                text.push_str(&format!("stage: {stage}\n"));
            }
            if let Some(file) = &d.file {
                let loc = match d.line {
                    Some(line) => format!("{file}:{line}"),
                    None => file.clone(),
                };
                text.push_str(&format!("at: {loc}\n"));
            }
            text.push_str(&format!("\n{}", d.message));
            frame.render_widget(
                Paragraph::new(text).block(Block::bordered().title(" pager ")),
                body,
            );
        }

        let hint = if total == 0 {
            "q / Esc: quit".to_string()
        } else {
            format!(
                "n/j next   p/k prev   Enter jump to file:line   q/Esc quit   ({}/{})",
                place, total
            )
        };
        frame.render_widget(
            Paragraph::new(hint).style(Style::new().fg(Color::DarkGray)),
            help,
        );
    }
}

pub(super) fn run_pager(terminal: &mut DefaultTerminal, queue: DiagnosticQueue) -> io::Result<()> {
    let mut view = PagerView::new(queue);
    loop {
        terminal.draw(|frame| view.render(frame))?;
        let Event::Key(key) = event::read()? else {
            continue;
        };
        if key.kind != KeyEventKind::Press {
            continue;
        }
        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => return Ok(()),
            KeyCode::Char('n') | KeyCode::Char('j') => view.next(),
            KeyCode::Char('p') | KeyCode::Char('k') => view.prev(),
            KeyCode::Enter => {
                if let Some(d) = view.current() {
                    match (&d.file, d.line) {
                        (Some(file), Some(line)) => {
                            let _ = view; // jump target: file:line recorded below
                            return show_jump(terminal, file, line);
                        }
                        (Some(file), None) => {
                            return show_jump(terminal, file, 0);
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
}

/// Show a single "jump to" screen when `Enter` is pressed on a diagnostic with
/// a source location, then return to the pager.
pub(super) fn show_jump(terminal: &mut DefaultTerminal, file: &str, line: u32) -> io::Result<()> {
    terminal.draw(|frame| {
        let [body, help] =
            Layout::vertical([Constraint::Min(5), Constraint::Length(1)]).areas(frame.area());
        let msg = if line == 0 {
            format!("open {file}")
        } else {
            format!("open {file}:{line}")
        };
        frame.render_widget(
            Paragraph::new(msg).block(Block::bordered().title(" jump ")),
            body,
        );
        frame.render_widget(
            Paragraph::new("press any key to return to the pager")
                .style(Style::new().fg(Color::DarkGray)),
            help,
        );
    })?;
    let Event::Key(_) = event::read()? else {
        return Ok(());
    };
    Ok(())
}

/// Run the diagnostics pager interactively. Returns `Ok(())` when the user
/// quits. Used after a build finishes and the queue is non-empty.
pub fn run_diagnostics_pager(queue: DiagnosticQueue) -> io::Result<()> {
    if queue.is_empty() {
        return Ok(());
    }
    let mut terminal = ratatui::init();
    let result = run_pager(&mut terminal, queue);
    ratatui::restore();
    result
}

/// Print the queue as plain text, one line per diagnostic (CI contract).
pub fn print_diagnostics(queue: &DiagnosticQueue) {
    for line in queue.render_text() {
        println!("{line}");
    }
}

