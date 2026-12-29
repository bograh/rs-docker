//! The state of the interface and how messages change it. Nothing here does I/O or reads a clock:
//! [`update`] is told the time and answers with the [`Effect`]s to carry out.
//!
//! Text from the daemon or a container is cleaned as it enters the state, so drawing cannot forget.

mod keys;
#[cfg(test)]
mod tests;
#[cfg(test)]
pub(crate) mod testutil;

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ops::Range;

use crossterm::event::KeyEvent;
use tug_api::container::{ContainerInspect, ContainerState, ContainerStatus, ContainerSummary, StatsSample};
use tug_api::image::{ImageSummary, PullProgress};
use tug_api::stream::Frame;
use tug_client::format::{human_size, human_size_binary, repo_and_tag, short_id, status_text};

use crate::logbuf::{LogBuf, clean};

/// Smallest window the interface is drawn in.
pub(crate) const MIN_COLS: u16 = 40;
pub(crate) const MIN_ROWS: u16 = 10;
/// Stats samples kept per container: two minutes.
pub(crate) const MAX_SAMPLES: usize = 120;
const MESSAGE_NS: u64 = 5_000_000_000;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Action {
    Start,
    Stop,
    Restart,
    Remove { force: bool },
}

impl Action {
    fn verb(self) -> &'static str {
        match self {
            Action::Start => "start",
            Action::Stop => "stop",
            Action::Restart => "restart",
            Action::Remove { .. } => "remove",
        }
    }

    pub(crate) fn progressive(self) -> &'static str {
        match self {
            Action::Start => "starting",
            Action::Stop => "stopping",
            Action::Restart => "restarting",
            Action::Remove { .. } => "removing",
        }
    }
}

