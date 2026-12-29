use std::collections::BTreeSet;

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use tug_api::image::PullProgress;
use tug_api::stream::Frame;

use super::testutil::*;
use super::*;

fn ids(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|n| format!("id-{n}")).collect()
}

fn selected(state: &State) -> &str {
    state.container_rows()[state.container_cursor.row].name.as_str()
}

fn act(name: &str, action: Action) -> Effect {
    Effect::Act { id: format!("id-{name}"), action }
}

fn message(state: &State) -> &str {
    state.message.as_ref().map_or("", |(text, _)| text)
}

/// Opens the selected container and returns the number of its log stream.
fn open(state: &mut State) -> u64 {
    let effects = key(state, KeyCode::Enter);
    effects.iter().find_map(|e| if let Effect::OpenLogs { stream, .. } = e { Some(*stream) } else { None }).unwrap()
}

/// The containers with `name` running or not.
fn with_running(name: &str, up: bool) -> Vec<ContainerSummary> {
    let mut list = containers();
    for c in &mut list {
        if c.name == name {
            *c = container(name, &c.image, up);
        }
    }
    list
}

#[test]
fn moving_in_the_containers_list() {
    let mut state = loaded(80, 24);
    assert_eq!(selected(&state), "web");
    for (code, expected) in [
        (KeyCode::Down, "db"),
        (KeyCode::Char('j'), "worker"),
        (KeyCode::Up, "db"),
        (KeyCode::Char('k'), "web"),
        (KeyCode::Up, "web"),
        (KeyCode::PageDown, "job"),
        (KeyCode::PageUp, "web"),
        (KeyCode::Char('G'), "job"),
        (KeyCode::Down, "job"),
        (KeyCode::Char('g'), "web"),
    ] {
        key(&mut state, code);
        assert_eq!(selected(&state), expected, "{code:?}");
    }
}

#[test]
fn a_release_and_unknown_modifiers_do_nothing() {
    let mut state = loaded(80, 24);
    let mut release = KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE);
    release.kind = KeyEventKind::Release;
    assert_eq!(send(&mut state, Message::Key(release)), []);
    let ctrl_d = KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL);
    assert_eq!(send(&mut state, Message::Key(ctrl_d)), []);
    assert_eq!(state.mode, Mode::Normal);
}

#[test]
fn keys_on_the_containers_screen() {
    let mut state = loaded(80, 24);
    assert_eq!(typed(&mut state, "q"), [Effect::Quit]);
    assert_eq!(typed(&mut state, "p"), []);
    assert_eq!(typed(&mut state, "s"), [act("web", Action::Stop)]);
    typed(&mut state, "j");
    assert_eq!(typed(&mut state, "r"), [act("db", Action::Restart)]);
    typed(&mut state, "j");
    assert_eq!(typed(&mut state, "e"), [Effect::Shell { id: "id-worker".into(), name: "worker".into() }]);
    typed(&mut state, "j");
    assert_eq!(typed(&mut state, "s"), [act("job", Action::Start)]);

    typed(&mut state, "?");
    assert_eq!(state.mode, Mode::Help);
    typed(&mut state, "x");
    assert_eq!(state.mode, Mode::Normal);
    typed(&mut state, "?");
    assert_eq!(typed(&mut state, "q"), [Effect::Quit]);

    typed(&mut state, "a");
    assert_eq!(state.container_rows().len(), 3);
    assert_eq!(selected(&state), "worker");
    typed(&mut state, "a");
    assert_eq!(state.container_rows().len(), 4);
    typed(&mut state, "2");
    assert_eq!(state.screen, Screen::Images);
    typed(&mut state, "1");
    assert_eq!(state.screen, Screen::Containers);

    typed(&mut state, "g");
    let effects = typed(&mut state, "l");
    assert_eq!(effects[..2], [Effect::Inspect("id-web".into()), Effect::OpenLogs { id: "id-web".into(), stream: 1 }]);
}

