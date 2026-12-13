use super::*;

/// Read-only agent browser (`rho --agent agents browse`). Skeleton only: it
/// lists the detected agents and does not start or connect to any of them.
pub fn run_agent_browser(agents: &[AgentEntry]) -> io::Result<()> {
    let mut terminal = ratatui::init();
    let result = agent_browser_loop(&mut terminal, agents);
    ratatui::restore();
    result
}

pub(super) fn agent_browser_loop(terminal: &mut DefaultTerminal, agents: &[AgentEntry]) -> io::Result<()> {
    let mut list = ListState::default();
    if !agents.is_empty() {
        list.select(Some(0));
    }
    loop {
        terminal.draw(|frame| draw_agent_browser(frame, agents, &mut list))?;
        let Event::Key(key) = event::read()? else {
            continue;
        };
        if key.kind != KeyEventKind::Press {
            continue;
        }
        let last = agents.len().saturating_sub(1);
        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => return Ok(()),
            KeyCode::Down | KeyCode::Char('j') => {
                let next = list.selected().map_or(0, |i| (i + 1).min(last));
                list.select(Some(next));
            }
            KeyCode::Up | KeyCode::Char('k') => {
                let prev = list.selected().map_or(0, |i| i.saturating_sub(1));
                list.select(Some(prev));
            }
            _ => {}
        }
    }
}

pub(super) fn draw_agent_browser(frame: &mut Frame, agents: &[AgentEntry], list: &mut ListState) {
    let [body, help] =
        Layout::vertical([Constraint::Min(3), Constraint::Length(1)]).areas(frame.area());
    if agents.is_empty() {
        let message = Paragraph::new("No agents found on PATH or in their config directories.")
            .block(Block::bordered().title(" agents "));
        frame.render_widget(message, body);
    } else {
        let items: Vec<ListItem> = agents
            .iter()
            .map(|agent| {
                let exe = agent
                    .executable
                    .as_ref()
                    .map_or("-".to_string(), |p| p.display().to_string());
                let config = agent
                    .config_dir
                    .as_ref()
                    .map_or("-".to_string(), |p| p.display().to_string());
                ListItem::new(format!("{:<14} {}  [{}]", agent.name, exe, config))
            })
            .collect();
        let widget = List::new(items)
            .block(Block::bordered().title(" agents "))
            .highlight_style(Style::default().add_modifier(Modifier::REVERSED))
            .highlight_symbol("> ");
        frame.render_stateful_widget(widget, body, list);
    }
    frame.render_widget(
        Paragraph::new("↑/↓ move   q quit   (read-only)")
            .style(Style::default().fg(Color::DarkGray)),
        help,
    );
}
