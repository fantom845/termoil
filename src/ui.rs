use crate::launch::{self, Field, Kind};
use crate::{pty::Pane, App, Confirm, Question, Tile};
use ratatui::{
    prelude::*,
    style::Modifier,
    widgets::{Block, BorderType, Borders, Clear, Paragraph},
};
use std::f32::consts::TAU;
use std::panic::{self, AssertUnwindSafe};
use std::time::Instant;

const VERSION: &str = env!("CARGO_PKG_VERSION");
const CYAN: Color = Color::Rgb(80, 210, 255);
const BG: Color = Color::Rgb(20, 15, 30);
const BAR_BG: Color = Color::Rgb(14, 11, 24);
const PANEL: Color = Color::Rgb(33, 26, 48);
const DIM: Color = Color::Rgb(60, 54, 84);
const MUTED: Color = Color::Rgb(138, 130, 160);
const TEXT: Color = Color::Rgb(216, 210, 232);
const GREEN: Color = Color::Rgb(120, 220, 140);
const GREEN_DIM: Color = Color::Rgb(60, 110, 70);
const AMBER: Color = Color::Rgb(255, 180, 84);
const AMBER_DIM: Color = Color::Rgb(128, 90, 42);
const GRAY: Color = Color::Rgb(107, 101, 128);
const ALERT: Color = Color::Rgb(255, 95, 110);
const ALERT_DIM: Color = Color::Rgb(90, 34, 40);
const ALERT_CYCLE_TICKS: u64 = 150;
const PULSE_STEPS: f32 = 6.0;
const BRANCH: Color = Color::Rgb(200, 160, 255);
const BRANCH_MAX: usize = 24;
const TILES: [Tile; 6] = [
    Tile::NeedsYou,
    Tile::Working,
    Tile::Done,
    Tile::Error,
    Tile::Idle,
    Tile::Exited,
];

fn look(tile: Tile) -> (&'static str, &'static str, Color, bool) {
    match tile {
        Tile::NeedsYou => ("NEEDS YOU", "need you", ALERT, true),
        Tile::Working => ("WORKING", "working", CYAN, false),
        Tile::Done => ("DONE", "done", GREEN, true),
        Tile::Error => ("ERROR", "error", AMBER, true),
        Tile::Idle => ("IDLE", "idle", GRAY, false),
        Tile::Exited => ("EXITED", "exited", GRAY, false),
    }
}