#[test]
fn keys_in_an_open_container() {
    let mut state = loaded(80, 24);
    open(&mut state);
    assert_eq!(typed(&mut state, "12aplq/"), [Effect::Quit]);
    assert_eq!((state.screen, state.mode.clone()), (Screen::Containers, Mode::Normal));

    for (code, tab) in [
        (KeyCode::Tab, Tab::Stats),
        (KeyCode::Tab, Tab::Details),
        (KeyCode::Tab, Tab::Logs),
        (KeyCode::BackTab, Tab::Details),
        (KeyCode::BackTab, Tab::Stats),
    ] {
        let effects = key(&mut state, code);
        assert_eq!(state.open.as_ref().unwrap().tab, tab);
        let inspects = if tab == Tab::Details { vec![Effect::Inspect("id-web".into())] } else { Vec::new() };
        assert_eq!(effects, inspects);
    }
    // Nothing to move on the stats tab, and the list behind doesn't move either.
    typed(&mut state, "jG");
    assert_eq!(state.container_cursor.row, 0);

    assert_eq!(typed(&mut state, "e"), [Effect::Shell { id: "id-web".into(), name: "web".into() }]);
    assert_eq!(typed(&mut state, "s"), [act("web", Action::Stop)]);
    send(&mut state, Message::ActionDone { id: "id-web".into(), action: Action::Stop, result: Ok(()) });
    assert_eq!(typed(&mut state, "r"), [act("web", Action::Restart)]);
    send(&mut state, Message::ActionDone { id: "id-web".into(), action: Action::Restart, result: Ok(()) });
    typed(&mut state, "d");
    assert!(matches!(state.mode, Mode::Confirm(_)));
    typed(&mut state, "n");
    typed(&mut state, "?");
    assert_eq!(state.mode, Mode::Help);
    key(&mut state, KeyCode::Esc);
    assert!(state.open.is_some());

    let effects = key(&mut state, KeyCode::Esc);
    assert_eq!(effects[0], Effect::CloseLogs);
    assert!(state.open.is_none());
}

#[test]
fn details_scroll_within_their_length() {
    let mut state = loaded(80, 10);
    open(&mut state);
    send(&mut state, Message::Inspected { id: "id-web".into(), result: Ok(inspect("web")) });
    key(&mut state, KeyCode::BackTab);
    let last = state.details_lines(NOW).len() - 6;
    let scroll = |state: &State| state.open.as_ref().unwrap().details_scroll;
    for (code, expected) in [
        (KeyCode::Down, 1),
        (KeyCode::PageDown, 7),
        (KeyCode::Char('G'), last),
        (KeyCode::Down, last),
        (KeyCode::Up, last - 1),
        (KeyCode::Char('g'), 0),
        (KeyCode::PageUp, 0),
    ] {
        key(&mut state, code);
        assert_eq!(scroll(&state), expected, "{code:?}");
    }
}

#[test]
fn keys_on_the_images_screen() {
    let mut state = loaded(80, 24);
    typed(&mut state, "2");
    assert_eq!(state.image_rows().len(), 3);
    for (code, row) in [
        (KeyCode::Down, 1),
        (KeyCode::PageDown, 2),
        (KeyCode::Char('k'), 1),
        (KeyCode::PageUp, 0),
        (KeyCode::Char('G'), 2),
        (KeyCode::Char('g'), 0),
    ] {
        key(&mut state, code);
        assert_eq!(state.image_cursor.row, row, "{code:?}");
    }
    assert_eq!(typed(&mut state, "lesra"), []);
    assert_eq!(key(&mut state, KeyCode::Enter), []);
    assert!(state.open.is_none() && state.show_stopped);
    typed(&mut state, "?x");
    typed(&mut state, "p");
    assert_eq!(state.mode, Mode::PullPrompt(String::new()));
    key(&mut state, KeyCode::Esc);
    assert_eq!(state.mode, Mode::Normal);
    typed(&mut state, "1");
    assert_eq!(state.screen, Screen::Containers);
}

#[test]
fn selection_follows_the_id_and_then_the_row() {
    let mut state = loaded(80, 24);
    typed(&mut state, "j");
    let mut list = containers();
    list.reverse();
    send(&mut state, Message::Containers(list));
    assert_eq!((selected(&state), state.container_cursor.row), ("db", 2));

    let mut list = containers();
    list.remove(1);
    send(&mut state, Message::Containers(list.clone()));
    // db was at row 2, where job is now.
    assert_eq!(selected(&state), "job");
    list.truncate(2);
    send(&mut state, Message::Containers(list));
    assert_eq!(selected(&state), "worker");
    send(&mut state, Message::Containers(Vec::new()));
    send(&mut state, Message::Containers(containers()));
    assert_eq!(selected(&state), "worker");
}