#[derive(Debug)]
pub enum Message {
    Key(KeyEvent),
    Resize {
        cols: u16,
        rows: u16,
    },
    Tick,
    Connected,
    Disconnected(String),
    Containers(Vec<ContainerSummary>),
    Images(Vec<ImageSummary>),
    Stats {
        id: String,
        sample: StatsSample,
    },
    StatsEnded {
        id: String,
        error: Option<String>,
    },
    Inspected {
        id: String,
        result: Result<Box<ContainerInspect>, String>,
    },
    Logs {
        stream: u64,
        frames: Vec<Frame>,
    },
    LogsEnded {
        stream: u64,
        error: Option<String>,
    },
    ActionDone {
        id: String,
        action: Action,
        result: Result<(), String>,
    },
    /// `Done` and `Error` both finish the pull.
    Pull(PullProgress),
    ImageRemoved {
        name: String,
        result: Result<(), String>,
    },
    ShellEnded {
        error: Option<String>,
    },
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Effect {
    /// The full set of containers whose stats are wanted from now on. A stream that has ended is
    /// started again when its container is in the set.
    WatchStats(BTreeSet<String>),
    /// Replaces any open log stream.
    OpenLogs {
        id: String,
        stream: u64,
    },
    CloseLogs,
    Inspect(String),
    Act {
        id: String,
        action: Action,
    },
    Pull(String),
    /// `target` is the tag, or the ID of an untagged image.
    RemoveImage {
        name: String,
        target: String,
    },
    Shell {
        id: String,
        name: String,
    },
    Quit,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Screen {
    Containers,
    Images,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Tab {
    Logs,
    Stats,
    Details,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) enum Link {
    /// Nothing has been heard from the daemon yet.
    Connecting,
    Connected,
    Lost,
}

/// What a removal prompt is about.
#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) enum Removal {
    Container { id: String, name: String, running: bool },
    Image { name: String, target: String },
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) enum Mode {
    Normal,
    /// The text being typed; it already filters the list.
    Filter(String),
    PullPrompt(String),
    Confirm(Removal),
    Help,
}

/// The selection of a list: it follows `key`, and falls back to the row number when that is gone.
#[derive(Clone, Debug)]
pub(crate) struct Cursor<K> {
    pub(crate) key: Option<K>,
    pub(crate) row: usize,
    offset: usize,
}

impl<K> Default for Cursor<K> {
    fn default() -> Self {
        Cursor { key: None, row: 0, offset: 0 }
    }
}

impl<K: Clone + PartialEq> Cursor<K> {
    /// Finds the selection again in a list that may have changed, and scrolls it into view.
    fn sync(&mut self, keys: &[K], height: usize) {
        // An empty list keeps the selection, so clearing a filter brings it back.
        if !keys.is_empty() {
            let found = self.key.as_ref().and_then(|key| keys.iter().position(|k| k == key));
            self.row = found.unwrap_or_else(|| self.row.min(keys.len() - 1));
            self.key = keys.get(self.row).cloned();
        }
        let lowest = (self.row + 1).saturating_sub(height.max(1));
        self.offset = self.offset.clamp(lowest, self.row.max(lowest)).min(keys.len().saturating_sub(height));
    }

    fn move_to(&mut self, row: usize, keys: &[K]) {
        if let Some(last) = keys.len().checked_sub(1) {
            self.row = row.min(last);
            self.key = keys.get(self.row).cloned();
        }
    }

    /// The rows of a list of `len` that are on screen. Drawing and the stats rule both use this.
    pub(crate) fn visible(&self, len: usize, height: usize) -> Range<usize> {
        let start = self.offset.min(len);
        start..start.saturating_add(height).min(len)
    }
}

/// One row of the images list: a tag, or an image without any.
#[derive(Clone, Debug)]
pub(crate) struct ImageRow {
    pub(crate) id: String,
    pub(crate) tag: Option<String>,
    pub(crate) created: Option<String>,
    pub(crate) size: u64,
}

impl ImageRow {
    pub(crate) fn repo_and_tag(&self) -> (String, String) {
        self.tag.as_deref().map_or_else(|| ("<none>".into(), "<none>".into()), repo_and_tag)
    }

    fn key(&self) -> (String, Option<String>) {
        (self.id.clone(), self.tag.clone())
    }
}

/// The log tab of the open container.
#[derive(Debug, Default)]
pub(crate) struct LogView {
    stream: u64,
    pub(crate) buf: LogBuf,
    /// `buf` still holds the previous stream's lines, to be dropped at the first message.
    replace: bool,
    ended: bool,
    pub(crate) error: Option<String>,
    /// Number of the line at the top; `None` while following.
    top: Option<u64>,
    /// `buf.end()` when following stopped.
    paused_end: u64,
    pub(crate) hscroll: usize,
}

impl LogView {
    fn start_replacement(&mut self) {
        if std::mem::take(&mut self.replace) {
            self.buf = LogBuf::new();
            self.top = None;
            self.hscroll = 0;
        }
    }

    /// Lines that arrived since following stopped.
    pub(crate) fn new_lines(&self) -> Option<u64> {
        self.top.map(|_| self.buf.end().saturating_sub(self.paused_end))
    }
}

/// The container that is open.
#[derive(Debug)]
pub(crate) struct Open {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) tab: Tab,
    pub(crate) inspect: Option<Result<Box<ContainerInspect>, String>>,
    pub(crate) details_scroll: usize,
    pub(crate) log: LogView,
}

#[derive(Debug)]
pub(crate) struct Pull {
    pub(crate) reference: String,
    layers: usize,
    done: BTreeSet<String>,
    downloading: BTreeMap<String, (u64, u64)>,
}

impl Pull {
    /// The progress line.
    pub(crate) fn text(&self) -> String {
        let mut text = format!("Pulling {}", self.reference);
        if self.layers == 0 {
            text.push('…');
            return text;
        }
        text += &format!(": {}/{} layers", self.done.len(), self.layers);
        if !self.downloading.is_empty() {
            let (current, total) = self
                .downloading
                .values()
                .fold((0u64, 0u64), |sum, v| (sum.0.saturating_add(v.0), sum.1.saturating_add(v.1)));
            text += &format!(", {} / {}", human_size(current), human_size(total));
        }
        text
    }
}

pub struct State {
    pub(crate) cols: u16,
    pub(crate) rows: u16,
    pub(crate) color: bool,
    pub(crate) link: Link,
    pub(crate) screen: Screen,
    pub(crate) mode: Mode,
    pub(crate) containers: Vec<ContainerSummary>,
    pub(crate) images: Vec<ImageRow>,
    pub(crate) container_cursor: Cursor<String>,
    pub(crate) image_cursor: Cursor<(String, Option<String>)>,
    pub(crate) container_filter: String,
    pub(crate) image_filter: String,
    pub(crate) show_stopped: bool,
    pub(crate) open: Option<Open>,
    pub(crate) samples: BTreeMap<String, VecDeque<StatsSample>>,
    /// Stats streams that ended, with their error, until the next list reload retries them.
    pub(crate) stats_failed: BTreeMap<String, Option<String>>,
    watched: BTreeSet<String>,
    rewatch: bool,
    pub(crate) in_flight: BTreeMap<String, Action>,
    pub(crate) pull: Option<Pull>,
    /// The text on the message line and when it goes away.
    pub(crate) message: Option<(String, u64)>,
    streams: u64,
}

impl State {
    pub fn new(cols: u16, rows: u16, color: bool) -> Self {
        State {
            cols,
            rows,
            color,
            link: Link::Connecting,
            screen: Screen::Containers,
            mode: Mode::Normal,
            containers: Vec::new(),
            images: Vec::new(),
            container_cursor: Cursor::default(),
            image_cursor: Cursor::default(),
            container_filter: String::new(),
            image_filter: String::new(),
            show_stopped: true,
            open: None,
            samples: BTreeMap::new(),
            stats_failed: BTreeMap::new(),
            watched: BTreeSet::new(),
            rewatch: false,
            in_flight: BTreeMap::new(),
            pull: None,
            message: None,
            streams: 0,
        }
    }

