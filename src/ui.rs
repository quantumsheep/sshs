use anyhow::Result;
use crossterm::{
    cursor::{Hide, Show},
    event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
#[allow(clippy::wildcard_imports)]
use ratatui::{prelude::*, widgets::*};
use std::{
    cell::RefCell,
    cmp::{max, min},
    io,
    path::PathBuf,
    rc::Rc,
};
use style::palette::tailwind;
use tui_input::backend::crossterm::EventHandler;
use tui_input::Input;
use unicode_width::UnicodeWidthStr;

use crate::{
    editor::{self, EditorChoice, EditorCommand},
    searchable::Searchable,
    ssh,
};

const INFO_TEXT: &str =
    "(Esc) quit | (↑) move up | (↓) move down | (enter) select | (ctrl+r) reload | (ctrl+e) edit config";

const EDITOR_PICKER_TITLE: &str = " Edit config with ";

#[derive(Clone)]
#[allow(clippy::struct_excessive_bools)]
pub struct AppConfig {
    pub config_paths: Vec<String>,

    pub search_filter: Option<String>,
    pub color: String,
    pub sort_by_name: bool,
    pub sort_by_score: bool,
    pub show_proxy_command: bool,

    pub command_template: String,
    pub command_template_on_session_start: Option<String>,
    pub command_template_on_session_end: Option<String>,
    pub exit_after_ssh_session_ends: bool,
}

pub struct App {
    config: AppConfig,

    search: Input,

    table_state: TableState,
    hosts: Searchable<ssh::Host>,
    table_columns_constraints: Vec<Constraint>,
    page_step: usize,

    palette: tailwind::Palette,

    mode: Mode,
    last_editor: Option<EditorCommand>,
}

enum Mode {
    Browsing,
    PickingEditor(EditorPicker),
}

struct EditorPicker {
    choices: Vec<EditorChoice>,
    selected: usize,
}

impl EditorPicker {
    fn next(&mut self) {
        self.selected = (self.selected + 1) % self.choices.len();
    }

    fn previous(&mut self) {
        self.selected = self
            .selected
            .checked_sub(1)
            .unwrap_or(self.choices.len() - 1);
    }

    /// Selects the row displayed with `number`. Returns `false`, keeping the
    /// selection, when there is no such row.
    fn select(&mut self, number: usize) -> bool {
        let exists = (1..=self.choices.len()).contains(&number);
        if exists {
            self.selected = number - 1;
        }
        exists
    }

    fn selected_command(&self) -> EditorCommand {
        self.choices[self.selected].command.clone()
    }
}

#[derive(Debug, PartialEq)]
enum AppKeyAction {
    Ok,
    Stop,
    Continue,
}

impl App {
    /// # Errors
    ///
    /// Will return `Err` if the SSH configuration file cannot be parsed.
    pub fn new(config: &AppConfig) -> Result<App> {
        let hosts = load_hosts(config)?;

        let search_input = config.search_filter.clone().unwrap_or_default();

        let mut app = App {
            config: config.clone(),

            search: search_input.clone().into(),

            table_state: TableState::default().with_selected(0),
            table_columns_constraints: Vec::new(),
            page_step: 21,
            palette: palette_by_name(&config.color)?,

            hosts: Searchable::new(config.sort_by_score, hosts, &search_input),

            mode: Mode::Browsing,
            last_editor: None,
        };
        app.calculate_table_columns_constraints();

        Ok(app)
    }

    /// # Errors
    ///
    /// Will return `Err` if the terminal cannot be configured.
    pub fn start(&mut self) -> Result<()> {
        let stdout = io::stdout().lock();
        let backend = CrosstermBackend::new(stdout);
        let terminal = Rc::new(RefCell::new(Terminal::new(backend)?));

        setup_terminal(&terminal)?;

        // create app and run it
        let res = self.run(&terminal);

        restore_terminal(&terminal)?;

        if let Err(err) = res {
            println!("{err:?}");
        }

        Ok(())
    }

    fn run<B>(&mut self, terminal: &Rc<RefCell<Terminal<B>>>) -> Result<()>
    where
        B: Backend + std::io::Write,
        <B as Backend>::Error: Send + Sync + 'static,
    {
        loop {
            terminal.borrow_mut().draw(|f| ui(f, self))?;

            let ev = event::read()?;

            if self.on_event(terminal, &ev)? == AppKeyAction::Stop {
                break;
            }
        }

        Ok(())
    }

    fn on_event<B>(
        &mut self,
        terminal: &Rc<RefCell<Terminal<B>>>,
        ev: &Event,
    ) -> Result<AppKeyAction>
    where
        B: Backend + std::io::Write,
        <B as Backend>::Error: Send + Sync + 'static,
    {
        if let Event::Key(key) = ev {
            if key.kind == KeyEventKind::Press {
                let action = self.on_key_press(terminal, *key)?;
                if action != AppKeyAction::Continue {
                    return Ok(action);
                }
            }

            self.handle_search_event(ev);
        }

        Ok(AppKeyAction::Continue)
    }

    fn on_key_press<B>(
        &mut self,
        terminal: &Rc<RefCell<Terminal<B>>>,
        key: KeyEvent,
    ) -> Result<AppKeyAction>
    where
        B: Backend + std::io::Write,
        <B as Backend>::Error: Send + Sync + 'static,
    {
        #[allow(clippy::enum_glob_use)]
        use KeyCode::*;

        if let Mode::PickingEditor(_) = self.mode {
            if let Some(editor) = self.on_key_press_picking(key) {
                self.launch_editor(terminal, &editor)?;
            }
            return Ok(AppKeyAction::Ok);
        }

        let is_ctrl_pressed = key.modifiers.contains(KeyModifiers::CONTROL);

        if is_ctrl_pressed {
            let action = self.on_key_press_ctrl(terminal, key)?;
            if action != AppKeyAction::Continue {
                return Ok(action);
            }
        }

        match key.code {
            Esc => return Ok(AppKeyAction::Stop),
            Down => self.next(),
            Up => self.previous(),
            Home => self.table_state.select(Some(0)),
            End => self
                .table_state
                .select(Some(self.hosts.len().saturating_sub(1))),
            PageDown => {
                let i = self.table_state.selected().unwrap_or(0);
                let target = min(
                    i.saturating_add(self.page_step),
                    self.hosts.len().saturating_sub(1),
                );

                self.table_state.select(Some(target));
            }
            PageUp => {
                let i = self.table_state.selected().unwrap_or(0);
                let target = max(i.saturating_sub(self.page_step), 0);

                self.table_state.select(Some(target));
            }
            Enter => {
                let selected = self.table_state.selected().unwrap_or(0);
                if selected >= self.hosts.len() {
                    return Ok(AppKeyAction::Ok);
                }

                let host: &ssh::Host = &self.hosts[selected];

                restore_terminal(terminal).expect("Failed to restore terminal");

                if let Some(template) = &self.config.command_template_on_session_start {
                    host.spawn_command_template(template)?;
                }

                host.spawn_command_template(&self.config.command_template)?;

                if let Some(template) = &self.config.command_template_on_session_end {
                    host.spawn_command_template(template)?;
                }

                setup_terminal(terminal).expect("Failed to setup terminal");

                if self.config.exit_after_ssh_session_ends {
                    return Ok(AppKeyAction::Stop);
                }
            }
            _ => return Ok(AppKeyAction::Continue),
        }

        Ok(AppKeyAction::Ok)
    }

    fn on_key_press_ctrl<B>(
        &mut self,
        terminal: &Rc<RefCell<Terminal<B>>>,
        key: KeyEvent,
    ) -> Result<AppKeyAction>
    where
        B: Backend + std::io::Write,
        <B as Backend>::Error: Send + Sync + 'static,
    {
        #[allow(clippy::enum_glob_use)]
        use KeyCode::*;

        match key.code {
            Char('c') => return Ok(AppKeyAction::Stop),
            Char('j' | 'n') => self.next(),
            Char('k' | 'p') => self.previous(),
            Char('r') => self.reload_hosts(),
            Char('e') => {
                if let Some(editor) = self.pick_editor(editor::choices_from_env()?) {
                    self.launch_editor(terminal, &editor)?;
                }
            }
            _ => return Ok(AppKeyAction::Continue),
        }

        Ok(AppKeyAction::Ok)
    }

    /// Handles a key while the editor menu is open. Returns the editor to
    /// launch once one is chosen.
    fn on_key_press_picking(&mut self, key: KeyEvent) -> Option<EditorCommand> {
        #[allow(clippy::enum_glob_use)]
        use KeyCode::*;

        let Mode::PickingEditor(picker) = &mut self.mode else {
            return None;
        };

        let is_ctrl_pressed = key.modifiers.contains(KeyModifiers::CONTROL);

        match key.code {
            Esc => self.mode = Mode::Browsing,
            Char('c') if is_ctrl_pressed => self.mode = Mode::Browsing,
            Down => picker.next(),
            Up => picker.previous(),
            Char('j' | 'n') if is_ctrl_pressed => picker.next(),
            Char('k' | 'p') if is_ctrl_pressed => picker.previous(),
            Char(c) => {
                let number = c.to_digit(10)? as usize;
                if picker.select(number) {
                    return Some(picker.selected_command());
                }
            }
            Enter => return Some(picker.selected_command()),
            _ => {}
        }

        None
    }

    /// Updates the search input from a terminal event, re-filters the host
    /// list, and keeps the table selection valid.
    ///
    /// When the search text actually changes, the selection resets to the
    /// top result instead of keeping its previous numeric index: the old
    /// index could otherwise point at an unrelated host in the newly
    /// filtered list, making an apparently-unmatched host look selected.
    fn handle_search_event(&mut self, ev: &Event) {
        let search_value_before = self.search.value().to_string();
        self.search.handle_event(ev);

        if self.search.value() == search_value_before {
            let selected = self.table_state.selected().unwrap_or(0);
            if selected >= self.hosts.len() {
                self.table_state.select(Some(match self.hosts.len() {
                    0 => 0,
                    _ => self.hosts.len() - 1,
                }));
            }
        } else {
            self.hosts.search(self.search.value());
            self.table_state.select(Some(0));
        }
    }

    /// Re-reads the configuration files. Keeps the current list when a file
    /// no longer parses.
    fn reload_hosts(&mut self) {
        if let Ok(hosts) = load_hosts(&self.config) {
            self.hosts = Searchable::new(self.config.sort_by_score, hosts, self.search.value());
            self.table_state.select(Some(0));
            self.calculate_table_columns_constraints();
        }
    }

    /// Opens the editor menu, unless there is a single choice, which is
    /// returned to be launched right away.
    fn pick_editor(&mut self, mut choices: Vec<EditorChoice>) -> Option<EditorCommand> {
        if choices.len() == 1 {
            return choices.pop().map(|choice| choice.command);
        }

        let selected = choices
            .iter()
            .position(|choice| Some(&choice.command) == self.last_editor.as_ref())
            .unwrap_or(0);
        self.mode = Mode::PickingEditor(EditorPicker { choices, selected });

        None
    }

    fn launch_editor<B>(
        &mut self,
        terminal: &Rc<RefCell<Terminal<B>>>,
        editor: &EditorCommand,
    ) -> Result<()>
    where
        B: Backend + std::io::Write,
        <B as Backend>::Error: Send + Sync + 'static,
    {
        restore_terminal(terminal).expect("Failed to restore terminal");

        self.edit_config(editor)?;

        setup_terminal(terminal).expect("Failed to setup terminal");

        Ok(())
    }

    /// Opens the configuration file in `editor`, waits for it to exit, then
    /// goes back to the hosts, reloaded whatever the exit status.
    fn edit_config(&mut self, editor: &EditorCommand) -> Result<()> {
        let Some(path) = config_path_to_edit(&self.config.config_paths) else {
            anyhow::bail!(
                "No SSH configuration file to edit.\nCreate one, or pass a different path with -c/--config."
            );
        };

        self.mode = Mode::Browsing;
        self.last_editor = Some(editor.clone());

        editor.edit(&path)?;
        self.reload_hosts();

        Ok(())
    }

    fn next(&mut self) {
        let i = match self.table_state.selected() {
            Some(i) => {
                if self.hosts.is_empty() || i >= self.hosts.len() - 1 {
                    0
                } else {
                    i + 1
                }
            }
            None => 0,
        };
        self.table_state.select(Some(i));
    }

    fn previous(&mut self) {
        let i = match self.table_state.selected() {
            Some(i) => {
                if self.hosts.is_empty() {
                    0
                } else if i == 0 {
                    self.hosts.len() - 1
                } else {
                    i - 1
                }
            }
            None => 0,
        };
        self.table_state.select(Some(i));
    }

    fn calculate_table_columns_constraints(&mut self) {
        let mut lengths = Vec::new();

        let name_len = self
            .hosts
            .non_filtered_iter()
            .map(|d| d.name.as_str())
            .map(UnicodeWidthStr::width)
            .max()
            .unwrap_or(0);
        lengths.push(name_len);

        let aliases_len = self
            .hosts
            .non_filtered_iter()
            .map(|d| d.aliases.as_str())
            .map(UnicodeWidthStr::width)
            .max()
            .unwrap_or(0);
        lengths.push(aliases_len);

        let user_len = self
            .hosts
            .non_filtered_iter()
            .map(|d| match &d.user {
                Some(user) => user.as_str(),
                None => "",
            })
            .map(UnicodeWidthStr::width)
            .max()
            .unwrap_or(0);
        lengths.push(user_len);

        let destination_len = self
            .hosts
            .non_filtered_iter()
            .map(|d| d.destination.as_str())
            .map(UnicodeWidthStr::width)
            .max()
            .unwrap_or(0);
        lengths.push(destination_len);

        let port_len = self
            .hosts
            .non_filtered_iter()
            .map(|d| match &d.port {
                Some(port) => port.as_str(),
                None => "",
            })
            .map(UnicodeWidthStr::width)
            .max()
            .unwrap_or(0);
        lengths.push(port_len);

        if self.config.show_proxy_command {
            let proxy_len = self
                .hosts
                .non_filtered_iter()
                .map(|d| match &d.proxy_command {
                    Some(proxy) => proxy.as_str(),
                    None => "",
                })
                .map(UnicodeWidthStr::width)
                .max()
                .unwrap_or(0);
            lengths.push(proxy_len);
        }

        let mut new_constraints = vec![
            // +1 for padding
            Constraint::Length(u16::try_from(lengths[0]).unwrap_or_default() + 1),
        ];
        new_constraints.extend(
            lengths
                .iter()
                .skip(1)
                .map(|len| Constraint::Min(u16::try_from(*len).unwrap_or_default() + 1)),
        );

        self.table_columns_constraints = new_constraints;
    }
}

/// Picks the last existing file: by default the user's own configuration,
/// which is listed after the system-wide one.
fn config_path_to_edit(config_paths: &[String]) -> Option<PathBuf> {
    config_paths
        .iter()
        .rev()
        .map(|path| PathBuf::from(shellexpand::tilde(path).as_ref()))
        .find(|path| path.exists())
}

fn load_hosts(config: &AppConfig) -> Result<Vec<ssh::Host>> {
    let mut hosts = Vec::new();

    for path in &config.config_paths {
        let parsed_hosts = match ssh::parse_config(path) {
            Ok(hosts) => hosts,
            Err(err) => {
                if let ssh::ParseConfigError::Io(io_err) = &err {
                    if io_err.kind() == std::io::ErrorKind::NotFound {
                        if path == "/etc/ssh/ssh_config" {
                            // Ignore missing system-wide SSH configuration file
                            continue;
                        }

                        anyhow::bail!(
                            "SSH configuration file not found: {path}\nCreate it, or pass a different path with -c/--config."
                        );
                    }
                }

                anyhow::bail!("Failed to parse SSH configuration file: {err:?}");
            }
        };

        hosts.extend(parsed_hosts);
    }

    if config.sort_by_name {
        hosts.sort_by_key(|host| host.name.to_lowercase());
    }

    Ok(hosts)
}

fn palette_by_name(name: &str) -> Result<tailwind::Palette> {
    let palette = match name.to_lowercase().as_str() {
        "slate" => tailwind::SLATE,
        "gray" => tailwind::GRAY,
        "zinc" => tailwind::ZINC,
        "neutral" => tailwind::NEUTRAL,
        "stone" => tailwind::STONE,
        "red" => tailwind::RED,
        "orange" => tailwind::ORANGE,
        "amber" => tailwind::AMBER,
        "yellow" => tailwind::YELLOW,
        "lime" => tailwind::LIME,
        "green" => tailwind::GREEN,
        "emerald" => tailwind::EMERALD,
        "teal" => tailwind::TEAL,
        "cyan" => tailwind::CYAN,
        "sky" => tailwind::SKY,
        "blue" => tailwind::BLUE,
        "indigo" => tailwind::INDIGO,
        "violet" => tailwind::VIOLET,
        "purple" => tailwind::PURPLE,
        "fuchsia" => tailwind::FUCHSIA,
        "pink" => tailwind::PINK,
        "rose" => tailwind::ROSE,
        _ => anyhow::bail!(
            "Unknown color: {name}\nValid colors: slate, gray, zinc, neutral, stone, red, orange, amber, yellow, lime, green, emerald, teal, cyan, sky, blue, indigo, violet, purple, fuchsia, pink, rose"
        ),
    };

    Ok(palette)
}

fn setup_terminal<B>(terminal: &Rc<RefCell<Terminal<B>>>) -> Result<()>
where
    B: Backend + std::io::Write,
    <B as Backend>::Error: Send + Sync + 'static,
{
    let mut terminal = terminal.borrow_mut();

    // setup terminal
    enable_raw_mode()?;
    execute!(terminal.backend_mut(), Hide, EnterAlternateScreen)?;

    Ok(())
}

fn restore_terminal<B>(terminal: &Rc<RefCell<Terminal<B>>>) -> Result<()>
where
    B: Backend + std::io::Write,
    <B as Backend>::Error: Send + Sync + 'static,
{
    let mut terminal = terminal.borrow_mut();
    terminal.clear()?;

    // restore terminal
    disable_raw_mode()?;
    execute!(terminal.backend_mut(), Show, LeaveAlternateScreen)?;

    Ok(())
}

fn ui(f: &mut Frame, app: &mut App) {
    let rects = Layout::vertical([
        Constraint::Length(3),
        Constraint::Min(5),
        Constraint::Length(3),
    ])
    .split(f.area());

    render_searchbar(f, app, rects[0]);

    render_table(f, app, rects[1]);

    render_footer(f, app, rects[2]);

    if let Mode::PickingEditor(picker) = &app.mode {
        render_editor_picker(f, picker, &app.palette, rects[1]);
    }

    let mut cursor_position = rects[0].as_position();
    cursor_position.x += u16::try_from(app.search.cursor()).unwrap_or_default() + 4;
    cursor_position.y += 1;

    f.set_cursor_position(cursor_position);
}

fn render_searchbar(f: &mut Frame, app: &mut App, area: Rect) {
    let info_footer = Paragraph::new(Line::from(app.search.value())).block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::new().fg(app.palette.c400))
            .border_type(BorderType::Rounded)
            .padding(Padding::horizontal(3)),
    );
    f.render_widget(info_footer, area);
}

