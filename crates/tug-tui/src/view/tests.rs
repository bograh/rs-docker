use crossterm::event::KeyCode;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use ratatui::style::{Color, Modifier};
use tug_api::container::{Health, HealthStatus};
use tug_api::stream::Frame;

use super::draw;
use crate::app::testutil::*;
use crate::app::{Message, State};

fn render(state: &State) -> Buffer {
    let mut terminal = Terminal::new(TestBackend::new(state.cols, state.rows)).unwrap();
    terminal.draw(|frame| draw(state, frame, NOW)).unwrap();
    terminal.backend().buffer().clone()
}

/// The screen as text, one string per row without trailing spaces.
fn screen(state: &State) -> Vec<String> {
    let buf = render(state);
    (0..buf.area.height)
        .map(|y| {
            let mut line = String::new();
            let mut skip = 0;
            for x in 0..buf.area.width {
                if skip > 0 {
                    skip -= 1;
                    continue;
                }
                let symbol = buf[(x, y)].symbol();
                skip = unicode_width::UnicodeWidthStr::width(symbol).saturating_sub(1);
                line.push_str(symbol);
            }
            line.trim_end().to_string()
        })
        .collect()
}

fn with_stats(cols: u16, rows: u16) -> State {
    let mut state = loaded(cols, rows);
    for (id, cpu, mib) in [("id-web", 0.3, 12), ("id-db", 1.1, 48), ("id-worker", 12.4, 31)] {
        send(&mut state, Message::Stats { id: id.into(), sample: sample(cpu, mib << 20) });
    }
    state
}

/// `top`, blank lines, then `bottom`, filling `rows`.
fn padded(rows: usize, top: &[&str], bottom: &[&str]) -> Vec<String> {
    let mut all: Vec<String> = top.iter().map(|s| s.to_string()).collect();
    all.resize(rows - bottom.len(), String::new());
    all.extend(bottom.iter().map(|s| s.to_string()));
    all
}

#[track_caller]
fn assert_has(screen: &[String], row: usize, text: &str) {
    assert!(screen[row].contains(text), "row {row} lacks {text:?}:\n{}", screen.join("\n"));
}

#[test]
fn containers_at_80x24() {
    let expected = padded(
        24,
        &[
            " tug   [1] Containers 4   [2] Images 3                              ● connected",
            " NAME    IMAGE          STATUS                    CPU     MEM      PORTS",
            "▶web     nginx:latest   Up 2 hours                  0.3%  12MiB    8080→80/tcp",
            " db      postgres:16    Up 2 hours                  1.1%  48MiB    127.0.0.1:54…",
            " worker  python:3-slim  Up 2 hours                 12.4%  31MiB",
            " job     alpine:latest  Exited (0) About a minu…       –  –",
        ],
        &["", " enter open  l logs  e shell  s stop  r restart  d remove  / filter  ? help"],
    );
    assert_eq!(screen(&with_stats(80, 24)), expected);
}

#[test]
fn health_suffix_is_not_cut_off() {
    let mut state = loaded(120, 40);
    state.containers[0].state.started_at = Some(NOW - 600 * S);
    state.containers[0].state.health = Some(Health { status: HealthStatus::Unhealthy, ..Health::starting() });
    assert!(screen(&state).join("\n").contains("Up 10 minutes (unhealthy)"));
}

#[test]
fn health_starting_keeps_its_width_at_84_columns() {
    // Name and image give way first; at 80 columns with ports there is no room left.
    let mut state = loaded(84, 24);
    state.containers[0].state.started_at = Some(NOW - 600 * S);
    state.containers[0].state.health = Some(Health::starting());
    let screen = screen(&state).join("\n");
    assert!(screen.contains("Up 10 minutes (health: starting)"), "{screen}");
}

#[test]
fn containers_at_60x20() {
    let expected = padded(
        20,
        &[
            " tug   [1] Containers 4   [2] Images 3          ● connected",
            " NAME    IMAGE          STATUS               CPU     MEM",
            "▶web     nginx:latest   Up 2 hours             0.3%  12MiB",
            " db      postgres:16    Up 2 hours             1.1%  48MiB",
            " worker  python:3-slim  Up 2 hours            12.4%  31MiB",
            " job     alpine:latest  Exited (0) About a…       –  –",
        ],
        &["", " enter open  l logs  e shell  s stop  r restart  d remove  …"],
    );
    assert_eq!(screen(&with_stats(60, 20)), expected);
}

#[test]
fn containers_at_120x40_show_everything() {
    let screen = screen(&with_stats(120, 40));
    assert_has(&screen, 0, "● connected");
    assert_has(&screen, 3, "127.0.0.1:5432→5432/tcp");
    assert_has(&screen, 5, "Exited (0) About a mi");
    assert_has(&screen, 39, "? help");
}

#[test]
fn a_small_window_asks_for_more_room() {
    let screen = screen(&loaded(30, 8));
    assert_eq!(screen[..2], ["Window too small (40×10", "needed)"]);
    assert!(screen[2..].iter().all(String::is_empty));
}

