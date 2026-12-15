//! How `fm tui` draws its state.

use super::app::{App, Mode, Tab};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize as _};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph, Tabs, Wrap};

const ACCENT: Color = Color::Cyan;

pub fn draw(frame: &mut Frame<'_>, app: &App) {
    let [tabs, search, body, status] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(3),
        Constraint::Min(5),
        Constraint::Length(1),
    ])
    .areas(frame.area());

    let outdated = app
        .installed
        .iter()
        .filter(|item| item.latest.is_some())
        .count();
    let titles = vec![
        Line::from(" Search "),
        Line::from(format!(
            " Installed {} ({outdated} outdated) ",
            app.installed.len()
        )),
    ];
    frame.render_widget(
        Tabs::new(titles)
            .select(usize::from(app.tab == Tab::Installed))
            .highlight_style(
                Style::new()
                    .fg(ACCENT)
                    .add_modifier(Modifier::BOLD | Modifier::REVERSED),
            )
            .divider("│"),
        tabs,
    );

    let typing = app.mode == Mode::Typing;
    let cursor = if typing { "▏" } else { "" };
    frame.render_widget(
        Paragraph::new(format!("{}{cursor}", app.query)).block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(if typing {
                    Style::new().fg(ACCENT)
                } else {
                    Style::new().dark_gray()
                })
                .title(format!(
                    " Search formulae and casks · {}{} matches ",
                    app.matches.len(),
                    if app.matches.len() == super::app::MAX_MATCHES {
                        "+"
                    } else {
                        ""
                    }
                )),
        ),
        search,
    );

    let [list, detail] =
        Layout::horizontal([Constraint::Percentage(55), Constraint::Percentage(45)]).areas(body);
    match app.tab {
        Tab::Search => draw_matches(frame, app, list),
        Tab::Installed => draw_installed(frame, app, list),
    }
    draw_detail(frame, app, detail);

    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(" ? keys ", Style::new().fg(Color::Black).bg(ACCENT)),
            Span::raw(" "),
            Span::raw(app.status.as_str()),
        ])),
        status,
    );

    match &app.mode {
        Mode::Confirm(pending) => popup(
            frame,
            " Confirm ",
            vec![
                Line::from(pending.prompt.as_str()).bold(),
                Line::from(""),
                Line::from(format!("Runs: fm {}", pending.args.join(" "))).dark_gray(),
                Line::from(""),
                Line::from(vec![
                    Span::styled("y", Style::new().fg(ACCENT).bold()),
                    Span::raw(" yes   "),
                    Span::styled("n", Style::new().fg(ACCENT).bold()),
                    Span::raw(" no"),
                ]),
            ],
        ),
        Mode::Help => popup(
            frame,
            " Keys ",
            [
                ("type, /", "search (Esc clears, Esc again quits)"),
                ("↑ ↓ j k PgUp PgDn g G", "move"),
                ("Tab", "search ⇄ installed"),
                ("Enter, i", "install the selected package"),
                ("u", "upgrade the selected package"),
                ("U", "upgrade every outdated package"),
                ("d, Delete", "uninstall the selected package"),
                ("p", "pin or unpin a formula"),
                ("r", "reload the installed packages"),
                ("q, Esc", "quit"),
            ]
            .into_iter()
            .map(|(keys, what)| {
                Line::from(vec![
                    Span::styled(format!("{keys:>22}  "), Style::new().fg(ACCENT).bold()),
                    Span::raw(what),
                ])
            })
            .collect(),
        ),
        Mode::Browse | Mode::Typing => {}
    }
}

/// The rows around the cursor that fit in `height`.
fn window(len: usize, cursor: usize, height: usize) -> std::ops::Range<usize> {
    let start = cursor
        .saturating_sub(height / 2)
        .min(len.saturating_sub(height));
    start..(start + height).min(len)
}

fn draw_matches(frame: &mut Frame<'_>, app: &App, area: Rect) {
    let height = area.height.saturating_sub(2) as usize;
    let rows = window(app.matches.len(), app.cursor[0], height);
    let first = rows.start;
    let items: Vec<ListItem<'_>> = rows
        .filter_map(|row| app.package(row))
        .map(|package| {
            let mark = if app.installed_as(package).is_some() {
                Span::styled("✔ ", Style::new().green())
            } else {
                Span::raw("  ")
            };
            let kind = if package.cask {
                Span::styled("cask ", Style::new().magenta())
            } else {
                Span::raw("     ")
            };
            ListItem::new(Line::from(vec![
                mark,
                kind,
                Span::styled(package.name.clone(), Style::new().bold()),
                Span::raw(" "),
                Span::styled(package.version.clone(), Style::new().dark_gray()),
            ]))
        })
        .collect();
    render_list(frame, area, items, app.cursor[0] - first, " Packages ");
}

fn draw_installed(frame: &mut Frame<'_>, app: &App, area: Rect) {
    let height = area.height.saturating_sub(2) as usize;
    let rows = window(app.installed.len(), app.cursor[1], height);
    let first = rows.start;
    let items: Vec<ListItem<'_>> = app.installed[rows]
        .iter()
        .map(|item| {
            let mut spans = vec![
                if item.pinned {
                    Span::styled("📌", Style::new())
                } else {
                    Span::raw("  ")
                },
                if item.cask {
                    Span::styled("cask ", Style::new().magenta())
                } else {
                    Span::raw("     ")
                },
                Span::styled(item.name.clone(), Style::new().bold()),
                Span::raw(" "),
                Span::styled(item.version.clone(), Style::new().dark_gray()),
            ];
            if let Some(latest) = &item.latest {
                spans.push(Span::styled(format!(" → {latest}"), Style::new().yellow()));
            }
            ListItem::new(Line::from(spans))
        })
        .collect();
    render_list(frame, area, items, app.cursor[1] - first, " Installed ");
}