fn render_table(f: &mut Frame, app: &mut App, area: Rect) {
    // The visible row count: the area minus the two border lines and the header.
    app.page_step = max(usize::from(area.height.saturating_sub(3)), 1);

    let header_style = Style::default().fg(tailwind::CYAN.c500);
    let selected_style = Style::default().add_modifier(Modifier::REVERSED);

    let mut header_names = vec!["Name", "Aliases", "User", "Destination", "Port"];
    if app.config.show_proxy_command {
        header_names.push("Proxy");
    }

    let header = header_names
        .iter()
        .copied()
        .map(Cell::from)
        .collect::<Row>()
        .style(header_style)
        .height(1);

    let rows = app.hosts.iter().map(|host| {
        let mut content = vec![
            host.name.clone(),
            host.aliases.clone(),
            host.user.clone().unwrap_or_default(),
            host.destination.clone(),
            host.port.clone().unwrap_or_default(),
        ];
        if app.config.show_proxy_command {
            content.push(host.proxy_command.clone().unwrap_or_default());
        }

        content
            .iter()
            .map(|content| Cell::from(Text::from(content.clone())))
            .collect::<Row>()
    });

    let bar = " █ ";
    let t = Table::new(rows, app.table_columns_constraints.clone())
        .header(header)
        .row_highlight_style(selected_style)
        .highlight_symbol(Text::from(vec![
            "".into(),
            bar.into(),
            bar.into(),
            "".into(),
        ]))
        .highlight_spacing(HighlightSpacing::Always)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::new().fg(app.palette.c400))
                .border_type(BorderType::Rounded),
        );

    f.render_stateful_widget(t, area, &mut app.table_state);
}

