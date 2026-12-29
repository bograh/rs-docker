//! What each key does.

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use unicode_width::UnicodeWidthStr;

use super::{Action, Effect, Link, LogView, Mode, Open, Removal, Screen, State, Tab, active, running};

/// Columns moved by one press of `←` or `→`.
const HSCROLL: usize = 8;
/// Longest filter or image name that can be typed.
const MAX_INPUT: usize = 256;

#[derive(Clone, Copy)]
enum Move {
    Up(usize),
    Down(usize),
    First,
    Last,
}

impl State {
    pub(super) fn key(&mut self, key: KeyEvent, now_ns: u64, effects: &mut Vec<Effect>) {
        if key.kind == KeyEventKind::Release {
            return;
        }
        // Any key dismisses the message, and still does its job.
        self.message = None;
        if key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) {
            if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
                effects.push(Effect::Quit);
            }
            return;
        }
        // Keys must not act on things that can't be seen.
        if self.too_small() {
            if key.code == KeyCode::Char('q') {
                effects.push(Effect::Quit);
            }
            return;
        }
        match std::mem::replace(&mut self.mode, Mode::Normal) {
            Mode::Normal => self.normal_key(key.code, now_ns, effects),
            Mode::Filter(mut text) => match key.code {
                KeyCode::Enter => match self.screen {
                    Screen::Containers => self.container_filter = text,
                    Screen::Images => self.image_filter = text,
                },
                KeyCode::Esc => {}
                code => {
                    edit(&mut text, code);
                    self.mode = Mode::Filter(text);
                }
            },
            Mode::PullPrompt(mut text) => match key.code {
                KeyCode::Enter => self.start_pull(text.trim(), now_ns, effects),
                KeyCode::Esc => {}
                code => {
                    edit(&mut text, code);
                    self.mode = Mode::PullPrompt(text);
                }
            },
            Mode::Confirm(removal) => {
                if key.code == KeyCode::Char('y') {
                    self.remove(removal, now_ns, effects);
                }
            }
            Mode::Help => {
                if key.code == KeyCode::Char('q') {
                    effects.push(Effect::Quit);
                }
            }
        }
    }

    fn normal_key(&mut self, code: KeyCode, now_ns: u64, effects: &mut Vec<Effect>) {
        let page = self.body_height().max(1);
        match code {
            KeyCode::Char('q') => effects.push(Effect::Quit),
            KeyCode::Char('?') => self.mode = Mode::Help,
            KeyCode::Up | KeyCode::Char('k') => self.go(Move::Up(1), now_ns),
            KeyCode::Down | KeyCode::Char('j') => self.go(Move::Down(1), now_ns),
            KeyCode::PageUp => self.go(Move::Up(page), now_ns),
            KeyCode::PageDown => self.go(Move::Down(page), now_ns),
            KeyCode::Char('g') => self.go(Move::First, now_ns),
            KeyCode::Char('G') => self.go(Move::Last, now_ns),
            KeyCode::Char('e') => self.shell(now_ns, effects),
            KeyCode::Char('s') => {
                let action = self.target().map(|(_, _, up)| if up { Action::Stop } else { Action::Start });
                if let Some(action) = action {
                    self.act(action, now_ns, effects);
                }
            }
            KeyCode::Char('r') => self.act(Action::Restart, now_ns, effects),
            KeyCode::Char('d') => self.ask_removal(now_ns),
            code if self.open.is_some() => self.container_key(code, effects),
            code => self.list_key(code, now_ns, effects),
        }
    }

    fn list_key(&mut self, code: KeyCode, now_ns: u64, effects: &mut Vec<Effect>) {
        match (self.screen, code) {
            (_, KeyCode::Char('1')) => self.screen = Screen::Containers,
            (_, KeyCode::Char('2')) => self.screen = Screen::Images,
            (screen, KeyCode::Char('/')) => self.mode = Mode::Filter(self.filter(screen).to_string()),
            (Screen::Containers, KeyCode::Esc) => self.container_filter.clear(),
            (Screen::Images, KeyCode::Esc) => self.image_filter.clear(),
            (Screen::Containers, KeyCode::Enter | KeyCode::Char('l')) => self.open_selected(effects),
            (Screen::Containers, KeyCode::Char('a')) => self.show_stopped = !self.show_stopped,
            // A refusal leaves its message and falls through to doing nothing.
            (Screen::Images, KeyCode::Char('p')) if !self.refuse_pull(now_ns) => {
                self.mode = Mode::PullPrompt(String::new());
            }
            _ => {}
        }
    }

    fn container_key(&mut self, code: KeyCode, effects: &mut Vec<Effect>) {
        match code {
            KeyCode::Esc => self.close_container(effects),
            KeyCode::Tab => self.switch_tab(1, effects),
            KeyCode::BackTab => self.switch_tab(2, effects),
            KeyCode::Left | KeyCode::Right => self.sideways(code == KeyCode::Right),
            _ => {}
        }
    }

    fn open_selected(&mut self, effects: &mut Vec<Effect>) {
        let rows = self.container_rows();
        let Some(c) = rows.get(self.container_cursor.row) else { return };
        let (id, name) = (c.id.clone(), c.name.clone());
        self.open = Some(Open {
            id: id.clone(),
            name,
            tab: Tab::Logs,
            inspect: None,
            details_scroll: 0,
            log: LogView::default(),
        });
        effects.push(Effect::Inspect(id));
        self.open_logs(effects);
    }

    /// Moves `step` tabs forwards, of three.
    fn switch_tab(&mut self, step: usize, effects: &mut Vec<Effect>) {
        const TABS: [Tab; 3] = [Tab::Logs, Tab::Stats, Tab::Details];
        let Some(open) = &mut self.open else { return };
        let now = TABS.iter().position(|tab| *tab == open.tab).unwrap_or(0);
        open.tab = TABS[(now + step) % TABS.len()];
        if open.tab == Tab::Details {
            effects.push(Effect::Inspect(open.id.clone()));
        }
    }

    fn sideways(&mut self, right: bool) {
        let top = self.log_top();
        let height = self.body_height() as u64;
        let Some(open) = self.open.as_mut().filter(|open| open.tab == Tab::Logs) else { return };
        let log = &mut open.log;
        log.hscroll = if right {
            let longest = (top..top.saturating_add(height))
                .filter_map(|n| log.buf.get(n))
                .map(|line| line.text.width())
                .max()
                .unwrap_or(0);
            (log.hscroll + HSCROLL).min(longest.saturating_sub(1).max(log.hscroll))
        } else {
            log.hscroll.saturating_sub(HSCROLL)
        };
    }

    fn go(&mut self, to: Move, now_ns: u64) {
        let apply = |at: usize| match to {
            Move::Up(n) => at.saturating_sub(n),
            Move::Down(n) => at.saturating_add(n),
            Move::First => 0,
            Move::Last => usize::MAX,
        };
        match self.open.as_ref().map(|open| open.tab) {
            Some(Tab::Logs) => self.scroll_log(to),
            Some(Tab::Stats) => {}
            Some(Tab::Details) => {
                let last = self.details_lines(now_ns).len().saturating_sub(self.body_height());
                if let Some(open) = &mut self.open {
                    open.details_scroll = apply(open.details_scroll).min(last);
                }
            }
            None => match self.screen {
                Screen::Containers => {
                    let keys = self.container_keys();
                    self.container_cursor.move_to(apply(self.container_cursor.row), &keys);
                }
                Screen::Images => {
                    let keys = self.image_keys();
                    self.image_cursor.move_to(apply(self.image_cursor.row), &keys);
                }
            },
        }
    }

    /// Scrolling up stops following; reaching the bottom again resumes it.
    fn scroll_log(&mut self, to: Move) {
        let (top, bottom) = (self.log_top(), self.log_bottom());
        let Some(open) = &mut self.open else { return };
        let log = &mut open.log;
        let first = log.buf.first();
        let target = match to {
            Move::Up(n) => top.saturating_sub(n as u64).max(first),
            Move::Down(n) if log.top.is_some() => top.saturating_add(n as u64),
            Move::Down(_) | Move::Last => bottom,
            Move::First => first,
        };
        if target >= bottom {
            log.top = None;
        } else {
            if log.top.is_none() {
                log.paused_end = log.buf.end();
            }
            log.top = Some(target);
        }
    }

    /// The container that `e`, `s`, `r` and `d` work on: its ID, name, and whether it runs.
    fn target(&self) -> Option<(String, String, bool)> {
        let c = match &self.open {
            Some(open) => self.container(&open.id),
            None if self.screen == Screen::Containers => self.container_rows().get(self.container_cursor.row).copied(),
            None => None,
        }?;
        Some((c.id.clone(), c.name.clone(), active(c)))
    }

    /// Says why nothing can be asked of the daemon.
    fn refuse_offline(&mut self, now_ns: u64) -> bool {
        let offline = self.link != Link::Connected;
        if offline {
            self.notify("not connected to the daemon", now_ns);
        }
        offline
    }

    fn refuse_action(&mut self, id: &str, name: &str, now_ns: u64) -> bool {
        if self.refuse_offline(now_ns) {
            return true;
        }
        let Some(action) = self.in_flight.get(id) else { return false };
        let text = format!("{name} is still {}", action.progressive());
        self.notify(&text, now_ns);
        true
    }

    fn act(&mut self, action: Action, now_ns: u64, effects: &mut Vec<Effect>) {
        let Some((id, name, _)) = self.target() else { return };
        if !self.refuse_action(&id, &name, now_ns) {
            self.in_flight.insert(id.clone(), action);
            effects.push(Effect::Act { id, action });
        }
    }

    fn shell(&mut self, now_ns: u64, effects: &mut Vec<Effect>) {
        let Some((id, name, _)) = self.target() else { return };
        let up = self.container(&id).is_some_and(running);
        if self.refuse_offline(now_ns) {
        } else if !up {
            self.notify(&format!("{name} is not running"), now_ns);
        } else {
            effects.push(Effect::Shell { id, name });
        }
    }

    fn ask_removal(&mut self, now_ns: u64) {
        if let Some((id, name, up)) = self.target() {
            if !self.refuse_action(&id, &name, now_ns) {
                self.mode = Mode::Confirm(Removal::Container { id, name, running: up });
            }
        } else if self.open.is_none() && self.screen == Screen::Images {
            let rows = self.image_rows();
            let Some(image) = rows.get(self.image_cursor.row) else { return };
            let removal = match &image.tag {
                Some(tag) => Removal::Image { name: tag.clone(), target: tag.clone() },
                None => Removal::Image {
                    name: tug_client::format::short_id(&image.id).to_string(),
                    target: image.id.clone(),
                },
            };
            if !self.refuse_offline(now_ns) {
                self.mode = Mode::Confirm(removal);
            }
        }
    }

    /// Carries out a confirmed removal. Things may have changed since the question.
    fn remove(&mut self, removal: Removal, now_ns: u64, effects: &mut Vec<Effect>) {
        match removal {
            Removal::Container { id, name, running } => {
                if self.container(&id).is_none() {
                    self.notify(&format!("{name} was removed"), now_ns);
                } else if !self.refuse_action(&id, &name, now_ns) {
                    let action = Action::Remove { force: running };
                    self.in_flight.insert(id.clone(), action);
                    effects.push(Effect::Act { id, action });
                }
            }
            Removal::Image { name, target } => {
                if !self.refuse_offline(now_ns) {
                    effects.push(Effect::RemoveImage { name, target });
                }
            }
        }
    }

    fn refuse_pull(&mut self, now_ns: u64) -> bool {
        if self.refuse_offline(now_ns) {
            return true;
        }
        let Some(pull) = &self.pull else { return false };
        let text = format!("already pulling {}", pull.reference);
        self.notify(&text, now_ns);
        true
    }

    fn start_pull(&mut self, reference: &str, now_ns: u64, effects: &mut Vec<Effect>) {
        if reference.is_empty() || self.refuse_pull(now_ns) {
            return;
        }
        self.pull = Some(super::Pull {
            reference: reference.to_string(),
            layers: 0,
            done: Default::default(),
            downloading: Default::default(),
        });
        effects.push(Effect::Pull(reference.to_string()));
    }
}

fn edit(text: &mut String, code: KeyCode) {
    match code {
        KeyCode::Backspace => {
            text.pop();
        }
        KeyCode::Char(c) if !c.is_control() && text.len() < MAX_INPUT => text.push(c),
        _ => {}
    }
}
