use super::*;
// ---------------------------------------------------------------------------
// No-argument command menu
// ---------------------------------------------------------------------------

pub(super) struct MenuCommand {
    name: &'static str,
    arg: Option<&'static str>,
    description: &'static str,
}

pub(super) const COMMANDS: [MenuCommand; 7] = [
    MenuCommand {
        name: "init",
        arg: None,
        description: "Create the project layout (pressSRC/main.pressl and rho.list)",
    },
    MenuCommand {
        name: "build",
        arg: None,
        description: "Find a main.pressl anywhere on the disk, then build it",
    },
    MenuCommand {
        name: "code",
        arg: None,
        description: "Type a prompt and have an agent write Press code",
    },
    MenuCommand {
        name: "manage",
        arg: None,
        description: "Manage plugins and language environments",
    },
    MenuCommand {
        name: "update",
        arg: None,
        description: "Check for a new press release and install it (needs password)",
    },
    MenuCommand {
        name: "help",
        arg: None,
        description: "Show the usage guide",
    },
    MenuCommand {
        name: "exit",
        arg: None,
        description: "Leave the menu",
    },
];

/// Directories skipped while searching for projects.
pub(super) const SEARCH_SKIP_DIRS: [&str; 9] = [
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

pub(super) const MAIN_PROJECTS: SearchLabels = SearchLabels {
    noun: "project",
    heading: " projects ",
    marker: "main.pressl",
};
/// How deep below the home directory the project search descends.
pub(super) const SEARCH_MAX_DEPTH: usize = 12;

/// Let the user pick a command and the project it runs in. Returns the
/// command's arguments (command name first), or `None` to quit.
pub fn run_menu() -> io::Result<Option<Vec<String>>> {
    let mut terminal = ratatui::init();
    let choice = menu_loop(&mut terminal);
    ratatui::restore();
    choice
}

pub(super) struct Menu {
    commands: ListState,
    /// Directory the chosen command runs in.
    project: PathBuf,
    home: PathBuf,
    /// Pending argument prompt for a command that needs one.
    input: Option<String>,
    /// Open project search, if any.
    search: Option<ProjectSearch>,
    /// Command to run after the search picks a project.
    search_command: Option<String>,
    /// Latest release tag when a newer press release is available.
    update: Option<String>,
    /// Background release check, filled in when GitHub answers.
    update_rx: Receiver<Option<crate::update::ReleaseInfo>>,
    /// True once the background release check has answered.
    update_checked: bool,
}

pub(super) fn menu_loop(terminal: &mut DefaultTerminal) -> io::Result<Option<Vec<String>>> {
    let mut commands = ListState::default();
    commands.select(Some(0));
    let (update_tx, update_rx) = channel();
    std::thread::spawn(move || {
        let _ = update_tx.send(crate::update::check_for_update());
    });
    let mut menu = Menu {
        commands,
        project: std::env::current_dir()?,
        home: home_dir(),
        input: None,
        search: None,
        search_command: None,
        update: None,
        update_rx,
        update_checked: false,
    };

    loop {
        if !menu.update_checked {
            match menu.update_rx.try_recv() {
                Ok(found) => {
                    menu.update = found.map(|release| release.tag);
                    menu.update_checked = true;
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => menu.update_checked = true,
            }
        }
        terminal.draw(|frame| draw(frame, &mut menu))?;

        if !event::poll(Duration::from_millis(100))? {
            continue;
        }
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
                let command = &COMMANDS[selected];
                if command.name == "exit" {
                    return Ok(None);
                }
                if command.name == "build" {
                    terminal.draw(|frame| draw_status(frame, "Searching for main.pressl..."))?;
                    menu.search_command = Some(command.name.to_string());
                    menu.search = Some(ProjectSearch::new(
                        find_build_projects(),
                        menu.home.clone(),
                        MAIN_PROJECTS,
                    ));
                } else {
                    return start(&menu, vec![command.name.to_string()]);
                }
            }
            _ => {}
        }
    }
}

/// Make the chosen project the working directory, then hand back the command.
pub(super) fn start(menu: &Menu, argv: Vec<String>) -> io::Result<Option<Vec<String>>> {
    std::env::set_current_dir(&menu.project)?;
    Ok(Some(argv))
}

