use anyhow::Result;
use crossterm::{
    cursor::{Hide, Show},
    event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use itertools::Itertools;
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
    searchable::Searchable,
    ssh,
    ssh_config::{
        writer::{self, HostFields},
        SourceSpan,
    },
};

// Short enough to fit an 80-column terminal.
const INFO_TEXT: &str =
    "(Esc) quit | (↑↓) move | (enter) select | (^t) add | (^o) edit | (^r) reload";

const FORM_INFO_TEXT: &str =
    "(Esc) cancel | (Tab/↓) next field | (Shift+Tab/↑) previous field | (enter) save";

/// The fields of the host form: label and placeholder shown when empty.
const FORM_FIELDS: [(&str, &str); 5] = [
    ("Host", "name to type after ssh"),
    ("Aliases", "optional, other names separated by commas"),
    ("HostName", "address to connect to, defaults to Host"),
    ("User", "optional"),
    ("Port", "optional, 22 by default"),
];
const FIELD_HOST: usize = 0;
const FIELD_ALIASES: usize = 1;
const FIELD_HOSTNAME: usize = 2;
const FIELD_USER: usize = 3;
const FIELD_PORT: usize = 4;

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

    /// The open host form, if any: while it is open, keys go to it.
    form: Option<HostForm>,
    /// A message shown in the footer until the next key press.
    status: Option<String>,
}

/// The popup to add or edit a host.
struct HostForm {
    kind: FormKind,
    inputs: [Input; FORM_FIELDS.len()],
    /// Shown in place of an empty field, when it differs from the default
    /// hint: what the host gets from other blocks.
    hints: [Option<String>; FORM_FIELDS.len()],
    focus: usize,
    /// The file the host is written to, or why there is none.
    target: Result<PathBuf, String>,
    error: Option<String>,
}

enum FormKind {
    Add,
    Edit {
        span: SourceSpan,
        /// The block's text when the form opened, to refuse saving over
        /// changes made to it since.
        block_text: String,
        /// The names the block had, which stay allowed as they are.
        original_patterns: Vec<String>,
        /// The row that was edited, selected again after saving.
        selected_name: String,
    },
}