    /// The reference being pulled, if a pull is running.
    pub fn pull_running(&self) -> Option<&str> {
        self.pull.as_ref().map(|pull| pull.reference.as_str())
    }

    pub(crate) fn too_small(&self) -> bool {
        self.cols < MIN_COLS || self.rows < MIN_ROWS
    }

    /// Rows of a list, or of a tab's body: everything but the two lines above and below.
    pub(crate) fn body_height(&self) -> usize {
        if self.too_small() { 0 } else { usize::from(self.rows.saturating_sub(4)) }
    }

    /// The filter in force on a screen, including one still being typed.
    pub(crate) fn filter(&self, screen: Screen) -> &str {
        match &self.mode {
            Mode::Filter(text) if screen == self.screen => text,
            _ => match screen {
                Screen::Containers => &self.container_filter,
                Screen::Images => &self.image_filter,
            },
        }
    }

    pub(crate) fn container_rows(&self) -> Vec<&ContainerSummary> {
        let filter = self.filter(Screen::Containers).to_lowercase();
        let matches = |text: &str| text.to_lowercase().contains(&filter);
        self.containers
            .iter()
            .filter(|c| self.show_stopped || active(c))
            .filter(|c| matches(&c.name) || matches(&c.image))
            .collect()
    }

    pub(crate) fn image_rows(&self) -> Vec<&ImageRow> {
        let filter = self.filter(Screen::Images).to_lowercase();
        self.images
            .iter()
            .filter(|image| {
                let (repo, tag) = image.repo_and_tag();
                format!("{repo}:{tag}").to_lowercase().contains(&filter)
            })
            .collect()
    }

    fn container_keys(&self) -> Vec<String> {
        self.container_rows().iter().map(|c| c.id.clone()).collect()
    }

    fn image_keys(&self) -> Vec<(String, Option<String>)> {
        self.image_rows().iter().map(|image| image.key()).collect()
    }

    pub(crate) fn container(&self, id: &str) -> Option<&ContainerSummary> {
        self.containers.iter().find(|c| c.id == id)
    }

    /// Lines drawn after the log's own: how the stream and the container ended.
    pub(crate) fn log_footer(&self) -> Vec<String> {
        let Some(open) = &self.open else { return Vec::new() };
        let mut lines = Vec::new();
        if let Some(error) = &open.log.error {
            lines.push(format!("-- log stream failed: {error}"));
        }
        if let Some(c) = self.container(&open.id) {
            match c.state.status {
                ContainerStatus::Exited | ContainerStatus::Restarting => {
                    let code = c.state.exit_code.or(c.state.signal.map(|s| s.saturating_add(128))).unwrap_or(0);
                    lines.push(format!("-- container exited with code {code}"));
                }
                ContainerStatus::Dead => lines.push("-- container is dead".to_string()),
                ContainerStatus::Created | ContainerStatus::Running => {}
            }
        }
        lines
    }

    /// The top line when following the log.
    fn log_bottom(&self) -> u64 {
        let Some(open) = &self.open else { return 0 };
        let end = open.log.buf.end() + self.log_footer().len() as u64;
        end.saturating_sub(self.body_height() as u64).max(open.log.buf.first())
    }

