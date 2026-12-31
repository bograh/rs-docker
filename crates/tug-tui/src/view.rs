//! Draws a [`State`]. Nothing here changes it.

use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::widgets::{Paragraph, Sparkline, Widget, Wrap};
use tug_client::format::{human_ago, human_size, human_size_binary, parse_rfc3339, short_id, status_text};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::app::{Link, Mode, Open, Removal, Screen, State, Tab, port_text, running};
use crate::logbuf::Source;

/// Columns between two table columns.
const GAP: usize = 2;
const CPU_WIDTH: usize = 6;
const MEM_WIDTH: usize = 7;

const HELP: [&str; 13] = [
    "1 2            containers, images",
    "↑ ↓ j k        move",
    "PgUp PgDn g G  by page, first, last",
    "enter  esc     open; back or clear the filter",
    "/              filter by name or image",
    "l  tab s-tab   open the logs; next, previous tab",
    "e              shell",
    "s  r  d        stop or start, restart, remove",
    "a              hide or show stopped containers",
    "p              pull an image",
    "← →            scroll long log lines",
    "?              this help",
    "q  ctrl-c      quit; a pull keeps running",
];

pub fn draw(state: &State, frame: &mut Frame, now_ns: u64) {
    let area = frame.area();
    // The size the state works with decides what is visible, so it decides this too.
    if state.too_small() {
        Paragraph::new("Window too small (40×10 needed)").wrap(Wrap { trim: true }).render(area, frame.buffer_mut());
        return;
    }
    if area.height < 4 || area.width == 0 {
        return;
    }
    let body = Rect::new(area.x, area.y + 2, area.width, area.height - 4);
    let buf = frame.buffer_mut();
    title(state, buf, area);
    if state.mode == Mode::Help {
        for (y, line) in (1..area.height - 1).zip(HELP) {
            put(buf, 1, y, usize::from(area.width), line, Style::new());
        }
    } else {
        match &state.open {
            Some(open) => container(state, open, buf, body, now_ns),
            None if state.screen == Screen::Containers => containers(state, buf, body, now_ns),
            None => images(state, buf, body, now_ns),
        }
    }
    if state.link == Link::Lost {
        buf.set_style(body, Style::new().add_modifier(Modifier::DIM));
    }
    let cursor = message_line(state, buf, area);
    put(buf, 1, area.height - 1, usize::from(area.width) - 1, hints(state), Style::new());
    if let Some(x) = cursor {
        frame.set_cursor_position((x, area.y + area.height - 2));
    }
}

/// Writes `text` at a position, cut with `…` to `max` columns and to the buffer.
fn put(buf: &mut Buffer, x: u16, y: u16, max: usize, text: &str, style: Style) {
    let area = buf.area;
    if x >= area.width || y >= area.height {
        return;
    }
    let max = max.min(usize::from(area.width - x));
    buf.set_stringn(area.x + x, area.y + y, fit(text, max), max, style);
}

/// `text` cut to `max` columns, ending in `…` when shortened.
fn fit(text: &str, max: usize) -> String {
    if text.width() <= max {
        return text.to_string();
    }
    if max == 0 {
        return String::new();
    }
    let mut width = 0;
    let mut out: String = text
        .chars()
        .take_while(|c| {
            width += c.width().unwrap_or(0);
            width < max
        })
        .collect();
    out.push('…');
    out
}

fn colored(state: &State, color: Color) -> Style {
    if state.color { Style::new().fg(color) } else { Style::new() }
}

fn title(state: &State, buf: &mut Buffer, area: Rect) {
    let (link, color) = match state.link {
        Link::Connected => ("● connected", Color::Green),
        Link::Connecting => ("○ connecting", Color::Yellow),
        Link::Lost => ("○ disconnected", Color::Red),
    };
    let tab = |screen| {
        if state.screen == screen { Style::new().add_modifier(Modifier::BOLD) } else { Style::new() }
    };
    let right = usize::from(area.width).saturating_sub(link.width() + 1);
    let mut x = 1;
    for (text, style) in [
        ("tug".to_string(), Style::new()),
        (format!("[1] Containers {}", state.containers.len()), tab(Screen::Containers)),
        (format!("[2] Images {}", state.images.len()), tab(Screen::Images)),
    ] {
        put(buf, x, 0, right.saturating_sub(usize::from(x) + 1), &text, style);
        x = x.saturating_add(u16::try_from(text.width() + 3).unwrap_or(u16::MAX));
    }
    put(buf, u16::try_from(right).unwrap_or(0), 0, link.width(), link, colored(state, color));
}

