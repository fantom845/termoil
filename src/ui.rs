use crate::{pty::Pane, App, Confirm};
use ratatui::{
    prelude::*,
    style::Modifier,
    widgets::{Block, Borders, Paragraph},
};
use std::f32::consts::TAU;
use std::panic::{self, AssertUnwindSafe};
use std::time::Instant;

const VERSION: &str = env!("CARGO_PKG_VERSION");
const CYAN: Color = Color::Rgb(80, 210, 255);
const BG: Color = Color::Rgb(20, 15, 30);
const BAR_BG: Color = Color::Rgb(14, 11, 24);
const DIM: Color = Color::Rgb(50, 45, 70);
const MUTED: Color = Color::Rgb(130, 125, 150);
const WORKING: Color = Color::Rgb(120, 220, 140);
const ALERT: Color = Color::Rgb(255, 80, 80);
const ALERT_DIM: Color = Color::Rgb(80, 30, 30);
const ALERT_CYCLE_TICKS: u64 = 90;
const BRANCH: Color = Color::Rgb(200, 160, 255);
const BRANCH_MAX: usize = 24;

fn hints(app: &App) -> String {
    format!(
        "Enter attach · 1-9 attach pane · {} detach · g next waiting · n new · , rename · x close · r restart · a dismiss · q leave · Q stop",
        app.config.detach.label()
    )
}

fn age(since: Instant) -> String {
    match since.elapsed().as_secs() {
        s if s < 60 => format!("{s}s"),
        s if s < 3600 => format!("{}m", s / 60),
        s => format!("{}h", s / 3600),
    }
}

fn mix_channel(a: u8, b: u8, t: f32) -> u8 {
    let t = t.clamp(0.0, 1.0);
    ((a as f32) + ((b as f32) - (a as f32)) * t).round() as u8
}

fn blend_rgb(from: Color, to: Color, t: f32) -> Color {
    match (from, to) {
        (Color::Rgb(fr, fg, fb), Color::Rgb(tr, tg, tb)) => Color::Rgb(
            mix_channel(fr, tr, t),
            mix_channel(fg, tg, t),
            mix_channel(fb, tb, t),
        ),
        _ => to,
    }
}

fn attention_pulse(tick: u64) -> f32 {
    let phase = (tick % ALERT_CYCLE_TICKS) as f32 / ALERT_CYCLE_TICKS as f32;
    0.5 - 0.5 * (TAU * phase).cos()
}

fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

pub fn grid_dimensions(count: usize) -> (usize, usize) {
    let count = count.max(1);
    let cols = count.isqrt() + usize::from(count.isqrt().pow(2) < count);
    (count.div_ceil(cols), cols)
}

pub fn panes_region(area: Rect) -> Rect {
    Rect::new(
        area.x,
        area.y.saturating_add(1),
        area.width,
        area.height.saturating_sub(2),
    )
}

pub fn compute_pane_areas(area: Rect, count: usize) -> Vec<Rect> {
    if count == 0 {
        return vec![];
    }
    let (rows, cols) = grid_dimensions(count);
    let row_constraints: Vec<Constraint> = (0..rows)
        .map(|_| Constraint::Ratio(1, rows as u32))
        .collect();
    let row_areas = Layout::default()
        .direction(Direction::Vertical)
        .constraints(row_constraints)
        .split(area);

    let mut areas = Vec::new();
    let mut idx = 0;
    for r in 0..rows {
        let remaining = count - idx;
        let items_this_row = if r == rows - 1 {
            remaining
        } else {
            cols.min(remaining)
        };

        let col_constraints: Vec<Constraint> = (0..items_this_row)
            .map(|_| Constraint::Ratio(1, items_this_row as u32))
            .collect();

        let col_areas = Layout::default()
            .direction(Direction::Horizontal)
            .constraints(col_constraints)
            .split(row_areas[r]);

        for c in 0..items_this_row {
            areas.push(col_areas[c]);
            idx += 1;
        }
    }
    areas
}

pub fn draw(frame: &mut Frame, app: &App) {
    let area = frame.area();
    frame.render_widget(Block::default().style(Style::default().bg(BG)), area);
    if area.height == 0 {
        return;
    }
    draw_header(frame, app, Rect::new(area.x, area.y, area.width, 1));
    let region = panes_region(area);
    if app.panes.is_empty() {
        draw_empty(frame, app, region);
    } else {
        draw_panes(frame, app, region);
    }
    if area.height >= 2 {
        draw_footer(
            frame,
            app,
            Rect::new(area.x, area.bottom() - 1, area.width, 1),
        );
    }
}

