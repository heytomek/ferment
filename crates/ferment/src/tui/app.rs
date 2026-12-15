//! The state of `fm tui` and how each key changes it. Pure: no terminal and
//! no file access, so the tests drive it key by key.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

/// One formula or cask of the package index.
#[derive(Clone, Debug)]
pub struct Package {
    pub name: String,
    pub cask: bool,
    pub version: String,
    pub desc: String,
}

/// One installed formula or cask.
#[derive(Clone, Debug)]
pub struct Installed {
    /// `user/repo/name` for tap packages, so commands resolve them.
    pub name: String,
    pub cask: bool,
    pub version: String,
    /// The newer version, when it is outdated.
    pub latest: Option<String>,
    pub pinned: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tab {
    Search,
    Installed,
}

/// A change that waits for `y`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pending {
    pub prompt: String,
    pub args: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Mode {
    Browse,
    /// Keys go to the search text.
    Typing,
    Confirm(Pending),
    Help,
}

/// What the terminal loop must do after a key.
#[derive(Debug, PartialEq, Eq)]
pub enum Effect {
    None,
    Quit,
    /// Leave the interface, run `fm <args>`, then come back and reload.
    Run(Vec<String>),
    /// Read the installed packages again.
    Reload,
}

/// The most search results kept; a longer list is not useful on a screen.
pub const MAX_MATCHES: usize = 500;

pub struct App {
    pub tab: Tab,
    pub mode: Mode,
    pub query: String,
    catalog: Vec<Package>,
    /// Indices into `catalog`, best match first.
    pub matches: Vec<usize>,
    pub installed: Vec<Installed>,
    /// The selected row of each tab.
    pub cursor: [usize; 2],
    /// One line under the lists: the last result or a hint.
    pub status: String,
}

impl App {
    pub fn new(catalog: Vec<Package>, installed: Vec<Installed>) -> App {
        let outdated = installed
            .iter()
            .filter(|item| item.latest.is_some())
            .count();
        let mut app = App {
            tab: Tab::Search,
            mode: Mode::Typing,
            query: String::new(),
            catalog,
            matches: Vec::new(),
            installed,
            cursor: [0, 0],
            status: format!(
                "Type to search. Tab: installed packages ({outdated} outdated). ?: keys. Esc: quit"
            ),
        };
        app.refilter();
        app
    }

    pub fn package(&self, row: usize) -> Option<&Package> {
        self.matches.get(row).map(|&index| &self.catalog[index])
    }

    pub fn selected_package(&self) -> Option<&Package> {
        self.package(self.cursor[0])
    }

    pub fn selected_installed(&self) -> Option<&Installed> {
        self.installed.get(self.cursor[1])
    }

    /// The installed entry of a catalog package, if any.
    pub fn installed_as(&self, package: &Package) -> Option<&Installed> {
        self.installed.iter().find(|item| {
            item.cask == package.cask && item.name.rsplit('/').next() == Some(package.name.as_str())
        })
    }

    pub fn set_installed(&mut self, installed: Vec<Installed>) {
        self.installed = installed;
        self.cursor[1] = self.cursor[1].min(self.installed.len().saturating_sub(1));
    }

    fn rows(&self) -> usize {
        match self.tab {
            Tab::Search => self.matches.len(),
            Tab::Installed => self.installed.len(),
        }
    }

    fn tab_index(&self) -> usize {
        usize::from(self.tab == Tab::Installed)
    }