/// Draws one row of a table: each cell in its own width, a gap between them.
fn row(buf: &mut Buffer, y: u16, cells: &[String], widths: &[usize], style: Style) {
    let mut x = 1usize;
    for (cell, &width) in cells.iter().zip(widths) {
        if width == 0 {
            continue;
        }
        put(buf, u16::try_from(x).unwrap_or(u16::MAX), y, width, cell, style);
        x += width + GAP;
    }
}

/// The widest entry of a column, heading included, up to `cap`.
fn natural<'a>(heading: &str, cells: impl Iterator<Item = &'a str>, cap: usize) -> usize {
    cells.map(UnicodeWidthStr::width).max().unwrap_or(0).max(heading.width()).min(cap)
}

/// Narrows the widest columns, one at a time, until they take `available` columns or less.
fn shrink(widths: &mut [usize], minimums: &[usize], available: usize) {
    while widths.iter().sum::<usize>() > available {
        let widest = widths
            .iter_mut()
            .zip(minimums)
            .filter(|(width, minimum)| **width > **minimum)
            .max_by_key(|(width, _)| **width);
        match widest {
            Some((width, _)) => *width -= 1,
            None => break,
        }
    }
}

/// Draws the marker and highlight of the selected row.
fn highlight(buf: &mut Buffer, y: u16) {
    if y < buf.area.height {
        let line = Rect::new(buf.area.x, buf.area.y + y, buf.area.width, 1);
        buf.set_style(line, Style::new().add_modifier(Modifier::REVERSED));
        put(buf, 0, y, 1, "▶", Style::new());
    }
}

fn empty_text(state: &State, what: &str, total: usize) -> Option<String> {
    match (state.link == Link::Connecting, total) {
        (true, _) => None,
        (false, 0) => Some(format!("No {what}")),
        (false, _) => Some(format!("No {what} to show")),
    }
}

fn containers(state: &State, buf: &mut Buffer, body: Rect, now_ns: u64) {
    let rows = state.container_rows();
    let visible = state.container_cursor.visible(rows.len(), state.body_height().min(usize::from(body.height)));
    let show_image = body.width >= 60;
    let show_ports = body.width >= 80;

    let cells: Vec<[String; 6]> = rows
        .iter()
        .map(|c| {
            let status = match state.in_flight.get(&c.id) {
                Some(action) => format!("{}…", action.progressive()),
                None => status_text(&c.state, now_ns),
            };
            let sample = state.samples.get(&c.id).and_then(|s| s.back()).filter(|_| running(c));
            let cpu = sample.map_or_else(|| "–".to_string(), |s| format!("{:.1}%", s.cpu_percent));
            let memory = sample.map_or_else(|| "–".to_string(), |s| human_size_binary(s.memory_usage));
            [
                c.name.clone(),
                c.image.clone(),
                status,
                format!("{cpu:>CPU_WIDTH$}"),
                memory,
                port_text(&c.ports).join(", "),
            ]
        })
        .collect();

    // Name, image and status share what the fixed columns leave. A health suffix needs a wider
    // status, which keeps its width while name and image shrink to their minimums; only a
    // window too narrow for even that cuts it off.
    let health = rows.iter().any(|c| running(c) && c.state.health.is_some());
    let status_cap = if health { 40 } else { 24 };
    let column = |i: usize| cells.iter().map(move |row| row[i].as_str());
    let mut flexible = [
        natural("NAME", column(0), 20),
        if show_image { natural("IMAGE", column(1), 24) } else { 0 },
        natural("STATUS", column(2), status_cap),
    ];
    let columns = 4 + usize::from(show_image) + usize::from(show_ports);
    let fixed = 1 + CPU_WIDTH + MEM_WIDTH + GAP * (columns - 1) + if show_ports { 12 } else { 0 };
    let status_min = if health { flexible[2] } else { 12 };
    shrink(&mut flexible, &[8, 10, status_min], usize::from(body.width).saturating_sub(fixed));
    if flexible.iter().sum::<usize>() > usize::from(body.width).saturating_sub(fixed) {
        shrink(&mut flexible, &[8, 10, 12], usize::from(body.width).saturating_sub(fixed));
    }
    let [name, image, status] = flexible;
    let used = 1 + name + image + status + CPU_WIDTH + MEM_WIDTH + GAP * (columns - 1);
    let ports = if show_ports { usize::from(body.width).saturating_sub(used) } else { 0 };
    let widths = [name, image, status, CPU_WIDTH, MEM_WIDTH, ports];

    let headings = ["NAME", "IMAGE", "STATUS", "CPU", "MEM", "PORTS"].map(str::to_string);
    row(buf, 1, &headings, &widths, Style::new());
    if rows.is_empty()
        && let Some(text) = empty_text(state, "containers", state.containers.len())
    {
        put(buf, 1, body.y - buf.area.y, usize::from(body.width), &text, Style::new());
    }
    for (y, i) in (body.y - buf.area.y..).zip(visible) {
        row(buf, y, &cells[i], &widths, Style::new());
        if i == state.container_cursor.row {
            highlight(buf, y);
        }
    }
}

