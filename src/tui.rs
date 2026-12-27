use crate::model::{
    bar_parts, format_compact_tokens, format_reset_countdown, ProviderSnapshot, ProviderStatus,
    UsageReport, UsageSeverity,
};
use crate::providers;
use anyhow::Result;
use chrono::{Local, Utc};
use crossterm::event::{self, Event, KeyCode, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph, Wrap};
use ratatui::{Frame, Terminal};
use std::io;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

struct TuiState {
    report: Option<UsageReport>,
    refreshing: bool,
    last_refresh: Instant,
    interval: Duration,
    detailed_bar: bool,
}

pub fn run(interval_secs: u64) -> Result<()> {
    let interval = Duration::from_secs(interval_secs.max(15));
    let (tx, rx) = mpsc::channel::<UsageReport>();

    // Trigger initial fetch immediately.
    spawn_fetch(tx.clone(), false);

    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    let mut state = TuiState {
        report: crate::cache::read_json(&crate::cache::last_report_cache_path())
            .ok()
            .flatten(),
        refreshing: true,
        last_refresh: Instant::now(),
        interval,
        detailed_bar: false,
    };

    let run_result = (|| -> Result<()> {
        loop {
            while let Ok(new_report) = rx.try_recv() {
                state.report = Some(new_report);
                state.refreshing = false;
                state.last_refresh = Instant::now();
            }

            if !state.refreshing && state.last_refresh.elapsed() >= state.interval {
                state.refreshing = true;
                spawn_fetch(tx.clone(), false);
            }

            terminal.draw(|f| draw_ui(f, &state))?;

            if event::poll(Duration::from_millis(200))? {
                if let Event::Key(key) = event::read()? {
                    match key.code {
                        KeyCode::Char('q') | KeyCode::Esc => break,
                        KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => break,
                        KeyCode::Char('r') => {
                            if !state.refreshing {
                                state.refreshing = true;
                                spawn_fetch(tx.clone(), true);
                            }
                        }
                        KeyCode::Char('d') => {
                            state.detailed_bar = !state.detailed_bar;
                        }
                        _ => {}
                    }
                }
            }
        }
        Ok(())
    })();

    disable_raw_mode()?;
    execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
    terminal.show_cursor()?;
    run_result
}

fn spawn_fetch(tx: mpsc::Sender<UsageReport>, force_live: bool) {
    thread::spawn(move || {
        let report = providers::collect_all(force_live);
        let _ = tx.send(report);
    });
}

fn severity_color(sev: UsageSeverity) -> Color {
    match sev {
        UsageSeverity::Low => Color::LightGreen,
        UsageSeverity::Medium => Color::Yellow,
        UsageSeverity::High => Color::LightRed,
    }
}

fn draw_ui(f: &mut Frame, state: &TuiState) {
    let root = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(10),
            Constraint::Length(2),
        ])
        .split(f.area());

    draw_header(f, root[0], state);

    if let Some(report) = &state.report {
        let inner_width = root[1].width.saturating_sub(2).max(1) as usize;
        let cards: Vec<_> = report
            .visible_providers()
            .map(|snap| (snap, provider_lines(snap)))
            .collect();
        // Size each card to its (wrapped) content; leftover space stays at the bottom.
        let constraints = cards
            .iter()
            .map(|(_, lines)| {
                let rows: usize = lines
                    .iter()
                    .map(|l| l.width().div_ceil(inner_width).max(1))
                    .sum();
                Constraint::Length(rows as u16 + 2)
            })
            .chain([Constraint::Fill(1)])
            .collect::<Vec<_>>();
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints(constraints)
            .split(root[1]);

        for ((snap, lines), area) in cards.into_iter().zip(chunks.iter()) {
            draw_provider_card(f, *area, snap, lines);
        }
    } else {
        let loading =
            Paragraph::new("Fetching live quota data…")
                .block(Block::default().borders(Borders::ALL).title("Loading"));
        f.render_widget(loading, root[1]);
    }

    draw_footer(f, root[2], state);
}