fn hints(app: &App) -> String {
    let waiting = app.attention_queue().len();
    format!(
        "Enter attach · n new · g next waiting{} · f {} · ? keys",
        if waiting > 0 {
            format!(" ({waiting})")
        } else {
            String::new()
        },
        if app.filter {
            "all panes"
        } else {
            "only waiting"
        }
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
    let level = 0.5 - 0.5 * (TAU * phase).cos();
    (level * PULSE_STEPS).round() / PULSE_STEPS
}

fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn tail(text: &str, max: usize) -> String {
    let count = text.chars().count();
    if count <= max {
        return text.to_string();
    }
    let mut out = String::from("…");
    out.extend(text.chars().skip(count + 1 - max.max(1)));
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
    } else if app.visible().is_empty() {
        draw_note(
            frame,
            region,
            "No pane is waiting for you",
            &["Press f to show every pane."],
        );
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
    if let Some(dialog) = &app.dialog {
        draw_dialog(frame, dialog, region);
    } else if app.help {
        draw_help(frame, app, region);
    }
}

fn draw_header(frame: &mut Frame, app: &App, area: Rect) {
    let mut spans = vec![
        Span::styled(
            " termoil ",
            Style::default()
                .fg(BAR_BG)
                .bg(CYAN)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(format!(" {VERSION} "), Style::default().fg(MUTED)),
    ];
    let tiles: Vec<Tile> = (0..app.panes.len()).map(|i| app.tile(i)).collect();
    for kind in TILES {
        let count = tiles.iter().filter(|t| **t == kind).count();
        if count > 0 {
            let (_, word, color, _) = look(kind);
            spans.push(Span::styled(
                format!(" {count} {word} "),
                Style::default().fg(color).add_modifier(Modifier::BOLD),
            ));
        }
    }
    spans.push(Span::styled(
        format!(
            " · {} pane{} ",
            app.panes.len(),
            if app.panes.len() == 1 { "" } else { "s" }
        ),
        Style::default().fg(MUTED),
    ));
    if app.filter {
        spans.push(Span::styled(
            " · only waiting panes ",
            Style::default().fg(ALERT),
        ));
    }
    frame.render_widget(
        Paragraph::new(Line::from(spans)).style(Style::default().bg(BAR_BG)),
        area,
    );
}

fn question_text(app: &App, question: &Question) -> String {
    match question {
        Question::Setup { pane, repo, .. } => {
            let number = app
                .panes
                .iter()
                .position(|p| p.id == *pane)
                .map_or(0, |i| i + 1);
            let repo = repo.file_name().map_or_else(
                || repo.display().to_string(),
                |n| n.to_string_lossy().into_owned(),
            );
            format!(
                " Pane {number}: run {} from {repo}? It is new or changed since you allowed it.  y run it and trust it · Esc skip it ",
                launch::SETUP
            )
        }
        Question::Remove(worktree) => format!(
            " Remove worktree {}? It has no changes.  y remove it · Esc keep it ",
            launch::tilde(&worktree.path)
        ),
    }
}

fn draw_footer(frame: &mut Frame, app: &App, area: Rect) {
    let banner = |text: String, color: Color| {
        Line::from(Span::styled(
            text,
            Style::default()
                .fg(BAR_BG)
                .bg(color)
                .add_modifier(Modifier::BOLD),
        ))
    };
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
        banner(text, ALERT)
    } else if let Some(question) = app.questions.front() {
        banner(question_text(app, question), AMBER)
    } else if let Some(message) = app.message() {
        Line::from(Span::styled(
            format!(" {message} "),
            Style::default().fg(CYAN),
        ))
    } else {
        let mut spans = vec![Span::styled(
            format!(" {} ", hints(app)),
            Style::default().fg(MUTED),
        )];
        if app.hooks_missing {
            spans.push(Span::styled(
                "· run termoil setup for agent alerts ",
                Style::default().fg(AMBER),
            ));
        }
        Line::from(spans)
    };
    frame.render_widget(
        Paragraph::new(line).style(Style::default().bg(BAR_BG)),
        area,
    );
}

fn draw_note(frame: &mut Frame, area: Rect, title: &str, lines: &[&str]) {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(DIM))
        .style(Style::default().bg(BG));
    let mut text = vec![
        Line::from(""),
        Line::from(Span::styled(
            title.to_string(),
            Style::default().fg(CYAN).add_modifier(Modifier::BOLD),
        )),
        Line::from(""),
    ];
    text.extend(
        lines
            .iter()
            .map(|line| Line::from(Span::styled(line.to_string(), Style::default().fg(MUTED)))),
    );
    frame.render_widget(
        Paragraph::new(text)
            .alignment(Alignment::Center)
            .block(block),
        area,
    );
}

fn draw_empty(frame: &mut Frame, app: &App, area: Rect) {
    let attach = format!(
        "Press Enter to attach to a pane. Press {} to come back.",
        app.config.detach.label()
    );
    let mut lines = vec![
        "Press n to start a shell or an agent, in any directory or on a new worktree.",
        attach.as_str(),
        "Press ? to see every key.",
    ];
    if app.hooks_missing {
        lines.push("");
        lines.push("Run termoil setup once, so termoil knows when Claude Code and Codex need you.");
    }
    draw_note(frame, area, "No panes yet", &lines);
}