#[test]
fn smallest_window_still_has_every_container() {
    let screen = screen(&loaded(40, 10));
    assert_has(&screen, 1, "NAME");
    assert!(!screen[1].contains("IMAGE") && !screen[1].contains("PORTS"));
    assert_has(&screen, 5, "job");
}

#[test]
fn selection_is_marked_and_reversed() {
    let mut state = loaded(80, 24);
    typed(&mut state, "j");
    assert_has(&screen(&state), 3, "▶db");
    let buf = render(&state);
    assert!(buf[(5, 3)].modifier.contains(Modifier::REVERSED));
    assert!(!buf[(5, 2)].modifier.contains(Modifier::REVERSED));
}

#[test]
fn images_screen() {
    for (cols, rows) in [(80, 24), (120, 40), (60, 20)] {
        let mut state = loaded(cols, rows);
        typed(&mut state, "2");
        let screen = screen(&state);
        assert_has(&screen, 1, "REPOSITORY");
        assert_has(&screen, 1, "SIZE");
        assert_has(&screen, 2, "▶nginx");
        assert_has(&screen, 2, "latest");
        assert_has(&screen, 2, "a10000000000");
        assert_has(&screen, 3, "1.27");
        assert_has(&screen, 4, "<none>");
        assert_has(&screen, 4, "7.8MB");
        assert_has(&screen, usize::from(rows) - 1, "p pull");
    }
}

#[test]
fn logs_tab() {
    for (cols, rows) in [(80, 24), (120, 40), (60, 20)] {
        let mut state = loaded(cols, rows);
        key(&mut state, KeyCode::Enter);
        let mut frames: Vec<Frame> = (0..50).map(|i| Frame::Stdout(format!("line {i}\n").into_bytes())).collect();
        frames.push(Frame::Stderr(b"oops".to_vec()));
        send(&mut state, Message::Logs { stream: 1, frames });
        let shown = screen(&state);
        assert_has(&shown, 1, "web  [Logs]  Stats   Details");
        assert_has(&shown, usize::from(rows) - 3, "oops");
        assert_has(&shown, usize::from(rows) - 4, "line 49");
        let buf = render(&state);
        assert_eq!(buf[(0, rows - 3)].fg, Color::Red);

        key(&mut state, KeyCode::PageUp);
        send(&mut state, Message::Logs { stream: 1, frames: vec![Frame::Stdout(b"more".to_vec())] });
        assert_has(&screen(&state), 1, "paused, 1 new, G follows");
        key(&mut state, KeyCode::Right);
        assert!(screen(&state)[2].len() < 4);
    }
}

#[test]
fn the_paused_indicator_wins_over_a_long_name() {
    let cases = [
        (60, 20, "postgres-db", "postgres-db  [Logs]", "paused +3"),
        (60, 20, "a-very-long-container-name", "a-very-long-contain…  [Logs]", "paused +3"),
        (40, 10, "a-very-long-container-name", "a-very-long-contain…  [Logs]", "paused +3"),
        (40, 10, "web", "web  [Logs]", "paused +3"),
        (80, 24, "a-very-long-container-name", "[Logs]  Stats   Details", "paused, 3 new, G follows"),
    ];
    for (cols, rows, name, left, right) in cases {
        let mut state = State::new(cols, rows, false);
        send(&mut state, Message::Connected);
        send(&mut state, Message::Containers(vec![container(name, "img", true)]));
        key(&mut state, KeyCode::Enter);
        lines(&mut state, 1, 0..50);
        key(&mut state, KeyCode::Up);
        lines(&mut state, 1, 50..53);
        let shown = screen(&state);
        assert_has(&shown, 1, left);
        assert_has(&shown, 1, right);
    }
}

#[test]
fn the_last_stats_stay_dimmed_while_disconnected() {
    let mut state = State::new(80, 24, false);
    send(&mut state, Message::Connected);
    send(&mut state, Message::Containers(containers()));
    send(&mut state, Message::Stats { id: "id-web".into(), sample: sample(42.0, 100 << 20) });
    send(&mut state, Message::Disconnected("gone".into()));
    assert_has(&screen(&state), 2, "42.0%  100MiB");
    let dimmed = |state: &State, y| render(state)[(2, y)].modifier.contains(Modifier::DIM);
    assert!(dimmed(&state, 2));

    key(&mut state, KeyCode::Enter);
    key(&mut state, KeyCode::Tab);
    assert_has(&screen(&state), 2, "CPU        42.0%");
    assert!(dimmed(&state, 2));
}