fn render_list(
    frame: &mut Frame<'_>,
    area: Rect,
    items: Vec<ListItem<'_>>,
    selected: usize,
    title: &str,
) {
    let mut state = ListState::default().with_selected((!items.is_empty()).then_some(selected));
    frame.render_stateful_widget(
        List::new(items)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .title(title.to_owned()),
            )
            .highlight_style(
                Style::new()
                    .bg(Color::DarkGray)
                    .add_modifier(Modifier::BOLD),
            )
            .highlight_symbol("▶ "),
        area,
        &mut state,
    );
}

fn draw_detail(frame: &mut Frame<'_>, app: &App, area: Rect) {
    let label = |text: &'static str| Span::styled(format!("{text:<10}"), Style::new().dark_gray());
    let lines: Vec<Line<'_>> = match app.tab {
        Tab::Search => match app.selected_package() {
            Some(package) => {
                let installed = app.installed_as(package);
                vec![
                    Line::from(package.name.clone()).bold().fg(ACCENT),
                    Line::from(""),
                    Line::from(package.desc.clone()),
                    Line::from(""),
                    Line::from(vec![
                        label("Kind"),
                        Span::raw(if package.cask { "cask" } else { "formula" }),
                    ]),
                    Line::from(vec![label("Version"), Span::raw(package.version.clone())]),
                    Line::from(vec![
                        label("Installed"),
                        Span::raw(installed.map_or("no".to_owned(), |item| item.version.clone())),
                    ]),
                    Line::from(""),
                    Line::from(if installed.is_some() {
                        "Tab: manage it in the installed list"
                    } else {
                        "Enter: install"
                    })
                    .dark_gray(),
                ]
            }
            None => vec![Line::from("No package matches the search.").dark_gray()],
        },
        Tab::Installed => match app.selected_installed() {
            Some(item) => vec![
                Line::from(item.name.clone()).bold().fg(ACCENT),
                Line::from(""),
                Line::from(vec![
                    label("Kind"),
                    Span::raw(if item.cask { "cask" } else { "formula" }),
                ]),
                Line::from(vec![label("Installed"), Span::raw(item.version.clone())]),
                Line::from(vec![
                    label("Latest"),
                    Span::raw(
                        item.latest
                            .clone()
                            .unwrap_or_else(|| "up to date".to_owned()),
                    ),
                ]),
                Line::from(vec![
                    label("Pinned"),
                    Span::raw(if item.pinned { "yes" } else { "no" }),
                ]),
                Line::from(""),
                Line::from("u upgrade · d uninstall · p pin/unpin · U upgrade all").dark_gray(),
            ],
            None => vec![Line::from("Nothing is installed.").dark_gray()],
        },
    };
    frame.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: true })
            .block(Block::default().borders(Borders::ALL).title(" Details ")),
        area,
    );
}

fn popup(frame: &mut Frame<'_>, title: &str, lines: Vec<Line<'_>>) {
    let area = frame.area();
    let width = area.width.min(72);
    let height = (lines.len() as u16 + 2).min(area.height);
    let rect = Rect {
        x: area.x + (area.width - width) / 2,
        y: area.y + (area.height - height) / 2,
        width,
        height,
    };
    frame.render_widget(Clear, rect);
    frame.render_widget(
        Paragraph::new(lines).wrap(Wrap { trim: false }).block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::new().fg(ACCENT))
                .title(title.to_owned()),
        ),
        rect,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::app::{Installed, Package};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    #[test]
    fn draws_lists_details_and_popups() {
        let mut app = App::new(
            vec![Package {
                name: "jq".into(),
                cask: false,
                version: "1.8".into(),
                desc: "JSON processor".into(),
            }],
            vec![Installed {
                name: "jq".into(),
                cask: false,
                version: "1.7".into(),
                latest: Some("1.8".into()),
                pinned: false,
            }],
        );
        let mut terminal = Terminal::new(TestBackend::new(100, 20)).unwrap();
        terminal.draw(|frame| draw(frame, &app)).unwrap();
        let screen = format!("{:?}", terminal.backend().buffer());
        assert!(screen.contains("jq"), "{screen}");
        assert!(screen.contains("Installed 1 (1 outdated)"), "{screen}");
        app.mode = Mode::Help;
        terminal.draw(|frame| draw(frame, &app)).unwrap();
        assert!(format!("{:?}", terminal.backend().buffer()).contains("upgrade every outdated"));
        // A tiny terminal does not panic.
        let mut small = Terminal::new(TestBackend::new(10, 4)).unwrap();
        small.draw(|frame| draw(frame, &app)).unwrap();
    }

    #[test]
    fn the_window_follows_the_cursor() {
        assert_eq!(window(100, 0, 10), 0..10);
        assert_eq!(window(100, 50, 10), 45..55);
        assert_eq!(window(100, 99, 10), 90..100);
        assert_eq!(window(3, 2, 10), 0..3);
    }
}