#[test]
fn image_selection_follows_the_tag() {
    let mut state = loaded(80, 24);
    typed(&mut state, "2j");
    let mut list = images();
    list.reverse();
    send(&mut state, Message::Images(list));
    assert_eq!(state.image_cursor.row, 2);
    assert_eq!(state.image_cursor.key.as_ref().and_then(|k| k.1.as_deref()), Some("nginx:1.27"));
}

#[test]
fn filtering_matches_name_or_image_and_clears() {
    let mut state = loaded(80, 24);
    typed(&mut state, "/");
    // `q` is text here, not a command. Nothing matches it, so no stats are wanted.
    assert_eq!(typed(&mut state, "q"), [Effect::WatchStats(BTreeSet::new())]);
    assert_eq!(state.mode, Mode::Filter("q".into()));
    assert_eq!(state.container_rows().len(), 0);
    key(&mut state, KeyCode::Backspace);
    typed(&mut state, "POST");
    assert_eq!(state.container_rows().len(), 1);
    assert_eq!(selected(&state), "db");
    key(&mut state, KeyCode::Enter);
    assert_eq!((state.mode.clone(), state.container_filter.as_str()), (Mode::Normal, "POST"));
    assert_eq!(state.container_rows().len(), 1);
    // The images screen has its own.
    typed(&mut state, "2");
    assert_eq!(state.image_rows().len(), 3);
    typed(&mut state, "/1.2");
    assert_eq!(state.image_rows().len(), 1);
    key(&mut state, KeyCode::Esc);
    assert_eq!(state.image_rows().len(), 3);
    typed(&mut state, "1");
    key(&mut state, KeyCode::Esc);
    assert_eq!(state.container_rows().len(), 4);
    assert_eq!(selected(&state), "db");
    typed(&mut state, "/WeB");
    assert_eq!(state.container_rows().len(), 1);
}

#[test]
fn removing_asks_first() {
    let mut state = loaded(80, 24);
    typed(&mut state, "d");
    let running = Removal::Container { id: "id-web".into(), name: "web".into(), running: true };
    assert_eq!(state.mode, Mode::Confirm(running));
    for cancel in ['n', 'q', 'Y'] {
        assert_eq!(typed(&mut state, &cancel.to_string()), []);
        assert_eq!(state.mode, Mode::Normal);
        typed(&mut state, "d");
    }
    assert_eq!(typed(&mut state, "y"), [act("web", Action::Remove { force: true })]);

    typed(&mut state, "Gd");
    let stopped = Removal::Container { id: "id-job".into(), name: "job".into(), running: false };
    assert_eq!(state.mode, Mode::Confirm(stopped));
    assert_eq!(typed(&mut state, "y"), [act("job", Action::Remove { force: false })]);
}

#[test]
fn removing_images_names_the_tag_or_the_id() {
    let mut state = loaded(80, 24);
    typed(&mut state, "2jd");
    let effects = typed(&mut state, "y");
    assert_eq!(effects, [Effect::RemoveImage { name: "nginx:1.27".into(), target: "nginx:1.27".into() }]);
    typed(&mut state, "Gd");
    let effects = typed(&mut state, "y");
    let id = format!("sha256:{:0<64}", "b2");
    assert_eq!(effects, [Effect::RemoveImage { name: "b20000000000".into(), target: id }]);
    typed(&mut state, "d");
    assert_eq!(typed(&mut state, "n"), []);

    send(&mut state, Message::ImageRemoved { name: "x".into(), result: Err("image is in use".into()) });
    assert_eq!(message(&state), "remove x failed: image is in use");
}