#[test]
fn stats_tab() {
    for (cols, rows) in [(80, 24), (120, 40), (60, 20)] {
        let mut state = loaded(cols, rows);
        key(&mut state, KeyCode::Enter);
        key(&mut state, KeyCode::Tab);
        assert_has(&screen(&state), 2, "Waiting for statistics…");
        send(&mut state, Message::Stats { id: "id-web".into(), sample: sample(42.0, 100 << 20) });
        let shown = screen(&state);
        assert_has(&shown, 1, "[Stats]");
        assert_has(&shown, 2, "CPU        42.0%");
        assert_has(&shown, 3, "Memory     100MiB / 512MiB");
        assert_has(&shown, 4, "Processes  3");
        assert_has(&shown, 5, "Disk       1.5kB read, 2kB written");
        assert_has(&shown, 6, "Network    3kB in, 4kB out");
        assert_has(&shown, 8, "CPU, last 2 minutes");
        let graphs = shown[9..usize::from(rows) - 2].join("");
        assert!(graphs.contains(['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█']), "{graphs}");
    }
}

#[test]
fn details_tab() {
    for (cols, rows) in [(80, 24), (120, 40), (60, 20)] {
        let mut state = loaded(cols, rows);
        key(&mut state, KeyCode::Enter);
        key(&mut state, KeyCode::BackTab);
        assert_has(&screen(&state), 2, "Loading…");
        send(&mut state, Message::Inspected { id: "id-web".into(), result: Ok(inspect("web")) });
        let shown = screen(&state);
        assert_has(&shown, 1, "[Details]");
        assert_has(&shown, 2, "ID        id-web");
        assert_has(&shown, 5, "Command   nginx -g");
        assert_has(&shown, 6, "Status    Up 2 hours");
        let all = shown.join("\n");
        assert!(all.contains("Network   bridge"), "{all}");
        typed(&mut state, "G");
        let all = screen(&state).join("\n");
        assert!(all.contains("/srv → /data (read-only)") && all.contains("A=1"), "{all}");
    }
}

#[test]
fn prompts_messages_and_pull_progress() {
    for (cols, rows) in [(80, 24), (120, 40), (60, 20)] {
        let line = usize::from(rows) - 2;
        let mut state = loaded(cols, rows);
        typed(&mut state, "/we");
        assert_has(&screen(&state), line, "Filter: we");
        assert_has(&screen(&state), line + 1, "enter accept  esc cancel");
        key(&mut state, KeyCode::Enter);
        assert_has(&screen(&state), line, "filter: we (esc clears)");
        key(&mut state, KeyCode::Esc);

        typed(&mut state, "d");
        assert_has(&screen(&state), line, "web is running. Stop it and remove it? y/n");
        typed(&mut state, "nGd");
        assert_has(&screen(&state), line, "Remove job? y/n");
        typed(&mut state, "y");
        assert_has(&screen(&state), 5, "removing…");
        typed(&mut state, "s");
        assert_has(&screen(&state), line, "job is still removing");

        typed(&mut state, "2palpine");
        assert_has(&screen(&state), line, "Pull image: alpine");
        key(&mut state, KeyCode::Enter);
        assert_has(&screen(&state), line, "Pulling alpine…");
    }
}

#[test]
fn help() {
    for (cols, rows) in [(80, 24), (120, 40), (60, 20)] {
        let mut state = loaded(cols, rows);
        typed(&mut state, "?");
        let shown = screen(&state);
        assert_has(&shown, 1, "containers, images");
        assert_has(&shown, 13, "quit; a pull keeps running");
        assert_has(&shown, usize::from(rows) - 1, "any key closes");
    }
}

#[test]
fn disconnected_keeps_the_data_dimmed() {
    for (cols, rows) in [(80, 24), (120, 40), (60, 20)] {
        let mut state = loaded(cols, rows);
        send(&mut state, Message::Disconnected("gone".into()));
        let shown = screen(&state);
        assert_has(&shown, 0, "○ disconnected");
        assert_has(&shown, 2, "web");
        assert!(render(&state)[(2, 2)].modifier.contains(Modifier::DIM));
    }
}

#[test]
fn no_colour_without_permission() {
    let mut state = State::new(80, 24, false);
    let check = |state: &State| {
        let buf = render(state);
        assert!(buf.content.iter().all(|cell| cell.fg == Color::Reset && cell.bg == Color::Reset));
    };
    check(&state);
    send(&mut state, Message::Connected);
    send(&mut state, Message::Containers(containers()));
    typed(&mut state, "Ge");
    check(&state);
    typed(&mut state, "g");
    key(&mut state, KeyCode::Enter);
    send(&mut state, Message::Logs { stream: 1, frames: vec![Frame::Stderr(b"err\n".to_vec())] });
    check(&state);
    send(&mut state, Message::Disconnected("x".into()));
    check(&state);
}

#[test]
fn escape_sequences_in_names_are_not_drawn() {
    let mut state = State::new(80, 24, false);
    send(&mut state, Message::Connected);
    send(&mut state, Message::Containers(vec![container("\x1b[31mx", "img", true)]));
    assert_has(&screen(&state), 2, "▶x     img");
}

#[test]
fn wide_names_are_cut_by_width() {
    let mut state = State::new(80, 24, false);
    send(&mut state, Message::Containers(vec![container(&"漢".repeat(30), "img", true)]));
    let shown = screen(&state);
    assert_has(&shown, 2, &format!("{}…", "漢".repeat(9)));
    assert_has(&shown, 2, "img");
}