pub(super) fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Every directory under `root` that directly holds a file `marker` accepts.
/// Hidden directories, symlinks and build/cache directories are not followed.
pub(super) fn find_with_marker(root: &Path, marker: fn(&OsStr) -> bool) -> Vec<PathBuf> {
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

pub(super) fn is_project_marker(name: &OsStr) -> bool {
    name.to_str()
        .is_some_and(|n| n.ends_with(".pressl") || n == "rho.list")
}

pub(super) fn is_main_marker(name: &OsStr) -> bool {
    name.to_str() == Some("main.pressl")
}

/// Every project with a `main.pressl` entry point, searched from the
/// filesystem root. A `pressSRC` directory maps to its project directory.
pub(super) fn find_build_projects() -> Vec<PathBuf> {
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

pub(super) fn is_plugin_marker(name: &OsStr) -> bool {
    name.to_str().is_some_and(|n| {
        n == "plugin.json" || n.ends_with(press::plugins::PLUGIN_EXTENSION)
    })
}

pub(super) fn skip_search_dir(name: &OsStr) -> bool {
    name.to_str()
        .is_none_or(|n| n.starts_with('.') || SEARCH_SKIP_DIRS.contains(&n))
}

/// Show a path relative to the home directory as `~/...`.
pub(super) fn display_path(path: &Path, home: &Path) -> String {
    match path.strip_prefix(home) {
        Ok(rest) if rest.as_os_str().is_empty() => "~".to_string(),
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => path.display().to_string(),
    }
}

/// Projects whose path contains every whitespace-separated term of `query`.
pub(super) fn filter_projects<'a>(found: &'a [PathBuf], query: &str) -> Vec<&'a PathBuf> {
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

pub(super) enum SearchStep {
    Continue,
    Cancel,
    Pick(PathBuf),
}

/// Wording for a search: what is being found, and what marks it on disk.
pub(super) struct SearchLabels {
    noun: &'static str,
    heading: &'static str,
    marker: &'static str,
}

pub(super) const PROJECTS: SearchLabels = SearchLabels {
    noun: "project",
    heading: " projects ",
    marker: ".pressl files or rho.list",
};

pub(super) const PLUGINS: SearchLabels = SearchLabels {
    noun: "plugin",
    heading: " plugins ",
    marker: "plugin.json or .Rhoplugin",
};

pub(super) struct ProjectSearch {
    found: Vec<PathBuf>,
    query: String,
    state: ListState,
    home: PathBuf,
    labels: SearchLabels,
}

impl ProjectSearch {
    pub(super) fn new(found: Vec<PathBuf>, home: PathBuf, labels: SearchLabels) -> Self {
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

    pub(super) fn key(&mut self, code: KeyCode) -> SearchStep {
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

pub(super) fn draw(frame: &mut Frame, menu: &mut Menu) {
    if let Some(search) = menu.search.as_mut() {
        draw_search(frame, search);
    } else {
        draw_menu(
            frame,
            &mut menu.commands,
            &menu.project,
            &menu.home,
            menu.input.as_deref(),
            menu.update.as_deref(),
        );
    }
}

pub(super) fn draw_status(frame: &mut Frame, text: &str) {
    frame.render_widget(
        Paragraph::new(text).block(Block::bordered().title(" rho ")),
        frame.area(),
    );
}

pub(super) fn draw_menu(
    frame: &mut Frame,
    state: &mut ListState,
    project: &Path,
    home: &Path,
    input: Option<&str>,
    update: Option<&str>,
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
            let has_update = c.name == "update" && update.is_some();
            if has_update {
                spans.push(Span::styled(
                    "● ",
                    Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD),
                ));
            } else {
                spans.push(Span::raw("  "));
            }
            let description = if has_update {
                format!("New release {} is available - install it", update.unwrap_or_default())
            } else {
                c.description.to_string()
            };
            spans.push(Span::styled(
                description,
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

pub(super) fn draw_search(frame: &mut Frame, search: &mut ProjectSearch) {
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
            format!(
                "no {}s match ({})",
                search.labels.noun, search.labels.marker
            ),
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

