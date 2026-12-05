//! `framerize harnesses`: the switching screen.
//!
//! One row per harness. The first row is all of them. Left and right pick a
//! side and it is applied at once; the status line says what happened.
//!
//!   ↑ ↓ or w s   move      ← → or a d   pick a side      Space   flip      q   quit
//!
//! A change takes effect the next time the tool is started.

use super::harness::{self, Harness, Mode};
use crossterm::event::{self, Event, KeyCode, KeyEventKind};
use crossterm::execute;
use crossterm::terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen};
use ratatui::backend::CrosstermBackend;
use ratatui::buffer::Buffer;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Span;
use ratatui::widgets::{Block, Borders, Paragraph, Widget};
use ratatui::Terminal;
use std::io::Stdout;

const FRAMERIZE: &str = "   Framerize  ";
const SUBSCRIPTION: &str = " Subscription ";
const NAME_WIDTH: u16 = 18;

/// The all-row comes first in what the screen shows.
fn with_all_row(rows: Vec<Harness>) -> Vec<Harness> {
    let mut all = vec![Harness { id: "all", name: "All harnesses", mode: Mode::Subscription, unavailable: None }];
    all.extend(rows);
    all
}

struct App {
    rows: Vec<Harness>,
    selected: usize,
    gateway: Option<bool>,
    status: String,
}

pub async fn run(url: String) -> Result<(), String> {
    use crossterm::tty::IsTty;
    if !std::io::stdin().is_tty() {
        return Err("no terminal for the screen. Run `framerize status` to see each harness, or `framerize setup` / `framerize uninstall` to switch".into());
    }
    let mut stdout: Stdout = std::io::stdout();
    enable_raw_mode().map_err(|e| format!("no terminal for the screen (run it in one): {e}"))?;
    execute!(stdout, EnterAlternateScreen).map_err(|e| e.to_string())?;
    let backend = CrosstermBackend::new(stdout);
    let mut term = Terminal::new(backend).map_err(|e| e.to_string())?;
    let mut app = App { rows: with_all_row(harness::snapshot()), selected: 0, gateway: None, status: String::new() };
    let out = tui_loop(&mut term, &mut app, &url).await;
    let _ = disable_raw_mode();
    let _ = execute!(term.backend_mut(), LeaveAlternateScreen);
    out
}

/// Apply a side to the focused row (to every switchable harness when the
/// all-row is focused) and say what happened.
fn flip(app: &mut App, url: &str, side: Option<Mode>) {
    let (start, end) = if app.selected == 0 { (1, app.rows.len()) } else { (app.selected, app.selected + 1) };
    let mut done = Vec::new();
    let mut failed = Vec::new();
    for harness in app.rows[start.min(app.rows.len())..end].iter() {
        if harness.unavailable.is_some() {
            continue;
        }
        let target = side.unwrap_or(if harness.mode == Mode::Framerize { Mode::Subscription } else { Mode::Framerize });
        if harness.mode == target {
            continue;
        }
        match harness::set(harness, target, url) {
            Ok(line) => done.push(line),
            Err(e) => failed.push(format!("{}: {e}", harness.name)),
        }
    }
    app.rows = with_all_row(harness::snapshot());
    if !failed.is_empty() {
        app.status = format!("FAILED  {}", failed.join("   |   "));
    } else if done.is_empty() {
        app.status = "nothing to change".into();
    } else {
        app.status = format!("{}   takes effect on the next launch", done.join("   ·   "));
    }
}

async fn tui_loop(term: &mut Terminal<CrosstermBackend<Stdout>>, app: &mut App, url: &str) -> Result<(), String> {
    let probe = url.to_string();
    let mut health = Some(tokio::spawn(async move { harness::gateway_up(&probe).await }));
    loop {
        if app.gateway.is_none() && health.as_ref().is_some_and(|h| h.is_finished()) {
            if let Some(handle) = health.take() {
                app.gateway = Some(handle.await.unwrap_or(false));
            }
        }
        draw(term, app)?;
        if !event::poll(std::time::Duration::from_millis(120)).map_err(|e| e.to_string())? {
            continue;
        }
        if let Event::Key(key) = event::read().map_err(|e| e.to_string())? {
            if key.kind == KeyEventKind::Release {
                continue;
            }
            match key.code {
                KeyCode::Char('q') | KeyCode::Esc => return Ok(()),
                KeyCode::Up | KeyCode::Char('w') => app.selected = app.selected.saturating_sub(1),
                KeyCode::Down | KeyCode::Char('s') => {
                    if app.selected + 1 < app.rows.len() {
                        app.selected += 1;
                    }
                }
                KeyCode::Right | KeyCode::Char('d') => flip(app, url, Some(Mode::Framerize)),
                KeyCode::Left | KeyCode::Char('a') => flip(app, url, Some(Mode::Subscription)),
                KeyCode::Char(' ') | KeyCode::Enter => flip(app, url, None),
                _ => {}
            }
        }
    }
}

fn draw<B: ratatui::backend::Backend>(term: &mut Terminal<B>, app: &App) -> Result<(), String> {
    term.draw(|f| ui(f, app)).map(|_| ()).map_err(|e| e.to_string())
}

