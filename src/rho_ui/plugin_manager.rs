use super::*;
pub fn run_plugin_manager() -> io::Result<()> {
    let mut terminal = ratatui::init();
    let result = plugin_loop(&mut terminal);
    ratatui::restore();
    result
}

pub(super) enum PluginScreen {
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

pub(super) struct PluginManager {
    store: EnvironmentStore,
    home: PathBuf,
    project: PathBuf,
    search: ProjectSearch,
    screen: PluginScreen,
}

impl PluginManager {
    /// Review a plugin source. Only the manifest is read here; no plugin code runs.
    pub(super) fn review(&self, source: &Path) -> PluginScreen {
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
    pub(super) fn install(&self, source: &Path, plan: &InstallPlan) -> String {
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

pub(super) fn plugin_loop(terminal: &mut DefaultTerminal) -> io::Result<()> {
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

pub(super) fn draw_plugins(frame: &mut Frame, manager: &mut PluginManager) {
    match &manager.screen {
        PluginScreen::Search => draw_search(frame, &mut manager.search),
        PluginScreen::Review { plan, scroll, .. } => draw_review(frame, plan, *scroll),
        PluginScreen::Outcome(text) => draw_outcome(frame, text),
    }
}

pub(super) fn draw_review(frame: &mut Frame, plan: &InstallPlan, scroll: u16) {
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

    let action = if plan.replaces {
        "y replace"
    } else {
        "y install"
    };
    frame.render_widget(
        Paragraph::new(format!("{}   ↑/↓ scroll   n/Esc back", action)).block(Block::bordered()),
        footer,
    );
}

pub(super) fn draw_outcome(frame: &mut Frame, text: &str) {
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