    /// Number of the log line drawn at the top of the body. Footer lines follow `buf.end()`.
    pub(crate) fn log_top(&self) -> u64 {
        match &self.open {
            Some(Open { log: LogView { top: Some(top), buf, .. }, .. }) => (*top).max(buf.first()),
            _ => self.log_bottom(),
        }
    }

    /// The text of the details tab.
    pub(crate) fn details_lines(&self, now_ns: u64) -> Vec<String> {
        let Some(open) = &self.open else { return Vec::new() };
        match &open.inspect {
            None => vec!["Loading…".to_string()],
            Some(Err(error)) => vec![format!("Could not inspect the container: {error}")],
            Some(Ok(inspect)) => {
                // The list is reloaded more often than the details, so its state is the fresher.
                let state = self.container(&open.id).map_or(&inspect.state, |c| &c.state);
                details(inspect, state, now_ns)
            }
        }
    }

    fn notify(&mut self, text: &str, now_ns: u64) {
        let text: Vec<String> = text.lines().map(tidy).filter(|line| !line.is_empty()).collect();
        self.message = Some((text.join("; "), now_ns.saturating_add(MESSAGE_NS)));
    }

    fn open_logs(&mut self, effects: &mut Vec<Effect>) {
        let Some(open) = &mut self.open else { return };
        self.streams += 1;
        open.log.stream = self.streams;
        open.log.replace = true;
        open.log.ended = false;
        open.log.error = None;
        effects.push(Effect::OpenLogs { id: open.id.clone(), stream: self.streams });
    }

    fn close_container(&mut self, effects: &mut Vec<Effect>) {
        if self.open.take().is_some() {
            effects.push(Effect::CloseLogs);
        }
    }

    fn load_containers(&mut self, mut containers: Vec<ContainerSummary>, now_ns: u64, effects: &mut Vec<Effect>) {
        containers.iter_mut().for_each(scrub_summary);
        let previous = std::mem::replace(&mut self.containers, containers);
        if !self.stats_failed.is_empty() {
            self.stats_failed.clear();
            self.rewatch = true;
        }
        let Some(open) = &mut self.open else { return };
        let Some(current) = self.containers.iter().find(|c| c.id == open.id) else {
            let text = format!("{} was removed", open.name);
            self.close_container(effects);
            self.notify(&text, now_ns);
            return;
        };
        open.name.clone_from(&current.name);
        let changed = previous
            .iter()
            .find(|c| c.id == open.id)
            .is_some_and(|c| (c.state.status, c.state.started_at) != (current.state.status, current.state.started_at));
        if changed {
            effects.push(Effect::Inspect(open.id.clone()));
        }
        if running(current) && open.log.ended {
            self.open_logs(effects);
        }
    }

    fn load_images(&mut self, images: Vec<ImageSummary>) {
        self.images.clear();
        for image in images {
            let id = tidy(&image.id);
            let created = image.created.as_deref().map(tidy);
            let mut tags: Vec<Option<String>> = image.repo_tags.iter().map(|tag| Some(tidy(tag))).collect();
            if tags.is_empty() {
                tags.push(None);
            }
            for tag in tags {
                self.images.push(ImageRow { id: id.clone(), tag, created: created.clone(), size: image.size });
            }
        }
    }

    fn pull_progress(&mut self, progress: PullProgress, now_ns: u64) {
        let Some(pull) = &mut self.pull else { return };
        let finished = match progress {
            PullProgress::Resolved { layers, .. } => {
                pull.layers = layers;
                return;
            }
            PullProgress::LayerExists { digest } | PullProgress::LayerDone { digest } => {
                pull.downloading.remove(&digest);
                pull.done.insert(digest);
                return;
            }
            PullProgress::LayerDownloading { digest, current, total } => {
                pull.downloading.insert(digest, (current, total));
                return;
            }
            PullProgress::Done { .. } => format!("Pulled {}", pull.reference),
            PullProgress::Error { message } => format!("pull {} failed: {message}", pull.reference),
        };
        self.pull = None;
        self.notify(&finished, now_ns);
    }