#[test]
fn a_second_action_is_refused_until_the_first_is_done() {
    let mut state = loaded(80, 24);
    typed(&mut state, "s");
    for keys in ["s", "r", "d"] {
        assert_eq!(typed(&mut state, keys), []);
        assert_eq!(message(&state), "web is still stopping");
        assert_eq!(state.mode, Mode::Normal);
    }
    // A reload doesn't end it.
    send(&mut state, Message::Containers(containers()));
    assert_eq!(state.in_flight.len(), 1);
    let done = Message::ActionDone { id: "id-web".into(), action: Action::Stop, result: Err("no\nway".into()) };
    send(&mut state, done);
    assert_eq!(message(&state), "stop web failed: no; way");
    assert_eq!(typed(&mut state, "r"), [act("web", Action::Restart)]);
}

#[test]
fn everything_is_refused_while_disconnected() {
    let mut state = loaded(80, 24);
    send(&mut state, Message::Disconnected("broken pipe".into()));
    assert_eq!(message(&state), "lost the connection: broken pipe");
    for keys in ["s", "r", "d", "e"] {
        assert_eq!(typed(&mut state, keys), [], "{keys}");
        assert_eq!(message(&state), "not connected to the daemon");
        assert_eq!(state.mode, Mode::Normal);
    }
    typed(&mut state, "2");
    for keys in ["d", "p"] {
        assert_eq!(typed(&mut state, keys), []);
        assert_eq!(state.mode, Mode::Normal);
    }
    send(&mut state, Message::Connected);
    typed(&mut state, "pa");
    // Lost between the question and the answer.
    send(&mut state, Message::Disconnected("x".into()));
    assert_eq!(key(&mut state, KeyCode::Enter), []);
    assert_eq!(state.pull_running(), None);
}

#[test]
fn a_shell_needs_a_running_container() {
    let mut state = loaded(80, 24);
    typed(&mut state, "G");
    assert_eq!(typed(&mut state, "e"), []);
    assert_eq!(message(&state), "job is not running");
    send(&mut state, Message::ShellEnded { error: Some("sh: \x1b[31mnot found\n".into()) });
    assert_eq!(message(&state), "sh: not found");
}

#[test]
fn a_pull_from_start_to_finish() {
    let mut state = loaded(80, 24);
    typed(&mut state, "2p");
    assert_eq!(key(&mut state, KeyCode::Enter), []);
    assert_eq!(state.pull_running(), None);
    typed(&mut state, "p alpine q ");
    assert_eq!(key(&mut state, KeyCode::Enter), [Effect::Pull("alpine q".into())]);
    assert_eq!(state.pull_running(), Some("alpine q"));
    typed(&mut state, "p");
    assert_eq!(state.mode, Mode::Normal);
    assert_eq!(message(&state), "already pulling alpine q");

    let progress = |state: &mut State, p| send(state, Message::Pull(p));
    let resolved = PullProgress::Resolved { reference: "alpine".into(), manifest_digest: "m".into(), layers: 2 };
    progress(&mut state, resolved);
    progress(&mut state, PullProgress::LayerExists { digest: "a".into() });
    progress(&mut state, PullProgress::LayerDownloading { digest: "b".into(), current: 1000, total: 2000 });
    assert_eq!(state.pull.as_ref().unwrap().text(), "Pulling alpine q: 1/2 layers, 1kB / 2kB");
    progress(&mut state, PullProgress::LayerDone { digest: "b".into() });
    assert_eq!(state.pull_running(), Some("alpine q"));
    progress(&mut state, PullProgress::Done { image_id: "x".into() });
    assert_eq!(state.pull_running(), None);
    assert_eq!(message(&state), "Pulled alpine q");

    typed(&mut state, "px");
    key(&mut state, KeyCode::Enter);
    progress(&mut state, PullProgress::Error { message: "not found".into() });
    assert_eq!(state.pull_running(), None);
    assert_eq!(message(&state), "pull x failed: not found");
}

#[test]
fn messages_expire_after_five_seconds_or_at_a_key() {
    let mut state = loaded(80, 24);
    typed(&mut state, "Ge");
    update(&mut state, Message::Tick, NOW + 5 * S - 1);
    assert!(state.message.is_some());
    update(&mut state, Message::Tick, NOW + 5 * S);
    assert!(state.message.is_none());

    typed(&mut state, "e");
    typed(&mut state, "k");
    assert!(state.message.is_none());
    assert_eq!(selected(&state), "worker");
}