    /// Rank names before descriptions: exact, prefix, inside the name, and
    /// then inside the description.
    fn refilter(&mut self) {
        let query = self.query.to_lowercase();
        let mut ranked: Vec<(u8, usize)> = self
            .catalog
            .iter()
            .enumerate()
            .filter_map(|(index, package)| {
                let name = package.name.to_lowercase();
                let rank = if query.is_empty() {
                    3
                } else if name == query {
                    0
                } else if name.starts_with(&query) {
                    1
                } else if name.contains(&query) {
                    2
                } else if package.desc.to_lowercase().contains(&query) {
                    3
                } else {
                    return None;
                };
                Some((rank, index))
            })
            .collect();
        ranked.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| {
                    self.catalog[a.1]
                        .name
                        .len()
                        .cmp(&self.catalog[b.1].name.len())
                })
                .then_with(|| self.catalog[a.1].name.cmp(&self.catalog[b.1].name))
        });
        ranked.truncate(MAX_MATCHES);
        self.matches = ranked.into_iter().map(|(_, index)| index).collect();
        self.cursor[0] = 0;
    }

    fn command(verb: &str, cask: bool, name: &str) -> Vec<String> {
        let mut args = vec![verb.to_owned()];
        if cask {
            args.push("--cask".to_owned());
        }
        args.push(name.to_owned());
        args
    }

    fn confirm(&mut self, prompt: String, args: Vec<String>) {
        self.mode = Mode::Confirm(Pending { prompt, args });
    }

    fn move_cursor(&mut self, by: isize) {
        let rows = self.rows();
        let cursor = &mut self.cursor[self.tab_index()];
        *cursor = if rows == 0 {
            0
        } else {
            cursor.saturating_add_signed(by).min(rows - 1)
        };
    }

    pub fn update(&mut self, key: KeyEvent) -> Effect {
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            return Effect::Quit;
        }
        match self.mode.clone() {
            Mode::Help => {
                self.mode = Mode::Browse;
                Effect::None
            }
            Mode::Confirm(pending) => {
                self.mode = Mode::Browse;
                if matches!(key.code, KeyCode::Char('y') | KeyCode::Enter) {
                    Effect::Run(pending.args)
                } else {
                    self.status = "Cancelled.".to_owned();
                    Effect::None
                }
            }
            Mode::Typing => self.typing(key),
            Mode::Browse => self.browse(key),
        }
    }

    fn typing(&mut self, key: KeyEvent) -> Effect {
        match key.code {
            KeyCode::Esc if self.query.is_empty() => return Effect::Quit,
            KeyCode::Esc => {
                self.query.clear();
                self.refilter();
            }
            KeyCode::Char(c) => {
                self.query.push(c);
                self.refilter();
            }
            KeyCode::Backspace => {
                self.query.pop();
                self.refilter();
            }
            KeyCode::Enter => return self.install_selected(),
            KeyCode::Down | KeyCode::Up | KeyCode::Tab => {
                self.mode = Mode::Browse;
                return self.browse(key);
            }
            _ => {}
        }
        Effect::None
    }

    fn install_selected(&mut self) -> Effect {
        let Some(package) = self.selected_package().cloned() else {
            self.status = "Nothing matches the search.".to_owned();
            return Effect::None;
        };
        if self.installed_as(&package).is_some() {
            self.status = format!(
                "{} is installed. Tab: installed packages, to upgrade or uninstall it.",
                package.name
            );
            return Effect::None;
        }
        let kind = if package.cask { "cask" } else { "formula" };
        self.confirm(
            format!("Install the {kind} {} {}?", package.name, package.version),
            App::command("install", package.cask, &package.name),
        );
        Effect::None
    }

    fn browse(&mut self, key: KeyEvent) -> Effect {
        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => return Effect::Quit,
            KeyCode::Tab | KeyCode::BackTab => {
                self.tab = match self.tab {
                    Tab::Search => Tab::Installed,
                    Tab::Installed => Tab::Search,
                };
            }
            KeyCode::Char('/') => {
                self.tab = Tab::Search;
                self.mode = Mode::Typing;
            }
            KeyCode::Char('?') => self.mode = Mode::Help,
            KeyCode::Down | KeyCode::Char('j') => self.move_cursor(1),
            KeyCode::Up | KeyCode::Char('k') => self.move_cursor(-1),
            KeyCode::PageDown => self.move_cursor(10),
            KeyCode::PageUp => self.move_cursor(-10),
            KeyCode::Home | KeyCode::Char('g') => self.cursor[self.tab_index()] = 0,
            KeyCode::End | KeyCode::Char('G') => self.move_cursor(isize::MAX),
            KeyCode::Char('r') => return Effect::Reload,
            _ if self.tab == Tab::Search => {
                if matches!(key.code, KeyCode::Enter | KeyCode::Char('i')) {
                    return self.install_selected();
                }
            }
            _ => return self.installed_key(key),
        }
        Effect::None
    }

    fn installed_key(&mut self, key: KeyEvent) -> Effect {
        if key.code == KeyCode::Char('U') {
            let outdated = self
                .installed
                .iter()
                .filter(|item| item.latest.is_some())
                .count();
            if outdated == 0 {
                self.status = "Everything is up to date.".to_owned();
            } else {
                self.confirm(
                    format!("Upgrade all {outdated} outdated packages?"),
                    vec!["upgrade".to_owned()],
                );
            }
            return Effect::None;
        }
        let Some(item) = self.selected_installed().cloned() else {
            return Effect::None;
        };
        match key.code {
            KeyCode::Char('u') => match &item.latest {
                Some(latest) if !item.pinned => self.confirm(
                    format!("Upgrade {} {} to {latest}?", item.name, item.version),
                    App::command("upgrade", item.cask, &item.name),
                ),
                Some(_) => {
                    self.status = format!("{} is pinned. p: unpin it first.", item.name);
                }
                None => self.status = format!("{} is up to date.", item.name),
            },
            KeyCode::Char('d') | KeyCode::Delete => self.confirm(
                format!("Uninstall {} {}?", item.name, item.version),
                App::command("uninstall", item.cask, &item.name),
            ),
            KeyCode::Char('p') if item.cask => {
                self.status = "Casks cannot be pinned.".to_owned();
            }
            KeyCode::Char('p') => {
                let verb = if item.pinned { "unpin" } else { "pin" };
                return Effect::Run(vec![verb.to_owned(), item.name.clone()]);
            }
            _ => {}
        }
        Effect::None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn type_text(app: &mut App, text: &str) {
        for c in text.chars() {
            app.update(key(KeyCode::Char(c)));
        }
    }

    fn app() -> App {
        let package = |name: &str, cask: bool, desc: &str| Package {
            name: name.to_owned(),
            cask,
            version: "1.0".to_owned(),
            desc: desc.to_owned(),
        };
        App::new(
            vec![
                package("jq", false, "JSON processor"),
                package("jql", false, "JSON query language"),
                package("gojq", false, "Pure Go jq"),
                package("firefox", true, "Web browser"),
                package("wget", false, "Internet file retriever"),
            ],
            vec![
                Installed {
                    name: "wget".to_owned(),
                    cask: false,
                    version: "1.0".to_owned(),
                    latest: Some("1.1".to_owned()),
                    pinned: false,
                },
                Installed {
                    name: "user/tap/tool".to_owned(),
                    cask: false,
                    version: "2.0".to_owned(),
                    latest: None,
                    pinned: true,
                },
            ],
        )
    }

    #[test]
    fn search_ranks_names_before_descriptions() {
        let mut app = app();
        type_text(&mut app, "jq");
        let names: Vec<&str> = (0..app.matches.len())
            .filter_map(|row| app.package(row))
            .map(|package| package.name.as_str())
            .collect();
        assert_eq!(names, ["jq", "jql", "gojq"]);
        type_text(&mut app, "zzz");
        assert!(app.matches.is_empty());
        assert_eq!(app.update(key(KeyCode::Enter)), Effect::None);
        assert!(app.status.contains("Nothing matches"));
    }

    #[test]
    fn install_asks_first_and_runs_fm_install() {
        let mut app = app();
        type_text(&mut app, "firefox");
        app.update(key(KeyCode::Enter));
        assert!(matches!(app.mode, Mode::Confirm(_)));
        assert_eq!(
            app.update(key(KeyCode::Char('y'))),
            Effect::Run(vec!["install".into(), "--cask".into(), "firefox".into()])
        );
        type_text(&mut app, "/");
        app.update(key(KeyCode::Backspace));
        // `n` cancels.
        app.update(key(KeyCode::Enter));
        assert_eq!(app.update(key(KeyCode::Char('n'))), Effect::None);
        assert_eq!(app.status, "Cancelled.");
    }

    #[test]
    fn installed_packages_are_not_installed_again() {
        let mut app = app();
        type_text(&mut app, "wget");
        app.update(key(KeyCode::Enter));
        assert_eq!(app.mode, Mode::Typing);
        assert!(app.status.contains("wget is installed"));
    }

    #[test]
    fn installed_tab_upgrades_uninstalls_and_pins() {
        let mut app = app();
        app.update(key(KeyCode::Tab));
        assert_eq!(app.tab, Tab::Installed);
        app.update(key(KeyCode::Char('u')));
        assert_eq!(
            app.update(key(KeyCode::Char('y'))),
            Effect::Run(vec!["upgrade".into(), "wget".into()])
        );
        app.update(key(KeyCode::Char('U')));
        assert_eq!(
            app.update(key(KeyCode::Enter)),
            Effect::Run(vec!["upgrade".into()])
        );
        app.update(key(KeyCode::Down));
        // A pinned package is not upgraded; p unpins it, by its full name.
        app.update(key(KeyCode::Char('u')));
        assert!(app.status.contains("up to date") || app.status.contains("pinned"));
        assert_eq!(
            app.update(key(KeyCode::Char('p'))),
            Effect::Run(vec!["unpin".into(), "user/tap/tool".into()])
        );
        app.update(key(KeyCode::Char('d')));
        assert_eq!(
            app.update(key(KeyCode::Char('y'))),
            Effect::Run(vec!["uninstall".into(), "user/tap/tool".into()])
        );
        // The cursor stays inside the list.
        app.update(key(KeyCode::End));
        app.update(key(KeyCode::Down));
        assert_eq!(app.cursor[1], 1);
    }

    #[test]
    fn escape_clears_the_search_then_quits() {
        let mut app = app();
        type_text(&mut app, "jq");
        assert_eq!(app.update(key(KeyCode::Esc)), Effect::None);
        assert!(app.query.is_empty());
        assert_eq!(app.update(key(KeyCode::Esc)), Effect::Quit);
    }
}