fn draw_header(f: &mut Frame, area: Rect, state: &TuiState) {
    let status = if state.refreshing {
        Span::styled(
            " REFRESHING… ",
            Style::default()
                .fg(Color::Black)
                .bg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        )
    } else {
        let next_in = state
            .interval
            .saturating_sub(state.last_refresh.elapsed())
            .as_secs();
        Span::styled(
            format!(" next refresh in {next_in}s "),
            Style::default().fg(Color::DarkGray),
        )
    };

    let preview = state
        .report
        .as_ref()
        .map(|r| r.menubar_title(state.detailed_bar))
        .unwrap_or_else(|| "AI …".to_string());

    let updated = state
        .report
        .as_ref()
        .map(|r| {
            r.generated_at
                .with_timezone(&Local)
                .format("%H:%M:%S")
                .to_string()
        })
        .unwrap_or_else(|| "--:--:--".to_string());

    let line = Line::from(vec![
        Span::styled(
            " AI Usage Tracker ",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(" │ "),
        Span::styled(
            preview,
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(format!(" │ Updated {updated} │ ")),
        status,
    ]);

    let block = Block::default().borders(Borders::ALL);
    f.render_widget(Paragraph::new(line).block(block), area);
}

fn provider_lines(snap: &ProviderSnapshot) -> Vec<Line<'static>> {
    let now = Utc::now();
    let mut lines: Vec<Line> = Vec::new();
    if let Some(err) = &snap.error {
        lines.push(Line::from(Span::styled(
            format!("Error: {err}"),
            Style::default().fg(Color::LightRed),
        )));
    }

    let mut last_group: Option<&str> = None;
    for b in &snap.buckets {
        if b.group.as_deref() != last_group {
            if let Some(g) = b.group.as_deref() {
                lines.push(Line::from(Span::styled(
                    g.to_string(),
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                )));
            }
            last_group = b.group.as_deref();
        }

        let sev = b.severity();
        let bar_color = severity_color(sev);
        let indent = if b.group.is_some() { "  " } else { "" };
        let (filled, empty) = bar_parts(b.used_pct, 20);
        let reset = format_reset_countdown(b.resets_at, now);

        lines.push(Line::from(vec![
            Span::raw(format!("{indent}{:<14} ", b.label)),
            Span::styled(filled, Style::default().fg(bar_color)),
            Span::styled(empty, Style::default().fg(Color::DarkGray)),
            Span::styled(
                format!(" {:>3}% used ", b.used_pct.round() as i64),
                Style::default().fg(bar_color).add_modifier(Modifier::BOLD),
            ),
            Span::styled(format!("({reset})"), Style::default().fg(Color::DarkGray)),
        ]));
    }

    if let Some(stats) = &snap.local_stats {
        let model = stats
            .latest_model
            .as_deref()
            .map(|m| format!(" · {m}"))
            .unwrap_or_default();
        lines.push(Line::from(Span::styled(
            format!(
                "Local JSONL: 5h {} msgs / {} tok · 7d {} msgs / {} tok{}",
                stats.window_5h_messages,
                format_compact_tokens(stats.window_5h_tokens),
                stats.window_7d_messages,
                format_compact_tokens(stats.window_7d_tokens),
                model
            ),
            Style::default().fg(Color::Gray),
        )));
    }

    if let Some(note) = &snap.note {
        lines.push(Line::from(Span::styled(
            note.clone(),
            Style::default().fg(Color::DarkGray),
        )));
    }

    lines
}

fn draw_provider_card(f: &mut Frame, area: Rect, snap: &ProviderSnapshot, lines: Vec<Line>) {
    let badge = match snap.status {
        ProviderStatus::Ok => "OK",
        ProviderStatus::Fallback => "CACHED",
        ProviderStatus::Unavailable | ProviderStatus::NotConfigured => "N/A",
        ProviderStatus::Error => "ERR",
    };

    // Border color reflects actual usage severity (green <50%, yellow 50-79%, red >=80% or error).
    let border_color = match snap.status {
        ProviderStatus::Error => Color::LightRed,
        ProviderStatus::Unavailable | ProviderStatus::NotConfigured => Color::DarkGray,
        _ => snap
            .headline_severity()
            .map(severity_color)
            .unwrap_or(Color::Yellow),
    };

    let mut title = format!(" {} ", snap.provider.display_name());
    if let Some(plan) = &snap.plan {
        title.push_str(&format!("({plan}) "));
    }
    title.push_str(&format!("[{badge}] — {} ", snap.source));

    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(border_color))
        .title(title);

    f.render_widget(
        Paragraph::new(lines).block(block).wrap(Wrap { trim: false }),
        area,
    );
}

fn draw_footer(f: &mut Frame, area: Rect, state: &TuiState) {
    let mode = if state.detailed_bar {
        "detailed"
    } else {
        "compact"
    };
    let footer = Paragraph::new(Line::from(vec![
        Span::styled(" [r] ", Style::default().fg(Color::Yellow)),
        Span::raw("Refresh now  "),
        Span::styled(" [d] ", Style::default().fg(Color::Yellow)),
        Span::raw(format!("Toggle bar mode ({mode})  ")),
        Span::styled(" [q] ", Style::default().fg(Color::Yellow)),
        Span::raw("Quit   "),
        Span::styled("█ <50% ", Style::default().fg(Color::LightGreen)),
        Span::styled("█ 50-79% ", Style::default().fg(Color::Yellow)),
        Span::styled("█ ≥80% used", Style::default().fg(Color::LightRed)),
    ]));
    f.render_widget(footer, area);
}