#[test]
fn ctrl_c_quits_in_every_mode() {
    for keys in ["", "/", "2p", "d", "?"] {
        let mut state = loaded(80, 24);
        typed(&mut state, keys);
        assert_eq!(ctrl_c(&mut state), [Effect::Quit], "{keys}");
    }
    let mut state = loaded(30, 8);
    assert_eq!(ctrl_c(&mut state), [Effect::Quit]);
    assert_eq!(typed(&mut state, "sd"), []);
    assert_eq!(typed(&mut state, "q"), [Effect::Quit]);
}

#[test]
fn stats_cover_the_running_containers_on_screen() {
    let mut state = State::new(80, 10, false);
    let mut list: Vec<_> = (0..10).map(|i| container(&format!("c{i}"), "x", i != 1)).collect();
    assert_eq!(send(&mut state, Message::Containers(list.clone())), []);
    // Six rows are visible, one of them not running.
    let effects = send(&mut state, Message::Connected);
    assert_eq!(effects, [Effect::WatchStats(ids(&["c0", "c2", "c3", "c4", "c5"]))]);
    assert_eq!(send(&mut state, Message::Tick), []);
    assert_eq!(typed(&mut state, "j"), []);

    send(&mut state, Message::Stats { id: "id-c0".into(), sample: sample(1.0, 1) });
    send(&mut state, Message::Stats { id: "id-c9".into(), sample: sample(1.0, 1) });
    assert_eq!(state.samples.keys().collect::<Vec<_>>(), ["id-c0"]);

    let effects = typed(&mut state, "G");
    assert_eq!(effects, [Effect::WatchStats(ids(&["c4", "c5", "c6", "c7", "c8", "c9"]))]);
    assert!(state.samples.is_empty());

    let effects = send(&mut state, Message::Resize { cols: 80, rows: 12 });
    assert_eq!(effects, [Effect::WatchStats(ids(&["c2", "c3", "c4", "c5", "c6", "c7", "c8", "c9"]))]);
    let effects = send(&mut state, Message::Resize { cols: 80, rows: 8 });
    assert_eq!(effects, [Effect::WatchStats(BTreeSet::new())]);
    send(&mut state, Message::Resize { cols: 80, rows: 10 });

    assert_eq!(typed(&mut state, "2"), [Effect::WatchStats(BTreeSet::new())]);
    assert_eq!(typed(&mut state, "1").len(), 1);

    let effects = key(&mut state, KeyCode::Enter);
    assert!(effects.contains(&Effect::WatchStats(ids(&["c9"]))), "{effects:?}");
    for i in 0..MAX_SAMPLES + 5 {
        send(&mut state, Message::Stats { id: "id-c9".into(), sample: sample(i as f64, 1) });
    }
    assert_eq!(state.samples["id-c9"].len(), MAX_SAMPLES);
    assert_eq!(state.samples["id-c9"][0].cpu_percent, 5.0);

    // A stream that ended is asked for again at the next reload, not at once.
    let ended = Message::StatsEnded { id: "id-c9".into(), error: Some("boom".into()) };
    assert_eq!(send(&mut state, ended), []);
    assert_eq!(state.stats_failed["id-c9"].as_deref(), Some("boom"));
    let effects = send(&mut state, Message::Containers(list.clone()));
    assert_eq!(effects, [Effect::WatchStats(ids(&["c9"]))]);
    assert_eq!(send(&mut state, Message::Containers(list.clone())), []);

    let effects = send(&mut state, Message::Disconnected("x".into()));
    assert_eq!(effects, [Effect::WatchStats(BTreeSet::new())]);
    let effects = send(&mut state, Message::Connected);
    assert_eq!(effects, [Effect::WatchStats(ids(&["c9"]))]);

    list[9] = container("c9", "x", false);
    let effects = send(&mut state, Message::Containers(list));
    assert!(effects.contains(&Effect::WatchStats(BTreeSet::new())));
}