fn images(state: &State, buf: &mut Buffer, body: Rect, now_ns: u64) {
    let rows = state.image_rows();
    let visible = state.image_cursor.visible(rows.len(), state.body_height().min(usize::from(body.height)));
    let cells: Vec<[String; 5]> = rows
        .iter()
        .map(|image| {
            let (repo, tag) = image.repo_and_tag();
            let age = match image.created.as_deref() {
                Some(c) => parse_rfc3339(c).map_or_else(|| c.to_string(), |t| human_ago(t, now_ns)),
                None => "N/A".to_string(),
            };
            [repo, tag, short_id(&image.id).to_string(), age, human_size(image.size)]
        })
        .collect();
    let headings = ["REPOSITORY", "TAG", "ID", "AGE", "SIZE"];
    let column = |i: usize| natural(headings[i], cells.iter().map(move |row| row[i].as_str()), [40, 20, 12, 18, 8][i]);
    let mut widths = [0, 1, 2, 3, 4].map(column);
    shrink(&mut widths, &[10, 6, 12, 8, 6], usize::from(body.width).saturating_sub(1 + GAP * 4));

    row(buf, 1, &headings.map(str::to_string), &widths, Style::new());
    if rows.is_empty()
        && let Some(text) = empty_text(state, "images", state.images.len())
    {
        put(buf, 1, body.y - buf.area.y, usize::from(body.width), &text, Style::new());
    }
    for (y, i) in (body.y - buf.area.y..).zip(visible) {
        row(buf, y, &cells[i], &widths, Style::new());
        if i == state.image_cursor.row {
            highlight(buf, y);
        }
    }
}

/// The tab bar and the open tab.
fn container(state: &State, open: &Open, buf: &mut Buffer, body: Rect, now_ns: u64) {
    let status = match state.in_flight.get(&open.id) {
        Some(action) => format!("{}…", action.progressive()),
        None => state.container(&open.id).map_or_else(String::new, |c| status_text(&c.state, now_ns)),
    };
    tab_line(open, &status, buf, usize::from(body.width));
    let width = usize::from(body.width);
    let top = body.y - buf.area.y;
    match open.tab {
        Tab::Logs => logs(state, open, buf, body),
        Tab::Stats => stats(state, open, buf, body),
        Tab::Details => {
            let lines = state.details_lines(now_ns);
            for (y, line) in (top..top + body.height).zip(lines.iter().skip(open.details_scroll)) {
                put(buf, 1, y, width.saturating_sub(1), line, Style::new());
            }
        }
    }
}