fn draw_header(frame: &mut Frame, app: &App, area: Rect) {
    let queue = app.attention_queue();
    let mut spans = vec![
        Span::styled(
            " termoil ",
            Style::default()
                .fg(BAR_BG)
                .bg(CYAN)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(format!(" v{VERSION} "), Style::default().fg(MUTED)),
        Span::styled(
            format!(
                " {} pane{} ",
                app.panes.len(),
                if app.panes.len() == 1 { "" } else { "s" }
            ),
            Style::default().fg(CYAN),
        ),
    ];
    if let Some(next) = queue.first() {
        spans.push(Span::styled(
            format!(" {} waiting · next: {} ", queue.len(), next + 1),
            Style::default().fg(ALERT).add_modifier(Modifier::BOLD),
        ));
    } else if !app.panes.is_empty() {
        spans.push(Span::styled(
            " no pane is waiting ",
            Style::default().fg(MUTED),
        ));
    }
    frame.render_widget(
        Paragraph::new(Line::from(spans)).style(Style::default().bg(BAR_BG)),
        area,
    );
}

fn draw_footer(frame: &mut Frame, app: &App, area: Rect) {
    let line = if let Some(buffer) = app.renaming() {
        Line::from(vec![
            Span::styled(
                format!(" Name for pane {}: ", app.selected + 1),
                Style::default().fg(CYAN).add_modifier(Modifier::BOLD),
            ),
            Span::styled(format!("{buffer}▏"), Style::default().fg(Color::White)),
            Span::styled(
                "  Enter saves · Esc cancels · empty name clears ",
                Style::default().fg(MUTED),
            ),
        ])
    } else if let Some(what) = app.pending_confirm() {
        let n = app.selected + 1;
        let text = match what {
            Confirm::Stop => format!(
                " Press Q again to stop termoil. This stops {} running pane{}. ",
                app.live_pane_count(),
                if app.live_pane_count() == 1 { "" } else { "s" }
            ),
            Confirm::Close => {
                format!(" Press x again to close pane {n} and stop what runs in it. ")
            }
            Confirm::Restart => {
                format!(" Press r again to restart pane {n} and stop what runs in it. ")
            }
        };
        Line::from(Span::styled(
            text,
            Style::default()
                .fg(BAR_BG)
                .bg(ALERT)
                .add_modifier(Modifier::BOLD),
        ))
    } else if let Some(message) = app.message() {
        Line::from(Span::styled(
            format!(" {message} "),
            Style::default().fg(CYAN),
        ))
    } else {
        Line::from(Span::styled(
            format!(" {} ", hints(app)),
            Style::default().fg(MUTED),
        ))
    };
    frame.render_widget(
        Paragraph::new(line).style(Style::default().bg(BAR_BG)),
        area,
    );
}

fn draw_empty(frame: &mut Frame, app: &App, area: Rect) {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(DIM))
        .style(Style::default().bg(BG));
    let text = vec![
        Line::from(""),
        Line::from(Span::styled(
            "No panes yet",
            Style::default().fg(CYAN).add_modifier(Modifier::BOLD),
        )),
        Line::from(""),
        Line::from(Span::styled(
            "Press n to start a shell, then run an agent in it.",
            Style::default().fg(MUTED),
        )),
        Line::from(Span::styled(
            format!(
                "Press Enter to attach to a pane. Press {} to come back.",
                app.config.detach.label()
            ),
            Style::default().fg(MUTED),
        )),
    ];
    frame.render_widget(
        Paragraph::new(text)
            .alignment(Alignment::Center)
            .block(block),
        area,
    );
}

fn draw_panes(frame: &mut Frame, app: &App, area: Rect) {
    let pane_areas = compute_pane_areas(area, app.panes.len());
    let pulse = attention_pulse(app.tick);

    for (i, pane) in app.panes.iter().enumerate() {
        let pane_area = pane_areas[i];
        let is_selected = i == app.selected;
        let waiting = app.attention.get(i).copied().unwrap_or(false);

        let border_color = if waiting && is_selected {
            blend_rgb(CYAN, ALERT, 0.2 + 0.8 * pulse)
        } else if waiting {
            blend_rgb(ALERT_DIM, ALERT, pulse)
        } else if is_selected {
            CYAN
        } else {
            DIM
        };

        let status = app.pane_status(i);
        let mut parts: Vec<String> = status
            .agent
            .map(|a| a.name().to_string())
            .into_iter()
            .collect();
        parts.push(match (status.state, status.reason) {
            ("exited", code) => format!("exited {} · r restarts", code.unwrap_or_default()),
            (state, Some(reason)) => format!("{}: {reason}", state.replace('_', " ")),
            (state, None) => state.replace('_', " "),
        });
        if let Some(since) = status.since {
            parts.push(age(since));
        }
        let state = parts.join(" · ");
        let state_color = if waiting {
            ALERT
        } else if status.state == "working" {
            WORKING
        } else {
            MUTED
        };
        let width = usize::from(pane_area.width.saturating_sub(4));
        let state = truncate(&state, width / 2);
        let free = width.saturating_sub(state.chars().count() + 6);
        let branch = pane
            .branch()
            .map(|b| truncate(b, BRANCH_MAX.min(free / 2)))
            .unwrap_or_default();
        let label_width = free.saturating_sub(branch.chars().count() + 1);
        let label = truncate(&pane.display_name(), label_width);
        let title_style = if is_selected {
            Style::default().fg(CYAN).add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(MUTED)
        };

        let block = Block::default()
            .title(Line::from(vec![
                Span::styled(format!(" {} ", i + 1), title_style),
                Span::styled(format!("{label} "), title_style),
                Span::styled(
                    if branch.is_empty() {
                        String::new()
                    } else {
                        format!("{branch} ")
                    },
                    Style::default().fg(BRANCH),
                ),
            ]))
            .title(
                Line::from(Span::styled(
                    format!(" {state} "),
                    Style::default().fg(state_color),
                ))
                .right_aligned(),
            )
            .borders(Borders::ALL)
            .border_style(Style::default().fg(border_color))
            .style(Style::default().bg(BG));

        frame.render_widget(block, pane_area);
        let _ = panic::catch_unwind(AssertUnwindSafe(|| {
            render_pane_cells(frame, pane, pane_area)
        }));
    }
}