#[test]
fn samples_survive_a_lost_connection() {
    let mut state = loaded(80, 24);
    for name in ["web", "db"] {
        send(&mut state, Message::Stats { id: format!("id-{name}"), sample: sample(1.0, 1) });
    }
    let effects = send(&mut state, Message::Disconnected("x".into()));
    assert_eq!(effects, [Effect::WatchStats(BTreeSet::new())]);
    // The streams closing and keys pressed meanwhile change nothing.
    send(&mut state, Message::StatsEnded { id: "id-web".into(), error: Some("closed".into()) });
    assert_eq!(typed(&mut state, "j21"), []);
    assert_eq!(state.samples.keys().collect::<Vec<_>>(), ["id-db", "id-web"]);
    assert!(state.stats_failed.is_empty());

    let effects = send(&mut state, Message::Connected);
    assert_eq!(effects, [Effect::WatchStats(ids(&["web", "db", "worker"]))]);
    let effects = send(&mut state, Message::Containers(with_running("db", false)));
    assert_eq!(effects, [Effect::WatchStats(ids(&["web", "worker"]))]);
    assert_eq!(state.samples.keys().collect::<Vec<_>>(), ["id-web"]);
}

#[test]
fn a_removed_container_closes_with_a_message() {
    let mut state = loaded(80, 24);
    open(&mut state);
    let mut list = containers();
    list.remove(0);
    let effects = send(&mut state, Message::Containers(list));
    assert_eq!(effects[0], Effect::CloseLogs);
    assert!(state.open.is_none());
    assert_eq!(message(&state), "web was removed");
}

#[test]
fn an_outdated_log_stream_is_ignored() {
    let mut state = loaded(80, 24);
    let first = open(&mut state);
    key(&mut state, KeyCode::Esc);
    let second = open(&mut state);
    assert!(second > first);
    lines(&mut state, first, 0..3);
    send(&mut state, Message::LogsEnded { stream: first, error: Some("old".into()) });
    let log = &state.open.as_ref().unwrap().log;
    assert_eq!((log.buf.end(), log.ended, log.error.as_deref()), (0, false, None));
}

#[test]
fn logs_reopen_after_a_restart() {
    let mut state = loaded(80, 24);
    let stream = open(&mut state);
    lines(&mut state, stream, 0..3);
    // Running with a live stream: nothing to do.
    assert_eq!(send(&mut state, Message::Containers(containers())), []);
    send(&mut state, Message::LogsEnded { stream, error: None });
    let effects = send(&mut state, Message::Containers(with_running("web", false)));
    assert!(!effects.iter().any(|e| matches!(e, Effect::OpenLogs { .. })), "{effects:?}");
    assert_eq!(state.log_footer(), ["-- container exited with code 0"]);

    let effects = send(&mut state, Message::Containers(containers()));
    assert!(effects.contains(&Effect::OpenLogs { id: "id-web".into(), stream: stream + 1 }), "{effects:?}");
    assert!(state.log_footer().is_empty());
    let end = |state: &State| state.open.as_ref().unwrap().log.buf.end();
    assert_eq!(end(&state), 3);
    lines(&mut state, stream + 1, 0..1);
    assert_eq!(end(&state), 1);

    // A stream that can't be opened keeps the old lines and says why.
    send(&mut state, Message::LogsEnded { stream: stream + 1, error: None });
    send(&mut state, Message::Containers(containers()));
    send(&mut state, Message::LogsEnded { stream: stream + 2, error: Some("no".into()) });
    assert_eq!(end(&state), 1);
    assert_eq!(state.log_footer(), ["-- log stream failed: no"]);
}

#[test]
fn a_scrolled_log_holds_still() {
    let mut state = loaded(80, 14);
    let stream = open(&mut state);
    let paused = |state: &State| state.open.as_ref().unwrap().log.new_lines();
    key(&mut state, KeyCode::Up);
    assert_eq!(paused(&state), None);

    lines(&mut state, stream, 0..100);
    assert_eq!(state.log_top(), 90);
    key(&mut state, KeyCode::Up);
    key(&mut state, KeyCode::PageUp);
    assert_eq!((state.log_top(), paused(&state)), (79, Some(0)));
    lines(&mut state, stream, 100..150);
    assert_eq!((state.log_top(), paused(&state)), (79, Some(50)));
    key(&mut state, KeyCode::Down);
    assert_eq!(state.log_top(), 80);

    // The line at the top is dropped: the oldest one left takes its place.
    lines(&mut state, stream, 150..crate::logbuf::MAX_LINES + 200);
    assert_eq!(state.log_top(), 200);
    key(&mut state, KeyCode::Down);
    assert_eq!(state.log_top(), 201);
    typed(&mut state, "g");
    assert_eq!(state.log_top(), 200);
    typed(&mut state, "G");
    assert_eq!(paused(&state), None);
    assert_eq!(state.log_top(), crate::logbuf::MAX_LINES as u64 + 190);
    // Scrolling down to the bottom follows again.
    key(&mut state, KeyCode::Up);
    key(&mut state, KeyCode::PageDown);
    assert_eq!(paused(&state), None);
}

