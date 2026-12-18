use super::*;
use crate::rho_dictionary::AgentOption;

/// What the prompt screen returns: the typed request and the chosen agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptRequest {
    pub prompt: String,
    pub agent_id: String,
}

/// Open the prompt screen (`rho code` in a terminal). The user types a prompt
/// and sees the Press dictionary the agent will read. Enter returns the
/// request; Esc returns `None`. The terminal is restored before returning.
pub fn run_agent_prompt(
    project: &Path,
    dictionary: &str,
    agents: &[AgentOption],
) -> io::Result<Option<PromptRequest>> {
    let mut terminal = ratatui::init();
    let result = prompt_loop(&mut terminal, project, dictionary, agents);
    ratatui::restore();
    result
}

pub(super) struct PromptState {
    input: String,
    dictionary_scroll: u16,
    agent_index: usize,
    error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PromptStep {
    Continue,
    Submit,
    Cancel,
}

pub(super) fn handle_key(state: &mut PromptState, agent_count: usize, code: KeyCode) -> PromptStep {
    match code {
        KeyCode::Esc => PromptStep::Cancel,
        KeyCode::Enter => {
            if state.input.trim().is_empty() {
                state.error = Some("Type a prompt first.".to_string());
                PromptStep::Continue
            } else {
                PromptStep::Submit
            }
        }
        KeyCode::Backspace => {
            state.input.pop();
            state.error = None;
            PromptStep::Continue
        }
        KeyCode::Char(c) => {
            state.input.push(c);
            state.error = None;
            PromptStep::Continue
        }
        KeyCode::Tab if agent_count > 0 => {
            state.agent_index = (state.agent_index + 1) % agent_count;
            PromptStep::Continue
        }
        KeyCode::BackTab if agent_count > 0 => {
            state.agent_index = (state.agent_index + agent_count - 1) % agent_count;
            PromptStep::Continue
        }
        KeyCode::Down => {
            state.dictionary_scroll = state.dictionary_scroll.saturating_add(1);
            PromptStep::Continue
        }
        KeyCode::Up => {
            state.dictionary_scroll = state.dictionary_scroll.saturating_sub(1);
            PromptStep::Continue
        }
        KeyCode::PageDown => {
            state.dictionary_scroll = state.dictionary_scroll.saturating_add(10);
            PromptStep::Continue
        }
        KeyCode::PageUp => {
            state.dictionary_scroll = state.dictionary_scroll.saturating_sub(10);
            PromptStep::Continue
        }
        _ => PromptStep::Continue,
    }
}

pub(super) fn prompt_loop(
    terminal: &mut DefaultTerminal,
    project: &Path,
    dictionary: &str,
    agents: &[AgentOption],
) -> io::Result<Option<PromptRequest>> {
    let mut state = PromptState {
        input: String::new(),
        dictionary_scroll: 0,
        agent_index: 0,
        error: None,
    };
    loop {
        terminal.draw(|frame| draw_prompt(frame, project, dictionary, agents, &state))?;
        let Event::Key(key) = event::read()? else {
            continue;
        };
        if key.kind != KeyEventKind::Press {
            continue;
        }
        match handle_key(&mut state, agents.len(), key.code) {
            PromptStep::Continue => {}
            PromptStep::Cancel => return Ok(None),
            PromptStep::Submit => {
                let agent = &agents[state.agent_index.min(agents.len() - 1)];
                return Ok(Some(PromptRequest {
                    prompt: state.input.trim().to_string(),
                    agent_id: agent.id.clone(),
                }));
            }
        }
    }
}

pub(super) fn draw_prompt(
    frame: &mut Frame,
    project: &Path,
    dictionary: &str,
    agents: &[AgentOption],
    state: &PromptState,
) {
    let [header, body, footer] = Layout::vertical([
        Constraint::Length(3),
        Constraint::Min(4),
        Constraint::Length(3),
    ])
    .areas(frame.area());

    let header_line = Line::from(vec![
        Span::raw("Project: "),
        Span::styled(
            project.display().to_string(),
            Style::new().add_modifier(Modifier::BOLD),
        ),
    ]);
    frame.render_widget(
        Paragraph::new(header_line).block(Block::bordered().title(" rho code ")),
        header,
    );

    let [prompt_area, dictionary_area] =
        Layout::horizontal([Constraint::Percentage(50), Constraint::Percentage(50)])
            .areas(body);

    let prompt_text = Line::from(vec![
        Span::raw(state.input.clone()),
        Span::styled("█", Style::new().fg(Color::Cyan)),
    ]);
    frame.render_widget(
        Paragraph::new(prompt_text)
            .wrap(Wrap { trim: false })
            .block(Block::bordered().title(" prompt ")),
        prompt_area,
    );

    let dictionary_title = format!(" press dictionary ({} lines) ", dictionary.lines().count());
    frame.render_widget(
        Paragraph::new(dictionary)
            .wrap(Wrap { trim: false })
            .scroll((state.dictionary_scroll, 0))
            .block(Block::bordered().title(dictionary_title)),
        dictionary_area,
    );

    let footer_line = if let Some(error) = &state.error {
        Line::from(Span::styled(
            error.clone(),
            Style::new().fg(Color::Red).add_modifier(Modifier::BOLD),
        ))
    } else {
        let agent = agents
            .get(state.agent_index)
            .map(|a| format!("{} (Tab to change)", a.name))
            .unwrap_or_else(|| "none found".to_string());
        Line::from(vec![
            Span::raw("agent: "),
            Span::styled(agent, Style::new().fg(Color::Cyan)),
            Span::raw("   ↑/↓ scroll dictionary   Enter send   Esc cancel"),
        ])
    };
    frame.render_widget(
        Paragraph::new(footer_line).block(Block::bordered()),
        footer,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> PromptState {
        PromptState {
            input: String::new(),
            dictionary_scroll: 0,
            agent_index: 0,
            error: None,
        }
    }

    #[test]
    fn typing_and_backspace_edit_the_prompt() {
        let mut s = state();
        handle_key(&mut s, 1, KeyCode::Char('h'));
        handle_key(&mut s, 1, KeyCode::Char('i'));
        handle_key(&mut s, 1, KeyCode::Backspace);
        assert_eq!(s.input, "h");
        assert_eq!(handle_key(&mut s, 1, KeyCode::Enter), PromptStep::Submit);
    }

    #[test]
    fn empty_prompt_does_not_submit() {
        let mut s = state();
        handle_key(&mut s, 1, KeyCode::Char(' '));
        assert_eq!(handle_key(&mut s, 1, KeyCode::Enter), PromptStep::Continue);
        assert!(s.error.as_deref().unwrap().contains("prompt"));
        handle_key(&mut s, 1, KeyCode::Char('x'));
        assert!(s.error.is_none());
    }

    #[test]
    fn tab_cycles_agents_and_esc_cancels() {
        let mut s = state();
        handle_key(&mut s, 2, KeyCode::Tab);
        assert_eq!(s.agent_index, 1);
        handle_key(&mut s, 2, KeyCode::Tab);
        assert_eq!(s.agent_index, 0);
        handle_key(&mut s, 2, KeyCode::BackTab);
        assert_eq!(s.agent_index, 1);
        assert_eq!(handle_key(&mut s, 2, KeyCode::Esc), PromptStep::Cancel);
    }

    #[test]
    fn arrows_scroll_the_dictionary() {
        let mut s = state();
        handle_key(&mut s, 1, KeyCode::Down);
        handle_key(&mut s, 1, KeyCode::Down);
        assert_eq!(s.dictionary_scroll, 2);
        handle_key(&mut s, 1, KeyCode::Up);
        assert_eq!(s.dictionary_scroll, 1);
        handle_key(&mut s, 1, KeyCode::PageDown);
        assert_eq!(s.dictionary_scroll, 11);
        handle_key(&mut s, 1, KeyCode::PageUp);
        assert_eq!(s.dictionary_scroll, 1);
    }
}