fn ui(f: &mut ratatui::Frame, app: &App) {
    let title = match app.gateway {
        Some(true) => Span::styled(" Framerize · harnesses · gateway running ", Style::default().fg(Color::Green)),
        Some(false) => Span::styled(" Framerize · harnesses · GATEWAY NOT RUNNING: Framerize mode fails until it is started ", Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)),
        None => Span::raw(" Framerize · harnesses "),
    };
    let rows = app.rows.len().max(1) as u16;
    let parts = Layout::default()
        .constraints([Constraint::Length(rows + 2), Constraint::Length(1), Constraint::Length(1), Constraint::Length(1)])
        .split(f.area());
    let (list, status, keys) = (parts[0], parts[2], parts[3]);
    f.render_widget(Block::default().title(title).borders(Borders::ALL), list);

    let inner = Rect { x: list.x + 1, y: list.y + 1, width: list.width.saturating_sub(2), height: rows };
    let all_mode = all_mode(&app.rows);
    for (i, harness) in app.rows.iter().enumerate() {
        let shown = if i == 0 { Harness { mode: all_mode, ..harness.clone() } } else { harness.clone() };
        f.render_widget(
            SwitchRow { harness: &shown, focused: i == app.selected },
            Rect { x: inner.x, y: inner.y + i as u16, width: inner.width, height: 1 },
        );
    }

    f.render_widget(
        Paragraph::new(Span::styled(
            format!(" {}", app.status),
            Style::default().fg(if app.status.starts_with("FAILED") { Color::Red } else { Color::Gray }),
        )),
        status,
    );
    f.render_widget(
        Paragraph::new(Span::styled(
            " ↑↓ move   ←→ pick   Space flip   q quit ",
            Style::default().fg(Color::DarkGray),
        )),
        keys,
    );
}

/// The all-row is on Framerize only when every harness that can switch is on
/// it. A harness that cannot switch does not hold it back.
fn all_mode(rows: &[Harness]) -> Mode {
    let switchable = rows[1..].iter().filter(|h| h.unavailable.is_none());
    let total = switchable.clone().count();
    let on = switchable.filter(|h| h.mode == Mode::Framerize).count();
    if total > 0 && on == total { Mode::Framerize } else { Mode::Subscription }
}

/// One row: a name and a two-sided switch.
struct SwitchRow<'a> {
    harness: &'a Harness,
    focused: bool,
}

impl Widget for SwitchRow<'_> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        let [name, switch, note]: [Rect; 3] = Layout::horizontal([
            Constraint::Length(NAME_WIDTH),
            Constraint::Length((FRAMERIZE.len() + SUBSCRIPTION.len()) as u16),
            Constraint::Min(0),
        ])
        .areas(area);

        let unavailable = self.harness.unavailable.is_some();
        let focus = if self.focused { Modifier::BOLD } else { Modifier::empty() };
        let marker = if self.focused { "› " } else { "  " };
        buf.set_stringn(
            name.x,
            name.y,
            format!("{marker}{}", self.harness.name),
            name.width as usize,
            Style::default().fg(if unavailable { Color::DarkGray } else { Color::White }).add_modifier(focus),
        );

        let on = |color: Color| Style::default().fg(Color::Black).bg(color).add_modifier(Modifier::BOLD);
        let off = Style::default().fg(Color::DarkGray);
        let (left, right) = if unavailable {
            (off, off)
        } else if self.harness.mode == Mode::Framerize {
            (on(Color::Cyan), off)
        } else {
            (off, on(Color::Gray))
        };
        buf.set_stringn(switch.x, switch.y, FRAMERIZE, FRAMERIZE.len(), left);
        buf.set_stringn(switch.x + FRAMERIZE.len() as u16, switch.y, SUBSCRIPTION, SUBSCRIPTION.len(), right);

        if let Some(reason) = &self.harness.unavailable {
            buf.set_stringn(note.x, note.y, format!("  {reason}"), note.width as usize, Style::default().fg(Color::DarkGray));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;

    fn app() -> App {
        App {
            rows: with_all_row(vec![
                Harness { id: "claude", name: "Claude Code", mode: Mode::Framerize, unavailable: None },
                Harness { id: "codex", name: "Codex", mode: Mode::Subscription, unavailable: None },
                Harness { id: "antigravity", name: "Antigravity", mode: Mode::Subscription, unavailable: Some("needs a Gemini-format endpoint".into()) },
            ]),
            selected: 1,
            gateway: Some(true),
            status: "Claude Code → Framerize   takes effect on the next launch".into(),
        }
    }

    fn rendered(app: &App) -> String {
        let mut term = Terminal::new(TestBackend::new(120, 12)).unwrap();
        draw(&mut term, app).unwrap();
        let buf = term.backend().buffer().clone();
        (0..buf.area.height)
            .map(|y| (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn shows_every_harness_the_switch_and_the_keys() {
        let text = rendered(&app());
        for expected in ["All harnesses", "Claude Code", "Codex", "Antigravity", "Framerize", "Subscription", "gateway running", "q quit", "next launch"] {
            assert!(text.contains(expected), "missing {expected:?} in:\n{text}");
        }
    }

    #[test]
    fn gateway_down_and_failures_are_called_out() {
        let mut a = app();
        a.gateway = Some(false);
        a.status = "FAILED  Codex: nope".into();
        let text = rendered(&a);
        assert!(text.contains("GATEWAY NOT RUNNING"));
        assert!(text.contains("FAILED"));
    }

    #[test]
    fn the_all_row_is_on_framerize_only_when_every_switchable_harness_is() {
        let mut rows = app().rows;
        assert_eq!(all_mode(&rows), Mode::Subscription);
        rows[2].mode = Mode::Framerize;
        assert_eq!(all_mode(&rows), Mode::Framerize, "the harness that cannot switch does not hold it back");
        rows[1].mode = Mode::Subscription;
        assert_eq!(all_mode(&rows), Mode::Subscription);
        let text = rendered(&App { rows: rows.clone(), selected: 0, gateway: None, status: String::new() });
        assert!(text.contains("› All harnesses"));
    }

    #[test]
    fn a_harness_that_cannot_switch_reports_nothing_to_change() {
        let mut a = app();
        a.selected = 3;
        flip(&mut a, "", Some(Mode::Framerize));
        assert_eq!(a.status, "nothing to change");
    }
}
