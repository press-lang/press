use super::*;
// ---------------------------------------------------------------------------
// Global language-environment manager
// ---------------------------------------------------------------------------

pub(super) enum ClearTarget {
    Language(String),
    All,
}

pub(super) struct EnvironmentManager {
    store: EnvironmentStore,
    environments: Vec<LanguageEnvironment>,
    state: ListState,
    confirmation: Option<ClearTarget>,
    message: Option<String>,
}

impl EnvironmentManager {
    pub(super) fn new() -> Self {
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

    pub(super) fn refresh(&mut self) {
        self.environments = self.store.environments();
        let selected = self.state.selected().unwrap_or(0);
        if self.environments.is_empty() {
            self.state.select(None);
        } else {
            self.state
                .select(Some(selected.min(self.environments.len() - 1)));
        }
    }

    pub(super) fn clear(&mut self, target: ClearTarget) {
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

pub(super) fn environment_loop(terminal: &mut DefaultTerminal) -> io::Result<()> {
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
                manager.state.select(Some(selected.saturating_sub(1)));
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

pub(super) fn draw_environments(frame: &mut Frame, manager: &mut EnvironmentManager) {
    let [header, list_area, footer] = Layout::vertical([
        Constraint::Length(3),
        Constraint::Min(3),
        Constraint::Length(3),
    ])
    .areas(frame.area());

    let title = Line::from(vec![
        Span::styled(
            " Global environments ",
            Style::new().add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            manager.store.root().display().to_string(),
            Style::new().fg(Color::Cyan),
        ),
    ]);
    frame.render_widget(
        Paragraph::new(title).block(Block::bordered().title(" rho manage env ")),
        header,
    );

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
            Span::styled(
                question,
                Style::new().fg(Color::Red).add_modifier(Modifier::BOLD),
            ),
            Span::raw("  y confirm · n/q cancel"),
        ])
    } else if let Some(message) = &manager.message {
        Line::from(Span::raw(message.clone()))
    } else {
        Line::from("↑/↓ move   d clear selected   a clear all   r refresh   q quit")
    };
    frame.render_widget(Paragraph::new(footer_text).block(Block::bordered()), footer);
}

pub(super) fn format_environment_size(bytes: u64) -> String {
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