#[test]
fn logs_scroll_sideways_as_far_as_the_longest_line() {
    let mut state = loaded(80, 24);
    let stream = open(&mut state);
    let hscroll = |state: &State| state.open.as_ref().unwrap().log.hscroll;
    key(&mut state, KeyCode::Right);
    assert_eq!(hscroll(&state), 0);
    send(&mut state, Message::Logs { stream, frames: vec![Frame::Stdout(vec![b'x'; 20])] });
    for expected in [8, 16, 19, 19] {
        key(&mut state, KeyCode::Right);
        assert_eq!(hscroll(&state), expected);
    }
    key(&mut state, KeyCode::Left);
    assert_eq!(hscroll(&state), 11);
}

#[test]
fn text_from_the_daemon_is_cleaned_on_the_way_in() {
    let mut state = State::new(80, 24, false);
    let mut c = container("\x1b[31mx", "i\x07mg", true);
    c.state.error = Some("a\x1b[2Jb".into());
    send(&mut state, Message::Containers(vec![c]));
    let c = &state.containers[0];
    assert_eq!((c.name.as_str(), c.image.as_str(), c.state.error.as_deref()), ("x", "img", Some("ab")));
    key(&mut state, KeyCode::Enter);
    let mut details = inspect("web");
    details.env = vec!["A=\x1b]0;t\x07b\n".into()];
    send(&mut state, Message::Inspected { id: c_id(), result: Ok(details) });
    assert!(state.details_lines(NOW).iter().all(|line| !line.chars().any(char::is_control)));
}

fn c_id() -> String {
    "id-\x1b[31mx".into()
}

/// xorshift64, so a failure can be reproduced without a dependency.
struct Random(u64);

impl Random {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }

    fn chance(&mut self) -> bool {
        self.below(2) == 0
    }

    fn pick<'a>(&mut self, list: &[&'a str]) -> &'a str {
        list[self.below(list.len() as u64) as usize]
    }
}