    /// Restores what must hold after any change, and asks for different stats if need be.
    fn settle(&mut self, now_ns: u64, effects: &mut Vec<Effect>) {
        let height = self.body_height();
        let containers = self.container_keys();
        self.container_cursor.sync(&containers, height);
        let images = self.image_keys();
        self.image_cursor.sync(&images, height);
        if self.open.as_ref().is_some_and(|open| open.tab == Tab::Details) {
            let last = self.details_lines(now_ns).len().saturating_sub(height);
            if let Some(open) = &mut self.open {
                open.details_scroll = open.details_scroll.min(last);
            }
        }

        let wanted: BTreeSet<String> = if self.link != Link::Connected {
            BTreeSet::new()
        } else if let Some(open) = &self.open {
            self.container(&open.id).filter(|c| running(c)).map(|c| c.id.clone()).into_iter().collect()
        } else if self.screen == Screen::Containers {
            let rows = self.container_rows();
            let visible = self.container_cursor.visible(rows.len(), height);
            rows[visible].iter().filter(|c| running(c)).map(|c| c.id.clone()).collect()
        } else {
            BTreeSet::new()
        };
        // While the connection is lost, the last data stays on screen.
        if self.link != Link::Lost {
            self.samples.retain(|id, _| wanted.contains(id));
            self.stats_failed.retain(|id, _| wanted.contains(id));
        }
        let rewatch = std::mem::take(&mut self.rewatch);
        if wanted != self.watched || (rewatch && !wanted.is_empty()) {
            self.watched.clone_from(&wanted);
            effects.push(Effect::WatchStats(wanted));
        }
    }
}

/// Applies one message and says what to do about it.
pub fn update(state: &mut State, message: Message, now_ns: u64) -> Vec<Effect> {
    let mut effects = Vec::new();
    if state.message.as_ref().is_some_and(|(_, until)| now_ns >= *until) {
        state.message = None;
    }
    match message {
        Message::Key(key) => state.key(key, now_ns, &mut effects),
        Message::Resize { cols, rows } => {
            state.cols = cols;
            state.rows = rows;
        }
        Message::Tick => {}
        Message::Connected => state.link = Link::Connected,
        Message::Disconnected(reason) => {
            // Failed retries don't repeat the message.
            if state.link != Link::Lost {
                state.link = Link::Lost;
                state.notify(&format!("lost the connection: {reason}"), now_ns);
            }
        }
        Message::Containers(containers) => state.load_containers(containers, now_ns, &mut effects),
        Message::Images(images) => state.load_images(images),
        Message::Stats { id, sample } => {
            if state.watched.contains(&id) {
                state.stats_failed.remove(&id);
                let samples = state.samples.entry(id).or_default();
                if samples.len() == MAX_SAMPLES {
                    samples.pop_front();
                }
                samples.push_back(sample);
            }
        }
        Message::StatsEnded { id, error } => {
            if state.watched.contains(&id) {
                state.samples.remove(&id);
                state.stats_failed.insert(id, error.as_deref().map(tidy));
            }
        }
        Message::Inspected { id, result } => {
            if let Some(open) = state.open.as_mut().filter(|open| open.id == id) {
                open.inspect = Some(match result {
                    Ok(mut inspect) => {
                        scrub_inspect(&mut inspect);
                        Ok(inspect)
                    }
                    Err(error) => Err(tidy(&error)),
                });
            }
        }
        Message::Logs { stream, frames } => {
            if let Some(open) = state.open.as_mut().filter(|open| open.log.stream == stream) {
                open.log.start_replacement();
                frames.iter().for_each(|frame| open.log.buf.push(frame));
            }
        }
        Message::LogsEnded { stream, error } => {
            if let Some(open) = state.open.as_mut().filter(|open| open.log.stream == stream) {
                // A stream that failed to open has nothing to put in the old lines' place.
                if error.is_none() {
                    open.log.start_replacement();
                }
                open.log.ended = true;
                open.log.error = error.as_deref().map(tidy);
            }
        }
        Message::ActionDone { id, action, result } => {
            state.in_flight.remove(&id);
            if let Err(error) = result {
                let name = state.container(&id).map_or_else(|| short_id(&id).to_string(), |c| c.name.clone());
                state.notify(&format!("{} {name} failed: {error}", action.verb()), now_ns);
            }
        }
        Message::Pull(progress) => state.pull_progress(progress, now_ns),
        Message::ImageRemoved { name, result } => match result {
            Ok(()) => state.notify(&format!("Removed {name}"), now_ns),
            Err(error) => state.notify(&format!("remove {name} failed: {error}"), now_ns),
        },
        Message::ShellEnded { error } => {
            if let Some(error) = error {
                state.notify(&error, now_ns);
            }
        }
    }
    state.settle(now_ns, &mut effects);
    effects
}

pub(crate) fn running(c: &ContainerSummary) -> bool {
    c.state.status == ContainerStatus::Running
}

/// Running, or between an exit and an automatic restart: shown without `a`, stopped by `s`,
/// and removed only with force, as `ps` and the daemon treat it.
pub(crate) fn active(c: &ContainerSummary) -> bool {
    matches!(c.state.status, ContainerStatus::Running | ContainerStatus::Restarting)
}

fn tidy(text: &str) -> String {
    clean(text.as_bytes())
}

fn scrub(text: &mut String) {
    *text = tidy(text);
}

fn scrub_state(state: &mut ContainerState) {
    state.error.iter_mut().for_each(scrub);
    state.ip_address.iter_mut().for_each(scrub);
}

/// The ID is left alone: requests use it, and lists don't draw it.
fn scrub_summary(c: &mut ContainerSummary) {
    for text in [&mut c.name, &mut c.image, &mut c.image_id, &mut c.command] {
        scrub(text);
    }
    scrub_state(&mut c.state);
    c.ports.iter_mut().flat_map(|port| port.host_ip.iter_mut()).for_each(scrub);
}

fn scrub_inspect(c: &mut ContainerInspect) {
    for text in [&mut c.id, &mut c.name, &mut c.image, &mut c.image_id, &mut c.state_dir, &mut c.rootfs] {
        scrub(text);
    }
    c.args.iter_mut().for_each(scrub);
    c.env.iter_mut().for_each(scrub);
    for mount in &mut c.config.mounts {
        scrub(&mut mount.source);
        scrub(&mut mount.destination);
    }
    scrub_state(&mut c.state);
    c.ports.iter_mut().flat_map(|port| port.host_ip.iter_mut()).for_each(scrub);
}

/// `8080→80/tcp`, with the host address only when one was given.
pub(crate) fn port_text(ports: &[tug_api::container::PortMapping]) -> Vec<String> {
    ports
        .iter()
        .map(|p| {
            let host = p.host_ip.as_ref().map_or_else(String::new, |ip| format!("{ip}:"));
            format!("{host}{}→{}/{}", p.host_port, p.container_port, p.protocol)
        })
        .collect()
}

fn details(c: &ContainerInspect, state: &ContainerState, now_ns: u64) -> Vec<String> {
    let mut lines = Vec::new();
    let mut field = |label: &str, value: String| lines.push(format!("{label:<10}{value}"));
    let or_dash = |value: Option<String>| value.filter(|v| !v.is_empty()).unwrap_or_else(|| "–".to_string());
    field("ID", c.id.clone());
    field("Name", c.name.clone());
    field("Image", c.image.clone());
    field("Command", c.args.join(" "));
    field("Status", status_text(state, now_ns));
    field("Exit code", or_dash(state.exit_code.map(|code| code.to_string())));
    if state.oom_killed {
        field("Killed", "out of memory".to_string());
    }
    if let Some(error) = &state.error {
        field("Error", error.clone());
    }
    field("Address", or_dash(state.ip_address.clone()));
    field("Network", format!("{:?}", c.network).to_lowercase());
    field("Ports", or_dash(Some(port_text(&c.ports).join(", "))));
    field("Memory", c.config.memory.map_or_else(|| "unlimited".to_string(), human_size_binary));
    field("CPUs", c.config.cpus.map_or_else(|| "unlimited".to_string(), |v| v.to_string()));
    field("PIDs", c.config.pids_limit.map_or_else(|| "unlimited".to_string(), |v| v.to_string()));
    let mounts = c.config.mounts.iter().map(|m| {
        let mode = if m.readonly { " (read-only)" } else { "" };
        format!("{} → {}{mode}", m.source, m.destination)
    });
    for (label, values) in [("Mounts", mounts.collect::<Vec<_>>()), ("Env", c.env.clone())] {
        for (i, value) in values.iter().enumerate() {
            field(if i == 0 { label } else { "" }, value.clone());
        }
        if values.is_empty() {
            field(label, "–".to_string());
        }
    }
    lines
}