fn draw_panes(frame: &mut Frame, app: &App, area: Rect) {
    let visible = app.visible();
    let pane_areas = compute_pane_areas(area, visible.len());
    let pulse = attention_pulse(app.tick);

    for (k, &i) in visible.iter().enumerate() {
        let pane = &app.panes[i];
        let pane_area = pane_areas[k];
        let is_selected = i == app.selected;
        let waiting = app.attention.get(i).copied().unwrap_or(false);
        let tile = app.tile(i);
        let (word, _, color, filled) = look(tile);

        let border_color = match tile {
            Tile::NeedsYou if waiting && is_selected => blend_rgb(CYAN, ALERT, 0.3 + 0.7 * pulse),
            Tile::NeedsYou if waiting => blend_rgb(ALERT_DIM, ALERT, pulse),
            Tile::NeedsYou => ALERT_DIM,
            Tile::Done => {
                if is_selected {
                    GREEN
                } else {
                    GREEN_DIM
                }
            }
            Tile::Error => {
                if is_selected {
                    AMBER
                } else {
                    AMBER_DIM
                }
            }
            Tile::Working | Tile::Idle | Tile::Exited => {
                if is_selected {
                    CYAN
                } else {
                    DIM
                }
            }
        };

        let status = app.pane_status(i);
        let head = match (tile, status.reason.as_deref()) {
            (Tile::Exited, code) => format!("{word} {}", code.unwrap_or_default()),
            _ => word.to_string(),
        };
        let reason = match (tile, status.reason) {
            (Tile::Exited, _) => Some("r restarts".to_string()),
            (_, Some(reason)) if reason != crate::pty::FINISHED => Some(reason),
            _ => None,
        };
        let since = status.since.map(age);
        let width = usize::from(pane_area.width.saturating_sub(4));
        let full = [Some(head.clone()), reason, since.clone()]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" · ");
        let chip = if full.chars().count() <= width / 2 {
            full
        } else {
            let short = [Some(head), since]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" · ");
            truncate(&short, width / 2)
        };
        let chip_style = if filled {
            Style::default()
                .fg(BG)
                .bg(color)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(color).add_modifier(Modifier::BOLD)
        };

        let number = format!(" {} ", i + 1);
        let mut room = width.saturating_sub(chip.chars().count() + number.chars().count() + 3);
        let name = truncate(&pane.display_name(), room);
        room = room.saturating_sub(name.chars().count());
        let program = status
            .agent
            .map(|a| a.name().to_string())
            .or_else(|| pane.name.as_ref().and_then(|_| pane.program()));
        let mut meta = String::new();
        if let Some(program) = program.filter(|_| room > 6) {
            let part = truncate(&program, room - 3);
            room -= part.chars().count() + 3;
            meta = format!(" · {part}");
        }
        let branch = pane
            .branch()
            .filter(|_| room > 8)
            .map(|b| format!(" · ⎇ {}", truncate(b, BRANCH_MAX.min(room - 5))))
            .unwrap_or_default();
        let name_style = if is_selected {
            Style::default().fg(CYAN).add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(TEXT)
        };

        let block = Block::default()
            .title(Line::from(vec![
                Span::styled(number, name_style),
                Span::styled(name, name_style),
                Span::styled(meta, Style::default().fg(MUTED)),
                Span::styled(branch, Style::default().fg(BRANCH)),
                Span::raw(" "),
            ]))
            .title(
                Line::from(vec![
                    Span::styled(format!(" {chip} "), chip_style),
                    Span::raw(" "),
                ])
                .right_aligned(),
            )
            .borders(Borders::ALL)
            .border_type(if is_selected {
                BorderType::Thick
            } else {
                BorderType::Plain
            })
            .border_style(Style::default().fg(border_color))
            .style(Style::default().bg(BG));

        frame.render_widget(block, pane_area);
        let _ = panic::catch_unwind(AssertUnwindSafe(|| {
            render_pane_cells(frame, pane, pane_area)
        }));
    }
}

fn centered(area: Rect, width: u16, height: u16) -> Rect {
    let width = width.min(area.width);
    let height = height.min(area.height);
    Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height - height) / 2,
        width,
        height,
    )
}

fn panel(title: &str) -> Block<'_> {
    Block::default()
        .title(Span::styled(
            format!(" {title} "),
            Style::default().fg(CYAN).add_modifier(Modifier::BOLD),
        ))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(CYAN))
        .style(Style::default().bg(PANEL))
}