fn random_message(r: &mut Random, streams: u64) -> Message {
    const NAMES: [&str; 6] = ["web", "db", "job", "漢字漢字漢字漢字漢字漢字", "\x1b[31mx", ""];
    let text = |r: &mut Random| r.pick(&NAMES).to_string();
    let id = |r: &mut Random| format!("id-{}", r.pick(&NAMES));
    let error = |r: &mut Random| r.chance().then(|| text(r));
    let stream = |r: &mut Random| streams.saturating_sub(r.below(2));
    match r.below(24) {
        0..=9 => {
            let codes = [
                KeyCode::Enter,
                KeyCode::Esc,
                KeyCode::Tab,
                KeyCode::BackTab,
                KeyCode::Up,
                KeyCode::Down,
                KeyCode::Left,
                KeyCode::Right,
                KeyCode::PageUp,
                KeyCode::PageDown,
                KeyCode::Backspace,
            ];
            let chars: Vec<char> = "12jkgGlesrda/p?qy漢 ".chars().collect();
            let code = match r.below(30) {
                n if (n as usize) < codes.len() => codes[n as usize],
                _ => KeyCode::Char(chars[r.below(chars.len() as u64) as usize]),
            };
            let modifiers = if r.below(50) == 0 { KeyModifiers::CONTROL } else { KeyModifiers::NONE };
            Message::Key(KeyEvent::new(code, modifiers))
        }
        10 => Message::Resize { cols: r.below(200) as u16 + 1, rows: r.below(60) as u16 + 1 },
        11 => Message::Tick,
        12 => {
            if r.below(4) == 0 {
                Message::Disconnected(text(r))
            } else {
                Message::Connected
            }
        }
        13 => Message::Containers(
            (0..r.below(8))
                .map(|_| {
                    let mut c = container(r.pick(&NAMES), r.pick(&NAMES), r.chance());
                    if r.chance() {
                        c.ports = vec!["127.0.0.1:8080:80".parse().unwrap()];
                    }
                    c
                })
                .collect(),
        ),
        14 => {
            let mut list = images();
            list.truncate(r.below(3) as usize);
            Message::Images(list)
        }
        15 => {
            let cpu = [0.0, 3.5, 1e300, f64::NAN, -1.0][r.below(5) as usize];
            let memory = if r.below(10) == 0 { u64::MAX } else { r.below(1 << 30) };
            Message::Stats { id: id(r), sample: sample(cpu, memory) }
        }
        16 => Message::StatsEnded { id: id(r), error: error(r) },
        17 => {
            let name = text(r);
            let result = if r.chance() { Ok(inspect(&name)) } else { Err(text(r)) };
            Message::Inspected { id: id(r), result }
        }
        18 => {
            let frames = (0..r.below(30))
                .map(|_| {
                    let bytes =
                        format!("{}\t{}{}", text(r), "y".repeat(r.below(90) as usize), r.pick(&["\n", "\r", ""]));
                    if r.chance() { Frame::Stdout(bytes.into_bytes()) } else { Frame::Stderr(bytes.into_bytes()) }
                })
                .collect();
            Message::Logs { stream: stream(r), frames }
        }
        19 => Message::LogsEnded { stream: stream(r), error: error(r) },
        20 => {
            let result = if r.chance() { Ok(()) } else { Err(text(r)) };
            Message::ActionDone { id: id(r), action: Action::Stop, result }
        }
        21 => Message::Pull(match r.below(4) {
            0 => PullProgress::Resolved { reference: text(r), manifest_digest: text(r), layers: r.below(5) as usize },
            1 => PullProgress::LayerDownloading { digest: text(r), current: u64::MAX, total: u64::MAX },
            2 => PullProgress::LayerDone { digest: text(r) },
            _ => PullProgress::Error { message: text(r) },
        }),
        22 => Message::ImageRemoved { name: text(r), result: Err(text(r)) },
        _ => Message::ShellEnded { error: error(r) },
    }
}

#[test]
fn never_panics() {
    // 200,000 messages, shared between threads because a debug build draws slowly.
    std::thread::scope(|scope| {
        for seed in 1..=8u64 {
            scope.spawn(move || random_run(seed.wrapping_mul(0x2545_f491_4f6c_dd1d), 25_000));
        }
    });
}

fn random_run(seed: u64, messages: u32) {
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    let mut r = Random(seed);
    let mut state = State::new(80, 24, true);
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    let mut now = NOW;
    for i in 0..messages {
        now += r.below(S);
        // Some runs without colour, and always starting again from a usable window.
        if i % 5_000 == 0 {
            state = State::new(80, 24, r.chance());
        }
        let message = random_message(&mut r, state.streams);
        update(&mut state, message, now);
        // Usually the size the state knows, sometimes any other.
        let (cols, rows) =
            if r.below(4) == 0 { (r.below(200) as u16 + 1, r.below(60) as u16 + 1) } else { (state.cols, state.rows) };
        let size = terminal.backend().buffer().area;
        if (size.width, size.height) != (cols, rows) {
            terminal.backend_mut().resize(cols, rows);
        }
        terminal.draw(|frame| crate::view::draw(&state, frame, now)).unwrap();
    }
}

#[test]
fn a_restarting_container_counts_as_active_but_has_no_shell() {
    let mut state = State::new(80, 24, false);
    let mut flapping = container("flap", "alpine", false);
    flapping.state.status = ContainerStatus::Restarting;
    send(&mut state, Message::Connected);
    send(&mut state, Message::Containers(vec![flapping]));
    // Listed without `a`, as `ps` lists it.
    assert_eq!(selected(&state), "flap");
    // `s` cancels the restart loop rather than starting it again.
    assert_eq!(typed(&mut state, "s"), [act("flap", Action::Stop)]);
    send(&mut state, Message::ActionDone { id: "id-flap".into(), action: Action::Stop, result: Ok(()) });
    assert_eq!(typed(&mut state, "e"), []);
    assert_eq!(message(&state), "flap is not running");
}