fn render_editor_picker(
    f: &mut Frame,
    picker: &EditorPicker,
    palette: &tailwind::Palette,
    table_area: Rect,
) {
    let rows = picker
        .choices
        .iter()
        .enumerate()
        .map(|(i, choice)| Line::from(format!(" {}. {} ", i + 1, choice.label)))
        .collect::<Vec<_>>();

    let content_width = rows
        .iter()
        .map(Line::width)
        .max()
        .unwrap_or(0)
        .max(EDITOR_PICKER_TITLE.width());
    let area = table_area.centered(
        Constraint::Length(u16::try_from(content_width + 2).unwrap_or(u16::MAX)),
        Constraint::Length(u16::try_from(rows.len() + 2).unwrap_or(u16::MAX)),
    );

    let list = List::new(rows)
        .highlight_style(Style::default().add_modifier(Modifier::REVERSED))
        .block(
            Block::default()
                .title(EDITOR_PICKER_TITLE)
                .borders(Borders::ALL)
                .border_style(Style::new().fg(palette.c400))
                .border_type(BorderType::Rounded),
        );

    f.render_widget(Clear, area);
    f.render_stateful_widget(
        list,
        area,
        &mut ListState::default().with_selected(Some(picker.selected)),
    );
}

fn render_footer(f: &mut Frame, app: &mut App, area: Rect) {
    let info_footer = Paragraph::new(Line::from(INFO_TEXT)).centered().block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::new().fg(app.palette.c400))
            .border_type(BorderType::Rounded),
    );
    f.render_widget(info_footer, area);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TempDir;

    fn test_config() -> AppConfig {
        AppConfig {
            config_paths: vec![crate::test_support::testdata("search_selection.conf")
                .to_string_lossy()
                .into_owned()],
            search_filter: None,
            color: "blue".to_string(),
            sort_by_name: false,
            sort_by_score: false,
            show_proxy_command: false,
            command_template: r#"ssh "{{{name}}}""#.to_string(),
            command_template_on_session_start: None,
            command_template_on_session_end: None,
            exit_after_ssh_session_ends: false,
        }
    }

    fn type_char(app: &mut App, c: char) {
        let ev = Event::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        app.handle_search_event(&ev);
    }

    #[test]
    fn test_reload_hosts_picks_up_file_changes() {
        let path = std::env::temp_dir().join("sshs_test_reload.conf");
        std::fs::write(&path, "Host first\n  Hostname first.example.com\n").unwrap();

        let mut config = test_config();
        config.config_paths = vec![path.to_string_lossy().into_owned()];

        let mut app = App::new(&config).unwrap();
        assert_eq!(app.hosts.len(), 1);

        std::fs::write(
            &path,
            "Host first\n  Hostname first.example.com\nHost second\n  Hostname second.example.com\n",
        )
        .unwrap();
        app.reload_hosts();
        std::fs::remove_file(&path).ok();

        assert_eq!(app.hosts.len(), 2);
        assert_eq!(app.table_state.selected(), Some(0));
    }

    #[test]
    fn test_config_path_to_edit_is_the_last_existing_one() {
        let dir = TempDir::new("config_path_to_edit");
        let path = |name: &str| dir.path().join(name).to_string_lossy().into_owned();
        std::fs::write(path("system"), "").unwrap();
        std::fs::write(path("user"), "").unwrap();

        assert_eq!(
            config_path_to_edit(&[path("system"), path("user")]),
            Some(path("user").into())
        );
        assert_eq!(
            config_path_to_edit(&[path("system"), path("missing")]),
            Some(path("system").into())
        );
        assert_eq!(config_path_to_edit(&[path("missing")]), None);
    }

    /// Writes an editor that appends a host to the file it is given, then
    /// exits with a failure status.
    fn fake_editor(dir: &TempDir) -> EditorCommand {
        #[cfg(windows)]
        let (name, content) = (
            "fake editor.cmd",
            concat!(
                "@echo off\r\n",
                ">>\"%~1\" echo Host added\r\n",
                ">>\"%~1\" echo   Hostname added.example.com\r\n",
                "exit /b 1\r\n",
            ),
        );
        #[cfg(not(windows))]
        let (name, content) = (
            "fake editor.sh",
            concat!(
                "#!/bin/sh\n",
                "echo 'Host added' >> \"$1\"\n",
                "echo '  Hostname added.example.com' >> \"$1\"\n",
                "exit 1\n",
            ),
        );

        let script = dir.path().join(name);
        std::fs::write(&script, content).unwrap();

        #[cfg(not(windows))]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        EditorCommand {
            program: script.to_string_lossy().into_owned(),
            args: Vec::new(),
        }
    }

    #[test]
    fn test_edit_config_reloads_hosts_after_the_editor_exits() {
        let dir = TempDir::new("edit_config");
        let config_path = dir.path().join("ssh config");
        std::fs::write(&config_path, "Host first\n  Hostname first.example.com\n").unwrap();

        let mut config = test_config();
        config.config_paths = vec![config_path.to_string_lossy().into_owned()];
        let mut app = App::new(&config).unwrap();
        assert_eq!(app.hosts.len(), 1);

        app.edit_config(&fake_editor(&dir)).unwrap();

        assert_eq!(app.hosts.len(), 2);
        assert!(app.hosts.iter().any(|host| host.name == "added"));
    }

    fn choice(label: &str) -> EditorChoice {
        EditorChoice {
            label: label.to_string(),
            command: EditorCommand {
                program: label.to_lowercase(),
                args: Vec::new(),
            },
        }
    }

    fn app_with_open_menu() -> App {
        let mut app = App::new(&test_config()).unwrap();
        let editor = app.pick_editor(vec![choice("One"), choice("Two"), choice("Three")]);
        assert_eq!(editor, None);
        app
    }

    /// The label of the selected editor, or `None` when the menu is closed.
    fn selected_editor(app: &App) -> Option<&str> {
        match &app.mode {
            Mode::Browsing => None,
            Mode::PickingEditor(picker) => Some(&picker.choices[picker.selected].label),
        }
    }

    /// Sends a key the way the event loop does, for keys that do not launch
    /// anything.
    fn press(app: &mut App, code: KeyCode, modifiers: KeyModifiers) -> AppKeyAction {
        let terminal = Terminal::with_options(
            CrosstermBackend::new(Vec::new()),
            ratatui::TerminalOptions {
                viewport: ratatui::Viewport::Fixed(Rect::new(0, 0, 80, 24)),
            },
        )
        .unwrap();

        app.on_event(
            &Rc::new(RefCell::new(terminal)),
            &Event::Key(KeyEvent::new(code, modifiers)),
        )
        .unwrap()
    }

    #[test]
    fn test_editor_menu_opens_on_the_first_choice() {
        let app = app_with_open_menu();

        assert_eq!(selected_editor(&app), Some("One"));
        assert_eq!(app.search.value(), "");
    }

    #[test]
    fn test_single_editor_skips_the_menu() {
        let mut app = App::new(&test_config()).unwrap();

        let editor = app.pick_editor(vec![choice("One")]);

        assert_eq!(editor, Some(choice("One").command));
        assert_eq!(selected_editor(&app), None);
    }

    #[test]
    fn test_editor_menu_navigation_wraps() {
        const CTRL: KeyModifiers = KeyModifiers::CONTROL;
        const NONE: KeyModifiers = KeyModifiers::NONE;

        let mut app = app_with_open_menu();

        for (code, modifiers, expected) in [
            (KeyCode::Up, NONE, "Three"),
            (KeyCode::Down, NONE, "One"),
            (KeyCode::Down, NONE, "Two"),
            (KeyCode::Char('n'), CTRL, "Three"),
            (KeyCode::Char('n'), CTRL, "One"),
            (KeyCode::Char('p'), CTRL, "Three"),
        ] {
            press(&mut app, code, modifiers);
            assert_eq!(selected_editor(&app), Some(expected));
        }
        assert_eq!(app.table_state.selected(), Some(0));
    }

    #[test]
    fn test_editor_menu_closes_without_leaving_the_app() {
        for (code, modifiers) in [
            (KeyCode::Esc, KeyModifiers::NONE),
            (KeyCode::Char('c'), KeyModifiers::CONTROL),
        ] {
            let mut app = app_with_open_menu();

            let action = press(&mut app, code, modifiers);

            assert_ne!(action, AppKeyAction::Stop);
            assert_eq!(selected_editor(&app), None);
        }
    }

    #[test]
    fn test_typing_reaches_the_search_only_once_the_editor_menu_is_closed() {
        let mut app = app_with_open_menu();

        for c in ['m', '0', '4'] {
            press(&mut app, KeyCode::Char(c), KeyModifiers::NONE);
        }
        assert_eq!(app.search.value(), "");
        assert_eq!(app.hosts.len(), 4);
        assert_eq!(selected_editor(&app), Some("One"));

        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        press(&mut app, KeyCode::Char('m'), KeyModifiers::NONE);
        assert_eq!(app.search.value(), "m");
    }

    #[test]
    fn test_enter_and_digits_choose_an_editor() {
        let key = |c| KeyEvent::new(c, KeyModifiers::NONE);

        let mut app = app_with_open_menu();
        app.on_key_press_picking(key(KeyCode::Down));
        assert_eq!(
            app.on_key_press_picking(key(KeyCode::Enter)),
            Some(choice("Two").command)
        );

        let mut app = app_with_open_menu();
        assert_eq!(
            app.on_key_press_picking(key(KeyCode::Char('3'))),
            Some(choice("Three").command)
        );
    }

    #[test]
    fn test_chosen_editor_reloads_hosts_and_is_preselected_next_time() {
        let dir = TempDir::new("chosen_editor");
        let config_path = dir.path().join("config");
        std::fs::write(&config_path, "Host first\n  Hostname first.example.com\n").unwrap();

        let mut config = test_config();
        config.config_paths = vec![config_path.to_string_lossy().into_owned()];
        let mut app = App::new(&config).unwrap();

        let choices = vec![
            choice("One"),
            EditorChoice {
                label: "Fake".to_string(),
                command: fake_editor(&dir),
            },
        ];
        assert_eq!(app.pick_editor(choices.clone()), None);
        let editor = app
            .on_key_press_picking(KeyEvent::new(KeyCode::Char('2'), KeyModifiers::NONE))
            .unwrap();
        app.edit_config(&editor).unwrap();

        assert_eq!(selected_editor(&app), None);
        assert_eq!(app.hosts.len(), 2);

        assert_eq!(app.pick_editor(choices), None);
        assert_eq!(selected_editor(&app), Some("Fake"));
    }

    #[test]
    fn test_editor_menu_is_rendered_over_the_hosts() {
        let render = |app: &mut App| {
            let mut terminal = Terminal::new(backend::TestBackend::new(80, 24)).unwrap();
            terminal.draw(|f| ui(f, app)).unwrap();
            terminal.backend().to_string()
        };

        let mut app = app_with_open_menu();
        let screen = render(&mut app);
        for text in ["Edit config with", "1. One", "2. Two", "3. Three"] {
            assert!(screen.contains(text), "{text} is missing from:\n{screen}");
        }

        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        let screen = render(&mut app);
        assert!(!screen.contains("Edit config with"), "{screen}");
    }

    #[test]
    fn test_table_columns_constraints_are_computed() {
        let app = App::new(&test_config()).unwrap();

        assert_eq!(app.table_columns_constraints.len(), 5);
        assert!(matches!(
            app.table_columns_constraints[0],
            Constraint::Length(len) if len > 1
        ));
    }

    /// Regression test for <https://github.com/quantumsheep/sshs/issues/120>:
    /// a missing SSH config file used to surface a raw `Io(Os { .. })` debug
    /// error; it should now explain what's missing and how to fix it.
    #[test]
    fn test_missing_config_file_gives_actionable_error() {
        let mut config = test_config();
        config.config_paths = vec!["/nonexistent/path/to/config".to_string()];

        let message = match App::new(&config) {
            Ok(_) => panic!("expected App::new to fail for a missing config file"),
            Err(err) => err.to_string(),
        };

        assert!(
            message.contains("/nonexistent/path/to/config"),
            "error should mention the missing path: {message}"
        );
        assert!(
            !message.contains("Os {"),
            "error should not leak a raw Debug-formatted io::Error: {message}"
        );
    }

    /// Regression test for <https://github.com/quantumsheep/sshs/issues/154>:
    /// typing a search query used to keep the previously selected row index,
    /// which could point at an unrelated host once the list was refiltered.
    #[test]
    fn test_search_resets_selection_to_top_match() {
        let config = test_config();
        let mut app = App::new(&config).unwrap();

        // Sanity check: all 4 hosts are listed in file order before searching.
        assert_eq!(app.hosts.len(), 4);

        // Select the 2nd row ("other"), which won't match the search below.
        app.next();
        assert_eq!(app.table_state.selected(), Some(1));

        for c in "match".chars() {
            type_char(&mut app, c);
        }

        assert_eq!(app.hosts.len(), 3);
        assert_eq!(app.hosts.iter().next().unwrap().name, "match1");

        // The stale index (1) would previously stay selected, highlighting
        // "match2" instead of resetting to the top match "match1".
        assert_eq!(app.table_state.selected(), Some(0));
    }
}
