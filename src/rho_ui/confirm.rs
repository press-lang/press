use super::*;
use std::io::{IsTerminal, Write};

/// Ask the user to allow or deny an install. In a terminal this opens a
/// ratatui confirmation box (used by both `rho` and `rho build`); on a
/// terminal without a full screen it falls back to a plain `[Y/n]` line.
/// Returns `None` when there is no terminal to ask on.
pub fn confirm(prompt: &str) -> io::Result<Option<bool>> {
    if std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
        let mut terminal = ratatui::init();
        let result = confirm_loop(&mut terminal, prompt);
        ratatui::restore();
        return result.map(Some);
    }
    if std::io::stdin().is_terminal() {
        print!("{prompt} [Y/n] ");
        std::io::stdout().flush()?;
        let mut answer = String::new();
        std::io::stdin().read_line(&mut answer)?;
        let answer = answer.trim().to_ascii_lowercase();
        return Ok(Some(answer.is_empty() || answer == "y" || answer == "yes"));
    }
    Ok(None)
}

pub(super) fn confirm_loop(terminal: &mut DefaultTerminal, prompt: &str) -> io::Result<bool> {
    loop {
        terminal.draw(|frame| draw_confirm(frame, prompt))?;
        let Event::Key(key) = event::read()? else {
            continue;
        };
        if key.kind != KeyEventKind::Press {
            continue;
        }
        match confirm_key(key.code) {
            Some(answer) => return Ok(answer),
            None => {}
        }
    }
}

/// Map one key press in the confirmation box to an answer.
pub(super) fn confirm_key(code: KeyCode) -> Option<bool> {
    match code {
        KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => Some(true),
        KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc | KeyCode::Char('q') => Some(false),
        _ => None,
    }
}

pub(super) fn draw_confirm(frame: &mut Frame, prompt: &str) {
    let area = frame.area();
    let lines = vec![
        Line::from(vec![
            Span::styled(
                "Permission needed",
                Style::new()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ),
        ]),
        Line::from(""),
        Line::from(prompt.to_string()),
        Line::from(""),
        Line::from(vec![
            Span::styled(
                "y / Enter",
                Style::new().fg(Color::Green).add_modifier(Modifier::BOLD),
            ),
            Span::raw(" allow    "),
            Span::styled(
                "n / Esc",
                Style::new().fg(Color::Red).add_modifier(Modifier::BOLD),
            ),
            Span::raw(" deny"),
        ]),
    ];
    frame.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .block(Block::bordered().title(" rho ")),
        area,
    );
}

/// Draw the confirmation box as a modal over an existing screen (the build
/// progress view). The old screen is cleared under the box.
pub(super) fn draw_confirm_modal(frame: &mut Frame, prompt: &str) {
    let area = centered_rect(frame.area(), 70, 60);
    frame.render_widget(Clear, area);
    let lines = vec![
        Line::from(Span::styled(
            "Permission needed",
            Style::new()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from(""),
        Line::from(prompt.to_string()),
        Line::from(""),
        Line::from(vec![
            Span::styled(
                "y / Enter",
                Style::new().fg(Color::Green).add_modifier(Modifier::BOLD),
            ),
            Span::raw(" allow    "),
            Span::styled(
                "n / Esc",
                Style::new().fg(Color::Red).add_modifier(Modifier::BOLD),
            ),
            Span::raw(" deny"),
        ]),
    ];
    frame.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .block(Block::bordered().title(" rho ")),
        area,
    );
}

fn centered_rect(area: Rect, percent_x: u16, percent_y: u16) -> Rect {
    let [_, middle, _] = Layout::vertical([
        Constraint::Percentage((100 - percent_y) / 2),
        Constraint::Percentage(percent_y),
        Constraint::Percentage((100 - percent_y) / 2),
    ])
    .areas(area);
    let [_, center, _] = Layout::horizontal([
        Constraint::Percentage((100 - percent_x) / 2),
        Constraint::Percentage(percent_x),
        Constraint::Percentage((100 - percent_x) / 2),
    ])
    .areas(middle);
    center
}