#[derive(PartialEq)]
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
            form: None,
            status: None,

            hosts: Searchable::new(config.sort_by_score, hosts, &search_input),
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

            if let Event::Key(key) = ev {
                if self.form.is_some() {
                    if key.kind == KeyEventKind::Press
                        && self.on_form_key_press(key) == AppKeyAction::Stop
                    {
                        break;
                    }
                    continue;
                }

                if key.kind == KeyEventKind::Press {
                    self.status = None;

                    let action = self.on_key_press(terminal, key)?;
                    match action {
                        AppKeyAction::Ok => continue,
                        AppKeyAction::Stop => break,
                        AppKeyAction::Continue => {}
                    }
                }

                self.handle_search_event(&ev);
            }
        }

        Ok(())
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

        let is_ctrl_pressed = key.modifiers.contains(KeyModifiers::CONTROL);

        if is_ctrl_pressed {
            let action = self.on_key_press_ctrl(key);
            if action != AppKeyAction::Continue {
                return Ok(action);
            }
        }

        match key.code {
            Esc => return Ok(AppKeyAction::Stop),
            Insert => self.open_add_form(),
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

    fn on_key_press_ctrl(&mut self, key: KeyEvent) -> AppKeyAction {
        #[allow(clippy::enum_glob_use)]
        use KeyCode::*;

        match key.code {
            Char('c') => AppKeyAction::Stop,
            Char('j' | 'n') => {
                self.next();
                AppKeyAction::Ok
            }
            Char('k' | 'p') => {
                self.previous();
                AppKeyAction::Ok
            }
            Char('r') => {
                self.reload_hosts();
                AppKeyAction::Ok
            }
            Char('t') => {
                self.open_add_form();
                AppKeyAction::Ok
            }
            Char('o') => {
                self.open_edit_form();
                AppKeyAction::Ok
            }
            _ => AppKeyAction::Continue,
        }
    }

    /// Opens an empty host form. The search text, when it is a single word,
    /// becomes the host name: searching for a host that is missing and then
    /// adding it is the common case.
    fn open_add_form(&mut self) {
        let mut inputs: [Input; FORM_FIELDS.len()] = Default::default();

        let search = self.search.value().trim();
        if !search.is_empty() && !search.contains(char::is_whitespace) {
            inputs[FIELD_HOST] = Input::new(search.to_string());
        }

        self.form = Some(HostForm {
            kind: FormKind::Add,
            inputs,
            hints: Default::default(),
            focus: FIELD_HOST,
            target: write_target(&self.config),
            error: None,
        });
    }

    /// Opens the form on the `Host` block of the selected row. The form shows
    /// the block's own settings: the row also shows what it inherits from
    /// `Host *` and global lines, and saving those would copy them into the
    /// block.
    fn open_edit_form(&mut self) {
        let Some(host) = self
            .table_state
            .selected()
            .filter(|&i| i < self.hosts.len())
            .map(|i| self.hosts[i].clone())
        else {
            return;
        };

        let Some(span) = host.source.clone() else {
            self.status = Some(format!(
                "{} cannot be edited here: it combines several Host blocks",
                host.name
            ));
            return;
        };

        let block = match writer::read_block(&span) {
            Ok(block) => block,
            Err(err) => {
                self.status = Some(format!("{err:#}"));
                return;
            }
        };

        let fields = &block.fields;
        let mut inputs: [Input; FORM_FIELDS.len()] = Default::default();
        inputs[FIELD_HOST] = Input::new(fields.patterns.first().cloned().unwrap_or_default());
        inputs[FIELD_ALIASES] = Input::new(fields.patterns.iter().skip(1).join(", "));
        inputs[FIELD_HOSTNAME] = Input::new(fields.hostname.clone().unwrap_or_default());
        inputs[FIELD_USER] = Input::new(fields.user.clone().unwrap_or_default());
        inputs[FIELD_PORT] = Input::new(fields.port.clone().unwrap_or_default());

        let inherited = |own: &Option<String>, shown: &Option<String>| match (own, shown) {
            (None, Some(shown)) => Some(format!("{shown} (from other blocks)")),
            _ => None,
        };
        let mut hints: [Option<String>; FORM_FIELDS.len()] = Default::default();
        hints[FIELD_USER] = inherited(&fields.user, &host.user);
        hints[FIELD_PORT] = inherited(&fields.port, &host.port);
        if fields.hostname.is_none() && host.destination != host.name {
            hints[FIELD_HOSTNAME] = inherited(&None, &Some(host.destination.clone()));
        }

        self.form = Some(HostForm {
            kind: FormKind::Edit {
                original_patterns: block.fields.patterns.clone(),
                block_text: block.text,
                selected_name: host.name.clone(),
                span: span.clone(),
            },
            inputs,
            hints,
            focus: FIELD_HOST,
            target: Ok(span.file),
            error: None,
        });
    }

    fn on_form_key_press(&mut self, key: KeyEvent) -> AppKeyAction {
        #[allow(clippy::enum_glob_use)]
        use KeyCode::*;

        let Some(form) = &mut self.form else {
            return AppKeyAction::Continue;
        };

        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == Char('c') {
            return AppKeyAction::Stop;
        }

        match key.code {
            Esc => self.form = None,
            Tab | Down => form.focus = (form.focus + 1) % FORM_FIELDS.len(),
            BackTab | Up => {
                form.focus = (form.focus + FORM_FIELDS.len() - 1) % FORM_FIELDS.len();
            }
            Enter => self.submit_form(),
            _ => {
                form.inputs[form.focus].handle_event(&Event::Key(key));
            }
        }

        AppKeyAction::Ok
    }

    /// Checks the form and writes the host. On success the form closes and
    /// the new host is selected; otherwise the form shows the error.
    fn submit_form(&mut self) {
        let Some(form) = &self.form else {
            return;
        };

        let fields = form.fields();
        let result = form
            .target
            .clone()
            .map_err(anyhow::Error::msg)
            .and_then(|target| match &form.kind {
                FormKind::Add => {
                    self.check_host(&fields, &[])?;
                    writer::append_host(&target, &fields)?;
                    let name = fields.patterns[0].clone();
                    Ok((format!("Added {name} to {}", target.display()), name))
                }
                FormKind::Edit {
                    span,
                    block_text,
                    original_patterns,
                    selected_name,
                } => {
                    self.check_host(&fields, original_patterns)?;
                    writer::replace_host(span, block_text, &fields)?;
                    // Keep the edited row selected, unless it was renamed.
                    let name = if fields.patterns.contains(selected_name) {
                        selected_name.clone()
                    } else {
                        fields.patterns[0].clone()
                    };
                    Ok((format!("Updated {name} in {}", target.display()), name))
                }
            });

        match result {
            Ok((status, name)) => {
                self.form = None;
                self.reload_hosts();
                self.select_host(&name);
                self.status = Some(status);
            }
            Err(err) => {
                if let Some(form) = &mut self.form {
                    form.error = Some(format!("{err:#}"));
                }
            }
        }
    }

    /// Checks what the writer cannot know: that the names are usable on the
    /// command line and not already taken, and that the port is a port.
    /// Names in `original_patterns`, those the edited block already has, are
    /// kept as they are even when a new name could not be written that way.
    fn check_host(&self, fields: &HostFields, original_patterns: &[String]) -> Result<()> {
        if fields.patterns.is_empty() {
            anyhow::bail!("Host is required");
        }

        for (i, pattern) in fields.patterns.iter().enumerate() {
            if fields.patterns[..i].contains(pattern) {
                anyhow::bail!("{pattern} is listed twice");
            }
            if original_patterns.contains(pattern) {
                continue;
            }
            if pattern.contains(char::is_whitespace) {
                anyhow::bail!("{pattern:?} cannot contain spaces");
            }
            if pattern.contains(['*', '?', '!', ',']) {
                anyhow::bail!("{pattern:?} cannot contain *, ?, ! or commas");
            }
            let taken = self.hosts.non_filtered_iter().any(|host| {
                host.name == *pattern || host.aliases.split(", ").any(|alias| alias == pattern)
            });
            if taken {
                anyhow::bail!("A host named {pattern} already exists");
            }
        }

        if fields
            .hostname
            .as_ref()
            .is_some_and(|hostname| hostname.contains(char::is_whitespace))
        {
            anyhow::bail!("HostName cannot contain spaces");
        }

        if let Some(port) = &fields.port {
            if !port.parse::<u16>().is_ok_and(|port| port > 0) {
                anyhow::bail!("Port must be a number from 1 to 65535");
            }
        }

        Ok(())
    }

    /// Selects the host with this name, clearing the search if it hides it.
    fn select_host(&mut self, name: &str) {
        let position = |hosts: &Searchable<ssh::Host>| hosts.iter().position(|h| h.name == name);

        if position(&self.hosts).is_none() {
            self.search = Input::default();
            self.hosts.search("");
        }

        self.table_state
            .select(Some(position(&self.hosts).unwrap_or(0)));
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

impl HostForm {
    fn value(&self, field: usize) -> Option<String> {
        let value = self.inputs[field].value().trim();
        (!value.is_empty()).then(|| value.to_string())
    }

    fn fields(&self) -> HostFields {
        let mut patterns: Vec<String> = self.value(FIELD_HOST).into_iter().collect();
        // Only commas separate aliases: a name the block already has may
        // contain a space, and a new one is refused with a clear message.
        patterns.extend(
            self.inputs[FIELD_ALIASES]
                .value()
                .split(',')
                .map(str::trim)
                .filter(|alias| !alias.is_empty())
                .map(str::to_string),
        );

        HostFields {
            patterns,
            hostname: self.value(FIELD_HOSTNAME),
            user: self.value(FIELD_USER),
            port: self.value(FIELD_PORT),
        }
    }
}

/// The file new hosts are written to: the last configuration file given,
/// skipping the system-wide ones under /etc.
fn write_target(config: &AppConfig) -> Result<PathBuf, String> {
    let path = config
        .config_paths
        .iter()
        .rev()
        .map(|path| PathBuf::from(shellexpand::tilde(path).to_string()))
        .find(|path| !path.starts_with("/etc"))
        .ok_or("No user configuration file to add hosts to, pass one with -c/--config")?;

    // Write through symbolic links, as configuration files managed in a
    // dotfiles repository often are.
    Ok(std::fs::canonicalize(&path).unwrap_or(path))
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

    if app.form.is_some() {
        render_form(f, app, f.area());
        return;
    }

    let mut cursor_position = rects[0].as_position();
    cursor_position.x += u16::try_from(app.search.cursor()).unwrap_or_default() + 4;
    cursor_position.y += 1;

    f.set_cursor_position(cursor_position);
}

fn render_form(f: &mut Frame, app: &App, area: Rect) {
    const LABEL_WIDTH: u16 = 10;

    let Some(form) = &app.form else {
        return;
    };

    // Fields, a blank line, the target file and the error, inside the border.
    let height = u16::try_from(FORM_FIELDS.len()).unwrap_or_default() + 5;
    let width = min(area.width, 72);
    let popup = Rect {
        x: area.x + (area.width - width) / 2,
        y: area.y + area.height.saturating_sub(height) / 2,
        width,
        height: min(height, area.height),
    };

    let title = match form.kind {
        FormKind::Add => " New host ",
        FormKind::Edit { .. } => " Edit host ",
    };
    let block = Block::default()
        .title(title)
        .borders(Borders::ALL)
        .border_style(Style::new().fg(app.palette.c400))
        .border_type(BorderType::Rounded)
        .padding(Padding::horizontal(1));
    let inner = block.inner(popup);
    f.render_widget(Clear, popup);
    f.render_widget(block, popup);

    let rows = Layout::vertical(
        std::iter::repeat_n(Constraint::Length(1), FORM_FIELDS.len()).chain([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
        ]),
    )
    .split(inner);

    for (i, ((label, placeholder), input)) in FORM_FIELDS.iter().zip(&form.inputs).enumerate() {
        let placeholder = form.hints[i].as_deref().unwrap_or(placeholder);
        let [label_area, value_area] =
            Layout::horizontal([Constraint::Length(LABEL_WIDTH), Constraint::Min(1)])
                .areas(rows[i]);

        let label_style = if i == form.focus {
            Style::new()
                .fg(app.palette.c400)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::new()
        };
        f.render_widget(Paragraph::new(*label).style(label_style), label_area);

        let width = usize::from(value_area.width.saturating_sub(1));
        let scroll = input.visual_scroll(width);
        if input.value().is_empty() {
            f.render_widget(
                Paragraph::new(placeholder).style(Style::new().add_modifier(Modifier::DIM)),
                value_area,
            );
        } else {
            f.render_widget(
                Paragraph::new(input.value())
                    .scroll((0, u16::try_from(scroll).unwrap_or_default())),
                value_area,
            );
        }

        if i == form.focus {
            let cursor = input.visual_cursor().saturating_sub(scroll);
            f.set_cursor_position((
                value_area.x + u16::try_from(cursor).unwrap_or_default(),
                value_area.y,
            ));
        }
    }

    let n = FORM_FIELDS.len();
    let target = match &form.target {
        Ok(path) => format!("Saving to {}", path.display()),
        Err(_) => String::new(),
    };
    f.render_widget(
        Paragraph::new(target).style(Style::new().add_modifier(Modifier::DIM)),
        rows[n + 1],
    );

    let error = form
        .error
        .clone()
        .or_else(|| form.target.clone().err())
        .unwrap_or_default();
    f.render_widget(
        Paragraph::new(error).style(Style::new().fg(tailwind::RED.c400)),
        rows[n + 2],
    );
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

fn render_footer(f: &mut Frame, app: &mut App, area: Rect) {
    let text = match (&app.form, &app.status) {
        (Some(_), _) => FORM_INFO_TEXT,
        (None, Some(status)) => status.as_str(),
        (None, None) => INFO_TEXT,
    };

    let info_footer = Paragraph::new(Line::from(text)).centered().block(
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

    fn press(app: &mut App, code: KeyCode) {
        app.on_form_key_press(KeyEvent::new(code, KeyModifiers::NONE));
    }

    fn type_in_form(app: &mut App, text: &str) {
        for c in text.chars() {
            press(app, KeyCode::Char(c));
        }
    }

    fn open_form_with_ctrl_t(app: &mut App) {
        let ctrl_t = KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL);
        let action = app.on_key_press_ctrl(ctrl_t);
        assert!(action == AppKeyAction::Ok);
        assert!(app.form.is_some());
    }

    /// A config file in the temporary directory, removed with its backup on drop.
    struct TempConfig(PathBuf);

    impl TempConfig {
        fn new(name: &str, content: &str) -> Self {
            let path = std::env::temp_dir().join(format!("sshs_{}_ui_{name}", std::process::id()));
            std::fs::write(&path, content).unwrap();
            TempConfig(path)
        }

        fn app(&self) -> App {
            let mut config = test_config();
            config.config_paths = vec![
                "/etc/ssh/ssh_config".to_string(),
                self.0.to_string_lossy().into_owned(),
            ];
            App::new(&config).unwrap()
        }

        fn content(&self) -> String {
            std::fs::read_to_string(&self.0).unwrap()
        }
    }

    impl Drop for TempConfig {
        fn drop(&mut self) {
            std::fs::remove_file(&self.0).ok();
            std::fs::remove_file(writer::backup_path(&self.0)).ok();
        }
    }

    #[test]
    fn test_add_host_with_keyboard() {
        let file = TempConfig::new("add.conf", "Host existing\n  User x\n");
        let mut app = file.app();

        open_form_with_ctrl_t(&mut app);
        type_in_form(&mut app, "web");
        press(&mut app, KeyCode::Tab);
        type_in_form(&mut app, "w, www");
        press(&mut app, KeyCode::Tab);
        type_in_form(&mut app, "10.0.0.5");
        press(&mut app, KeyCode::Down);
        type_in_form(&mut app, "deploy");
        press(&mut app, KeyCode::Tab);
        type_in_form(&mut app, "2222");
        press(&mut app, KeyCode::Enter);

        assert!(app.form.is_none(), "form should close after saving");
        assert_eq!(
            file.content(),
            concat!(
                "Host existing\n  User x\n\n",
                "Host web w www\n  HostName 10.0.0.5\n  User deploy\n  Port 2222\n",
            )
        );

        let selected = &app.hosts[app.table_state.selected().unwrap()];
        assert_eq!(selected.name, "web");
        assert_eq!(selected.port.as_deref(), Some("2222"));
        assert!(app.status.as_deref().unwrap().starts_with("Added web to "));
    }

    #[test]
    fn test_add_form_prefills_host_from_search_and_clears_hiding_search() {
        let file = TempConfig::new("prefill.conf", "Host existing\n");
        let mut app = file.app();

        for c in "newbox".chars() {
            type_char(&mut app, c);
        }
        assert_eq!(app.hosts.len(), 0);

        app.open_add_form();
        assert_eq!(
            app.form.as_ref().unwrap().inputs[FIELD_HOST].value(),
            "newbox"
        );

        press(&mut app, KeyCode::Enter);
        assert!(app.form.is_none());
        assert_eq!(
            app.hosts[app.table_state.selected().unwrap()].name,
            "newbox"
        );

        // A host that does not match the search makes the search go away.
        app.open_add_form();
        press(&mut app, KeyCode::Backspace);
        press(&mut app, KeyCode::Backspace);
        press(&mut app, KeyCode::Backspace);
        type_in_form(&mut app, "other");
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.search.value(), "");
        assert_eq!(
            app.hosts[app.table_state.selected().unwrap()].name,
            "newother"
        );
    }

    #[test]
    fn test_add_form_rejects_invalid_input_without_writing() {
        let original = "Host existing\n  HostName e\nHost alias1 alias2\n  HostName e\n";
        let file = TempConfig::new("invalid.conf", original);

        for (host, aliases, port, expected) in [
            ("", "", "", "Host is required"),
            ("existing", "", "", "already exists"),
            ("new", "alias2", "", "already exists"),
            ("new", "a, a", "", "listed twice"),
            ("web*", "", "", "cannot contain"),
            ("new", "", "99999", "Port must be"),
            ("new", "", "ssh", "Port must be"),
        ] {
            let mut app = file.app();
            app.open_add_form();
            type_in_form(&mut app, host);
            press(&mut app, KeyCode::Tab);
            type_in_form(&mut app, aliases);
            press(&mut app, KeyCode::BackTab);
            press(&mut app, KeyCode::Up);
            type_in_form(&mut app, port);
            press(&mut app, KeyCode::Enter);

            let error = app
                .form
                .as_ref()
                .and_then(|f| f.error.clone())
                .unwrap_or_default();
            assert!(
                error.contains(expected),
                "{host:?}/{aliases:?}/{port:?}: got {error:?}"
            );
        }

        assert_eq!(file.content(), original);
    }

    #[test]
    fn test_escape_closes_form_without_quitting_or_writing() {
        let file = TempConfig::new("escape.conf", "Host existing\n");
        let mut app = file.app();

        app.open_add_form();
        type_in_form(&mut app, "web");
        let action = app.on_form_key_press(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

        assert!(action == AppKeyAction::Ok);
        assert!(app.form.is_none());
        assert_eq!(file.content(), "Host existing\n");
    }

    fn select(app: &mut App, name: &str) {
        let i = app.hosts.iter().position(|h| h.name == name).unwrap();
        app.table_state.select(Some(i));
    }

    fn open_edit_with_ctrl_o(app: &mut App) {
        let ctrl_o = KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL);
        assert!(app.on_key_press_ctrl(ctrl_o) == AppKeyAction::Ok);
    }

    fn form_values(app: &App) -> Vec<&str> {
        app.form
            .as_ref()
            .unwrap()
            .inputs
            .iter()
            .map(Input::value)
            .collect()
    }

    fn clear_field(app: &mut App) {
        app.on_form_key_press(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
    }

    #[test]
    fn test_edit_host_with_keyboard() {
        let file = TempConfig::new(
            "edit.conf",
            concat!(
                "Host *\n  User root\n\n",
                "# web servers\n",
                "Host web w # main\n",
                "  HostName 10.0.0.5\n",
                "  ForwardAgent yes\n",
                "\n",
                "Host db\n  Port 5432\n",
            ),
        );
        let mut app = file.app();

        select(&mut app, "web");
        open_edit_with_ctrl_o(&mut app);

        // The block's own settings, not the User inherited from `Host *`.
        assert_eq!(form_values(&app), ["web", "w", "10.0.0.5", "", ""]);
        let form = app.form.as_ref().unwrap();
        assert_eq!(
            form.hints[FIELD_USER].as_deref(),
            Some("root (from other blocks)")
        );

        press(&mut app, KeyCode::Tab);
        clear_field(&mut app);
        type_in_form(&mut app, "w, www");
        press(&mut app, KeyCode::Tab);
        clear_field(&mut app);
        type_in_form(&mut app, "10.0.0.6");
        press(&mut app, KeyCode::Tab);
        type_in_form(&mut app, "deploy");
        press(&mut app, KeyCode::Enter);

        assert!(
            app.form.is_none(),
            "{:?}",
            app.form.as_ref().map(|f| &f.error)
        );
        assert_eq!(
            file.content(),
            concat!(
                "Host *\n  User root\n\n",
                "# web servers\n",
                "Host web w www # main\n",
                "  HostName 10.0.0.6\n",
                "  ForwardAgent yes\n",
                "  User deploy\n",
                "\n",
                "Host db\n  Port 5432\n",
            )
        );

        let selected = &app.hosts[app.table_state.selected().unwrap()];
        assert_eq!(selected.name, "web");
        assert_eq!(selected.user.as_deref(), Some("deploy"));
        assert!(app
            .status
            .as_deref()
            .unwrap()
            .starts_with("Updated web in "));
    }

    #[test]
    fn test_edit_keeps_existing_names_and_selects_renamed_host() {
        let file = TempConfig::new("rename.conf", "Host \"my lab\" lab2\n  HostName 10.0.0.1\n");
        let mut app = file.app();

        select(&mut app, "my lab");
        open_edit_with_ctrl_o(&mut app);
        assert_eq!(form_values(&app), ["my lab", "lab2", "10.0.0.1", "", ""]);

        // "my lab" could not be added today, but it is already there.
        press(&mut app, KeyCode::Tab);
        type_in_form(&mut app, ", lab3");
        press(&mut app, KeyCode::Enter);
        assert!(
            app.form.is_none(),
            "{:?}",
            app.form.as_ref().map(|f| &f.error)
        );
        assert_eq!(
            file.content(),
            "Host \"my lab\" lab2 lab3\n  HostName 10.0.0.1\n"
        );

        // Renaming the host selects it under its new name.
        open_edit_with_ctrl_o(&mut app);
        clear_field(&mut app);
        type_in_form(&mut app, "lab");
        press(&mut app, KeyCode::Enter);
        assert!(
            app.form.is_none(),
            "{:?}",
            app.form.as_ref().map(|f| &f.error)
        );
        assert_eq!(file.content(), "Host lab lab2 lab3\n  HostName 10.0.0.1\n");
        assert_eq!(app.hosts[app.table_state.selected().unwrap()].name, "lab");
    }

    #[test]
    fn test_edit_rejects_names_of_other_hosts_and_new_bad_names() {
        let original = "Host a\n  HostName 1.1.1.1\nHost b\n  HostName 2.2.2.2\n";
        let file = TempConfig::new("edit_invalid.conf", original);

        for (aliases, expected) in [
            ("b", "already exists"),
            ("x y", "cannot contain spaces"),
            ("x*", "cannot contain"),
            ("a", "listed twice"),
        ] {
            let mut app = file.app();
            select(&mut app, "a");
            open_edit_with_ctrl_o(&mut app);
            press(&mut app, KeyCode::Tab);
            type_in_form(&mut app, aliases);
            press(&mut app, KeyCode::Enter);

            let error = app
                .form
                .as_ref()
                .and_then(|f| f.error.clone())
                .unwrap_or_default();
            assert!(error.contains(expected), "{aliases:?}: got {error:?}");
        }

        assert_eq!(file.content(), original);
    }

    #[test]
    fn test_edit_refuses_when_file_changed_since_loading() {
        let file = TempConfig::new("edit_stale.conf", "Host a\n  User x\n");
        let mut app = file.app();

        select(&mut app, "a");
        open_edit_with_ctrl_o(&mut app);
        std::fs::write(&file.0, "Host a\n  User changed\n").unwrap();

        press(&mut app, KeyCode::Tab);
        type_in_form(&mut app, "b");
        press(&mut app, KeyCode::Enter);

        let error = app.form.as_ref().unwrap().error.clone().unwrap();
        assert!(error.contains("ctrl+r"), "{error}");
        assert_eq!(file.content(), "Host a\n  User changed\n");
    }

    #[test]
    fn test_edit_of_merged_row_explains_instead_of_opening() {
        let file = TempConfig::new(
            "edit_merged.conf",
            "Host a\n  HostName h\nHost b\n  HostName h\n",
        );
        let mut app = file.app();

        select(&mut app, "a");
        open_edit_with_ctrl_o(&mut app);

        assert!(app.form.is_none());
        assert!(app.status.as_deref().unwrap().contains("cannot be edited"));
    }

    #[test]
    fn test_write_target_skips_system_config() {
        let mut config = test_config();
        config.config_paths = vec!["/tmp/a.conf".to_string(), "/etc/ssh/ssh_config".to_string()];
        assert_eq!(write_target(&config), Ok(PathBuf::from("/tmp/a.conf")));

        config.config_paths = vec!["/etc/ssh/ssh_config".to_string()];
        assert!(write_target(&config).is_err());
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