/// The name, the tabs, and on the right the status or how far a paused log is behind. The latter
/// must be seen, so the name and then the other tabs give way to it.
fn tab_line(open: &Open, status: &str, buf: &mut Buffer, width: usize) {
    let mut tabs = [(Tab::Logs, "Logs"), (Tab::Stats, "Stats"), (Tab::Details, "Details")]
        .map(|(tab, name)| if tab == open.tab { format!("[{name}]") } else { format!(" {name} ") })
        .join(" ");
    let full = fit(&open.name, 20).width() + 2 + tabs.width();
    let paused = open.log.new_lines().filter(|_| open.tab == Tab::Logs);
    // One column before the left part, at least one between the parts, one after the right.
    let fits = |right: &str| full + right.width() + 3 <= width;
    let mut name_width = 20;
    let right = match paused {
        Some(new) => {
            let long = format!("paused, {new} new, G follows");
            let right = if fits(&long) { long } else { format!("paused +{new}") };
            let room = width.saturating_sub(right.width() + 3);
            let mut left_for_name = room.saturating_sub(tabs.width() + 2);
            if left_for_name < open.name.width().min(8) {
                tabs = "[Logs]".to_string();
                left_for_name = room.saturating_sub(tabs.width() + 2);
            }
            name_width = name_width.min(left_for_name);
            Some(right)
        }
        None => fits(status).then(|| status.to_string()),
    };
    put(buf, 1, 1, width, &format!("{}  {tabs}", fit(&open.name, name_width)), Style::new());
    if let Some(right) = right {
        let x = width.saturating_sub(right.width() + 1);
        put(buf, u16::try_from(x).unwrap_or(0), 1, right.width(), &right, Style::new());
    }
}

fn logs(state: &State, open: &Open, buf: &mut Buffer, body: Rect) {
    let footer = state.log_footer();
    let end = open.log.buf.end();
    let top = body.y - buf.area.y;
    for (y, n) in (top..top + body.height).zip(state.log_top()..) {
        let (text, style) = match open.log.buf.get(n) {
            Some(line) => {
                let style = match line.source {
                    Source::Stdout => Style::new(),
                    // Italic as well, so colour is not the only difference.
                    Source::Stderr => colored(state, Color::Red).add_modifier(Modifier::ITALIC),
                };
                (skip_columns(&line.text, open.log.hscroll), style)
            }
            None => match n.checked_sub(end).and_then(|i| footer.get(usize::try_from(i).ok()?)) {
                Some(line) => (line.clone(), Style::new().add_modifier(Modifier::BOLD)),
                None => break,
            },
        };
        put(buf, 0, y, usize::from(body.width), &text, style);
    }
}

/// `text` without its first `columns` columns. Half a wide character becomes a space.
fn skip_columns(text: &str, columns: usize) -> String {
    let mut skipped = 0;
    let mut chars = text.chars();
    while skipped < columns {
        match chars.next() {
            Some(c) => skipped += c.width().unwrap_or(0),
            None => break,
        }
    }
    let mut out = " ".repeat(skipped.saturating_sub(columns));
    out.extend(chars);
    out
}