fn pane_inner_area(area: Rect) -> Rect {
    Rect::new(
        area.x.saturating_add(1),
        area.y.saturating_add(1),
        area.width.saturating_sub(2),
        area.height.saturating_sub(2),
    )
}

fn vt_color_to_tui(color: vt100::Color) -> Color {
    match color {
        vt100::Color::Default => Color::Reset,
        vt100::Color::Idx(idx) => match idx {
            0 => Color::Black,
            1 => Color::Red,
            2 => Color::Green,
            3 => Color::Yellow,
            4 => Color::Blue,
            5 => Color::Magenta,
            6 => Color::Cyan,
            7 => Color::Gray,
            8 => Color::DarkGray,
            9 => Color::LightRed,
            10 => Color::LightGreen,
            11 => Color::LightYellow,
            12 => Color::LightBlue,
            13 => Color::LightMagenta,
            14 => Color::LightCyan,
            15 => Color::White,
            _ => Color::Indexed(idx),
        },
        vt100::Color::Rgb(r, g, b) => Color::Rgb(r, g, b),
    }
}

fn vt_cell_style(cell: &vt100::Cell) -> Style {
    let mut style = Style::default()
        .fg(vt_color_to_tui(cell.fgcolor()))
        .bg(vt_color_to_tui(cell.bgcolor()));

    let mut modifier = Modifier::empty();
    if cell.bold() {
        modifier.insert(Modifier::BOLD);
    }
    if cell.italic() {
        modifier.insert(Modifier::ITALIC);
    }
    if cell.underline() {
        modifier.insert(Modifier::UNDERLINED);
    }
    if cell.inverse() {
        modifier.insert(Modifier::REVERSED);
    }
    if !modifier.is_empty() {
        style = style.add_modifier(modifier);
    }

    style
}

fn render_pane_cells(frame: &mut Frame, pane: &Pane, area: Rect) {
    let inner = pane_inner_area(area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let buffer = frame.buffer_mut();
    for y in 0..inner.height {
        for x in 0..inner.width {
            let cell = &mut buffer[(inner.x + x, inner.y + y)];
            if let Some(src) = pane.cell(y, x) {
                if src.is_wide_continuation() {
                    cell.set_symbol(" ");
                } else {
                    let symbol = src.contents();
                    if symbol.is_empty() {
                        cell.set_symbol(" ");
                    } else {
                        cell.set_symbol(&symbol);
                    }
                }
                cell.set_style(vt_cell_style(src));
            } else {
                cell.reset();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{compute_pane_areas, grid_dimensions, panes_region, truncate};
    use ratatui::layout::Rect;

    #[test]
    fn grid_dimensions_for_each_count() {
        let expected = [
            (1, (1, 1)),
            (2, (1, 2)),
            (3, (2, 2)),
            (4, (2, 2)),
            (5, (2, 3)),
            (6, (2, 3)),
            (7, (3, 3)),
            (8, (3, 3)),
            (9, (3, 3)),
            (10, (3, 4)),
            (12, (3, 4)),
            (13, (4, 4)),
            (16, (4, 4)),
        ];
        for (count, dims) in expected {
            assert_eq!(grid_dimensions(count), dims, "count {count}");
        }
    }

    #[test]
    fn pane_areas_fit_and_do_not_overlap() {
        let area = panes_region(Rect::new(0, 0, 211, 52));
        assert_eq!(area, Rect::new(0, 1, 211, 50));
        for count in 1..=9 {
            let areas = compute_pane_areas(area, count);
            assert_eq!(areas.len(), count);
            for (i, a) in areas.iter().enumerate() {
                assert!(a.width > 0 && a.height > 0, "count {count} pane {i} empty");
                assert_eq!(a.intersection(area), *a, "count {count} pane {i} outside");
                for b in &areas[i + 1..] {
                    assert!(!a.intersects(*b), "count {count} panes overlap");
                }
            }
            let total: u32 = areas.iter().map(|a| a.area()).sum();
            assert_eq!(total, area.area(), "count {count} leaves gaps");
        }
    }

    #[test]
    fn no_panes_no_areas() {
        assert!(compute_pane_areas(Rect::new(0, 0, 80, 24), 0).is_empty());
    }

    #[test]
    fn truncate_adds_ellipsis() {
        assert_eq!(truncate("claude", 10), "claude");
        assert_eq!(truncate("claude code session", 8), "claude …");
        assert_eq!(truncate("✳ Fix the flaky test", 5), "✳ Fi…");
    }
}