fn draw_dialog(frame: &mut Frame, dialog: &launch::Dialog, area: Rect) {
    let rect = centered(area, 76, 10);
    frame.render_widget(Clear, rect);
    let inner_width = usize::from(rect.width.saturating_sub(4));
    let value_width = inner_width.saturating_sub(14);
    let label = |field: Field, text: &str| {
        let style = if dialog.field == field {
            Style::default().fg(CYAN).add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(MUTED)
        };
        Span::styled(format!(" {text:<12} "), style)
    };
    let value = |field: Field, text: &str, empty: &str| -> Vec<Span<'static>> {
        let focused = dialog.field == field;
        if text.is_empty() && !focused {
            return vec![Span::styled(empty.to_string(), Style::default().fg(GRAY))];
        }
        let mut spans = vec![Span::styled(
            tail(text, value_width.saturating_sub(1)),
            Style::default().fg(Color::White),
        )];
        if focused {
            spans.push(Span::styled("▏", Style::default().fg(CYAN)));
        }
        spans
    };

    let mut agent = vec![label(Field::Agent, "Agent")];
    for (i, choice) in dialog.choices.iter().enumerate() {
        let style = if i == dialog.choice {
            Style::default()
                .fg(BG)
                .bg(CYAN)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(MUTED)
        };
        agent.push(Span::styled(format!(" {} ", choice.name), style));
        agent.push(Span::raw(" "));
    }
    let mut dir = vec![label(Field::Dir, "Directory")];
    dir.extend(value(Field::Dir, &dialog.dir, ""));
    let mut branch = vec![label(Field::Branch, "New worktree")];
    branch.extend(value(
        Field::Branch,
        &dialog.branch,
        "branch name (optional)",
    ));
    if let Some(path) = dialog.worktree_preview() {
        let room = value_width.saturating_sub(dialog.branch.chars().count() + 5);
        branch.push(Span::styled(
            format!("  → {}", tail(&launch::tilde(&path), room)),
            Style::default().fg(BRANCH),
        ));
    }
    let shell = matches!(dialog.kind(), Kind::Shell);
    let mut prompt = vec![label(
        Field::Prompt,
        if shell { "Command" } else { "Prompt" },
    )];
    prompt.extend(value(
        Field::Prompt,
        &dialog.prompt,
        if shell {
            "command to run (optional)"
        } else {
            "first prompt (optional)"
        },
    ));
    let mut name = vec![label(Field::Name, "Name")];
    name.extend(value(Field::Name, &dialog.name, "(optional)"));
    let note = match &dialog.error {
        Some(err) => Line::from(Span::styled(format!(" {err}"), Style::default().fg(ALERT))),
        None => Line::from(""),
    };
    let lines = vec![
        Line::from(agent),
        Line::from(dir),
        Line::from(branch),
        Line::from(prompt),
        Line::from(name),
        Line::from(""),
        note,
        Line::from(Span::styled(
            " Enter start · Tab next field · ←/→ agent · Esc cancel",
            Style::default().fg(MUTED),
        )),
    ];
    frame.render_widget(Paragraph::new(lines).block(panel("New pane")), rect);
}

fn draw_help(frame: &mut Frame, app: &App, area: Rect) {
    let detach = app.config.detach.label();
    let keys: [(&str, &str); 14] = [
        ("n", "new pane: agent, directory, worktree, prompt"),
        ("Enter, 1-9", "attach to a pane (double-click works too)"),
        (detach.as_str(), "detach, back to the grid"),
        ("g", "attach to the next waiting pane"),
        ("] / [", "select the next / previous waiting pane"),
        ("f", "show only waiting panes: needs you, done, error"),
        ("a", "dismiss the alert on the selected pane"),
        ("Tab, arrows", "select a pane (h j k l work too)"),
        (",", "name the selected pane"),
        ("x x", "close the selected pane"),
        ("r r", "restart the selected pane"),
        ("q", "leave termoil, panes keep running"),
        ("Q Q", "stop termoil and every pane"),
        ("?", "show this help"),
    ];
    let rect = centered(area, 66, keys.len() as u16 + 4);
    frame.render_widget(Clear, rect);
    let mut lines: Vec<Line> = keys
        .iter()
        .map(|(key, what)| {
            Line::from(vec![
                Span::styled(
                    format!(" {key:<14}"),
                    Style::default().fg(CYAN).add_modifier(Modifier::BOLD),
                ),
                Span::styled(what.to_string(), Style::default().fg(TEXT)),
            ])
        })
        .collect();
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        " Press any key to close this help.",
        Style::default().fg(MUTED),
    )));
    frame.render_widget(Paragraph::new(lines).block(panel("Keys")), rect);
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
    use super::{compute_pane_areas, grid_dimensions, panes_region, tail, truncate};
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
        assert_eq!(tail("~/work/api", 20), "~/work/api");
        assert_eq!(tail("~/work/api", 5), "…/api");
    }
}