fn stats(state: &State, open: &Open, buf: &mut Buffer, body: Rect) {
    let top = body.y - buf.area.y;
    let width = usize::from(body.width).saturating_sub(1);
    let samples = state.samples.get(&open.id);
    let Some((samples, last)) = samples.and_then(|s| Some((s, s.back()?))) else {
        let text = match state.stats_failed.get(&open.id) {
            Some(Some(error)) => format!("Statistics failed: {error}"),
            _ if state.container(&open.id).is_some_and(running) => "Waiting for statistics…".to_string(),
            _ => "The container is not running.".to_string(),
        };
        put(buf, 1, top, width, &text, Style::new());
        return;
    };
    let limit = last.memory_limit.map_or_else(|| "no limit".to_string(), human_size_binary);
    let lines = [
        format!("CPU        {:.1}%", last.cpu_percent),
        format!("Memory     {} / {limit}", human_size_binary(last.memory_usage)),
        format!("Processes  {}", last.pids),
        format!("Disk       {} read, {} written", human_size(last.io_read_bytes), human_size(last.io_write_bytes)),
        format!("Network    {} in, {} out", human_size(last.net_rx_bytes), human_size(last.net_tx_bytes)),
    ];
    for (y, line) in (top..top + body.height).zip(&lines) {
        put(buf, 1, y, width, line, Style::new());
    }

    // Two graphs, each under a heading, share the rows below.
    let used = lines.len() as u16 + 1;
    let height = body.height.saturating_sub(used) / 2;
    if height < 2 || width == 0 {
        return;
    }
    let recent = samples.len().saturating_sub(width);
    // CPU in tenths of a percent, so small loads still show.
    let cpu: Vec<u64> = samples.iter().skip(recent).map(|s| (s.cpu_percent * 10.0) as u64).collect();
    let memory: Vec<u64> = samples.iter().skip(recent).map(|s| s.memory_usage).collect();
    let cpu_max = cpu.iter().copied().max().unwrap_or(0).max(1000);
    let memory_max = last.memory_limit.unwrap_or_else(|| memory.iter().copied().max().unwrap_or(0)).max(1);
    for (i, (heading, data, max)) in
        [("CPU, last 2 minutes", cpu, cpu_max), ("Memory, last 2 minutes", memory, memory_max)].into_iter().enumerate()
    {
        let y = top + used + height * i as u16;
        put(buf, 1, y, width, heading, Style::new());
        let graph = Rect::new(body.x + 1, buf.area.y + y + 1, body.width - 1, height - 1);
        Sparkline::default().data(data).max(max).render(graph.intersection(buf.area), buf);
    }
}

/// The line for prompts, messages and pull progress. Returns where a prompt's cursor belongs.
fn message_line(state: &State, buf: &mut Buffer, area: Rect) -> Option<u16> {
    let y = area.height - 2;
    let width = usize::from(area.width) - 1;
    let prompt = match &state.mode {
        Mode::Filter(text) => Some(("Filter: ", text)),
        Mode::PullPrompt(text) => Some(("Pull image: ", text)),
        _ => None,
    };
    if let Some((label, text)) = prompt {
        // The end of a long input is what is being typed.
        let room = width.saturating_sub(label.width() + 1);
        let mut shown = text.as_str();
        while shown.width() > room {
            let mut chars = shown.chars();
            chars.next();
            shown = chars.as_str();
        }
        let line = format!("{label}{shown}");
        put(buf, 1, y, width, &line, Style::new());
        return u16::try_from(1 + line.width()).ok();
    }
    let filter = state.filter(state.screen);
    let (text, style) = match (&state.mode, &state.message) {
        (Mode::Confirm(removal), _) => (question(removal), Style::new().add_modifier(Modifier::BOLD)),
        (_, Some((text, _))) => (text.clone(), colored(state, Color::Yellow)),
        _ => match &state.pull {
            Some(pull) => (pull.text(), Style::new()),
            None if state.open.is_none() && !filter.is_empty() => {
                (format!("filter: {filter} (esc clears)"), Style::new())
            }
            None => return None,
        },
    };
    put(buf, 1, y, width, &text, style);
    None
}

fn question(removal: &Removal) -> String {
    match removal {
        Removal::Container { name, running: true, .. } => {
            format!("{name} is running. Stop it and remove it? y/n")
        }
        Removal::Container { name, .. } | Removal::Image { name, .. } => format!("Remove {name}? y/n"),
    }
}

fn hints(state: &State) -> &'static str {
    match &state.mode {
        Mode::Filter(_) | Mode::PullPrompt(_) => "enter accept  esc cancel",
        Mode::Confirm(_) => "y confirm  any other key cancels",
        Mode::Help => "any key closes  q quit",
        Mode::Normal => match &state.open {
            Some(open) if open.tab == Tab::Logs => "esc back  tab next  ←→ scroll  G follow  e shell  ? help",
            Some(_) => "esc back  tab next  e shell  s stop  r restart  d remove  ? help",
            None if state.screen == Screen::Containers => {
                "enter open  l logs  e shell  s stop  r restart  d remove  / filter  ? help"
            }
            None => "p pull  d remove  / filter  1 containers  ? help",
        },
    }
}

#[cfg(test)]
mod tests;
