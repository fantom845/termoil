use crate::{pty::Pane, App};
use ratatui::{
    prelude::*,
    style::Modifier,
    widgets::{Block, Borders, Paragraph},
};
use std::f32::consts::TAU;

const LOGO: &str = r#"    .----.
   / OIL \
  |      |
   '----'"#;
const VERSION: &str = env!("CARGO_PKG_VERSION");
const CYAN: Color = Color::Rgb(80, 210, 255);
const BG: Color = Color::Rgb(20, 15, 30);
const STATUS_BG: Color = Color::Rgb(14, 11, 24);
const DIM: Color = Color::Rgb(50, 45, 70);
const ALERT: Color = Color::Rgb(255, 80, 80);
const ALERT_DIM: Color = Color::Rgb(80, 30, 30);
const ALERT_CYCLE_TICKS: u64 = 90;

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

pub fn grid_dimensions(count: usize) -> (usize, usize) {
    match count {
        0 | 1 => (1, 1),
        2 => (1, 2),
        3 | 4 => (2, 2),
        5 | 6 => (2, 3),
        _ => (3, 3),
    }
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
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(0), Constraint::Length(1)])
        .split(area);

    if app.zoomed && !app.panes.is_empty() {
        draw_zoomed(frame, app, chunks[0]);
    } else {
        draw_grid(frame, app, chunks[0]);
    }

    draw_status(frame, app, chunks[1]);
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

fn draw_status(frame: &mut Frame, app: &App, area: Rect) {
    if area.width == 0 || area.height == 0 {
        return;
    }

    let mode = if app.zoomed { "zoom" } else { "grid" };
    let pane = if app.panes.is_empty() {
        "-/-".to_string()
    } else {
        format!("{}/{}", app.selected + 1, app.panes.len())
    };
    let queue = app.attention_queue();
    let other_attention = if app.zoomed {
        queue.iter().filter(|&&idx| idx != app.selected).count()
    } else {
        queue.len()
    };
    let next = queue
        .first()
        .map(|idx| (idx + 1).to_string())
        .unwrap_or_else(|| "-".to_string());
    let mouse = if app.mouse_capture_enabled {
        "on"
    } else {
        "off"
    };
    let text = format!(
        " mode:{} pane:{} attention:{} other:{} next:{} mouse:{} | n:new x:close r:restart 1-9:open [ ]:queue a:ack Enter:zoom Ctrl+Space:back F2:mouse q:quit ",
        mode,
        pane,
        queue.len(),
        other_attention,
        next,
        mouse
    );
    let status = Paragraph::new(text).style(Style::default().fg(CYAN).bg(STATUS_BG));
    frame.render_widget(status, area);
}

fn draw_grid(frame: &mut Frame, app: &App, area: Rect) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(7), Constraint::Min(0)])
        .split(area);

    let header_block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(CYAN))
        .style(Style::default().bg(BG));

    let header_logo = format!("{LOGO}\ntermoil v{VERSION}");
    let logo = Paragraph::new(header_logo)
        .style(Style::default().fg(CYAN))
        .alignment(Alignment::Center)
        .block(header_block);

    frame.render_widget(logo, chunks[0]);

    if app.panes.is_empty() {
        let empty_block = Block::default()
            .title(" No panes - press 'n' to spawn a shell ")
            .borders(Borders::ALL)
            .border_style(Style::default().fg(DIM))
            .style(Style::default().bg(BG));

        let hint =
            Paragraph::new("n: new shell  |  1-9: open  |  x: close  |  r: restart  |  q: quit")
                .style(Style::default().fg(Color::DarkGray))
                .alignment(Alignment::Center)
                .block(empty_block);

        frame.render_widget(hint, chunks[1]);
        return;
    }

    let pane_areas = compute_pane_areas(chunks[1], app.panes.len());
    let pulse = attention_pulse(app.tick);

    for (i, pane) in app.panes.iter().enumerate() {
        let is_selected = i == app.selected;
        let needs_attention = app.attention.get(i).copied().unwrap_or(false);

        let border_color = if needs_attention && is_selected {
            blend_rgb(CYAN, ALERT, 0.2 + 0.8 * pulse)
        } else if needs_attention {
            blend_rgb(ALERT_DIM, ALERT, pulse)
        } else if is_selected {
            CYAN
        } else {
            DIM
        };

        let title = if needs_attention {
            format!(" shell {} [!] ", i + 1)
        } else {
            format!(" shell {} ", i + 1)
        };

        let block = Block::default()
            .title(Line::from(title).style(Style::default().fg(CYAN)))
            .borders(Borders::ALL)
            .border_style(Style::default().fg(border_color))
            .style(Style::default().bg(BG));

        frame.render_widget(block, pane_areas[i]);
        render_pane_cells(frame, pane, pane_areas[i]);
    }
}

fn draw_zoomed(frame: &mut Frame, app: &App, area: Rect) {
    let pane = &app.panes[app.selected];
    let mouse_mode = if app.mouse_capture_enabled {
        "mouse:on"
    } else {
        "mouse:off"
    };
    let waiting_elsewhere = app
        .attention_queue()
        .into_iter()
        .filter(|idx| *idx != app.selected)
        .count();

    let mut title_spans = vec![Span::styled(
        format!(
            " shell {} (Ctrl+Space exit | F2 {} ) ",
            app.selected + 1,
            mouse_mode
        ),
        Style::default().fg(CYAN),
    )];
    if waiting_elsewhere > 0 {
        title_spans.push(Span::styled(
            format!(" | {} other pane(s) need input ", waiting_elsewhere),
            Style::default().fg(ALERT),
        ));
    }
    let block = Block::default()
        .title(Line::from(title_spans))
        .borders(Borders::ALL)
        .border_style(Style::default().fg(CYAN))
        .style(Style::default().bg(BG));

    frame.render_widget(block, area);
    render_pane_cells(frame, pane, area);

    let (row, col) = pane.cursor_position();
    let inner = pane_inner_area(area);
    if !pane.hide_cursor() && inner.width > 0 && inner.height > 0 {
        let cx = inner.x + col.min(inner.width - 1);
        let cy = inner.y + row.min(inner.height - 1);
        frame.set_cursor_position((cx, cy));
    }
}

#[cfg(test)]
mod tests {
    use super::{compute_pane_areas, grid_dimensions};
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
        ];
        for (count, dims) in expected {
            assert_eq!(grid_dimensions(count), dims, "count {count}");
        }
    }

    #[test]
    fn pane_areas_fit_and_do_not_overlap() {
        let area = Rect::new(0, 7, 211, 50);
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
}
