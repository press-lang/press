use super::*;
// ---------------------------------------------------------------------------
// Plugin manager
// ---------------------------------------------------------------------------

/// Find a plugin on disk, review exactly what installing it runs, and install
/// it only after the user confirms. This is the only place plugins are
/// installed: the command line refuses to install.
/// The `manage` view, opened only from the no-argument menu: choose plugins
/// or language environments. The chosen manager then runs; Esc/q there
/// returns to the shell.
pub fn run_manage() -> io::Result<()> {
    let mut terminal = ratatui::init();
    let choice = manage_loop(&mut terminal);
    ratatui::restore();
    match choice? {
        Some("plugins") => run_plugin_manager(),
        Some("env") => run_environment_manager(),
        _ => Ok(()),
    }
}

pub(super) const MANAGE_CHOICES: [&str; 2] = ["Plugins", "Language environments"];

pub(super) fn manage_loop(terminal: &mut DefaultTerminal) -> io::Result<Option<&'static str>> {
    let mut state = ListState::default();
    state.select(Some(0));
    loop {
        terminal.draw(|frame| draw_manage(frame, &mut state))?;
        let Event::Key(key) = event::read()? else {
            continue;
        };
        if key.kind != KeyEventKind::Press {
            continue;
        }
        let sel = state.selected().unwrap_or(0);
        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => return Ok(None),
            KeyCode::Up | KeyCode::Char('k') => state.select(Some(sel.saturating_sub(1))),
            KeyCode::Down | KeyCode::Char('j') => {
                state.select(Some((sel + 1).min(MANAGE_CHOICES.len() - 1)))
            }
            KeyCode::Enter => return Ok(Some(if sel == 0 { "plugins" } else { "env" })),
            _ => {}
        }
    }
}

pub(super) fn draw_manage(frame: &mut Frame, state: &mut ListState) {
    let [header, list_area, footer] = Layout::vertical([
        Constraint::Length(3),
        Constraint::Min(3),
        Constraint::Length(3),
    ])
    .areas(frame.area());
    frame.render_widget(
        Paragraph::new("Plugins and language environments")
            .block(Block::bordered().title(" rho manage ")),
        header,
    );
    let items: Vec<ListItem> = MANAGE_CHOICES
        .iter()
        .map(|c| ListItem::new(Line::from(*c)))
        .collect();
    let list = List::new(items)
        .block(Block::bordered().title(" manage "))
        .highlight_style(
            Style::new()
                .fg(Color::Yellow)
                .add_modifier(Modifier::REVERSED),
        )
        .highlight_symbol("> ");
    frame.render_stateful_widget(list, list_area, state);
    frame.render_widget(
        Paragraph::new("↑/↓ move   Enter open   q quit").block(Block::bordered()),
        footer,
    );
}

