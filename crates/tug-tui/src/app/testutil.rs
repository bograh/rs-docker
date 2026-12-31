//! Data and shorthands for the state and drawing tests.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use tug_api::container::{
    ContainerCreate, ContainerInspect, ContainerState, ContainerStatus, ContainerSummary, MountSpec, NetworkSetting,
    StatsSample,
};
use tug_api::image::ImageSummary;
use tug_api::stream::Frame;

use super::{Effect, Message, State, update};

pub(crate) const S: u64 = 1_000_000_000;
pub(crate) const NOW: u64 = 1_700_000_000 * S;

pub(crate) fn container(name: &str, image: &str, up: bool) -> ContainerSummary {
    ContainerSummary {
        id: format!("id-{name}"),
        name: name.to_string(),
        image: image.to_string(),
        image_id: "sha256:abc".into(),
        command: "sh".into(),
        created: NOW,
        state: ContainerState {
            status: if up { ContainerStatus::Running } else { ContainerStatus::Exited },
            pid: up.then_some(1),
            started_at: Some(NOW - 7200 * S),
            finished_at: (!up).then_some(NOW - 60 * S),
            exit_code: (!up).then_some(0),
            signal: None,
            oom_killed: false,
            error: None,
            ip_address: None,
            restart_count: 0,
            manually_stopped: false,
            health: None,
        },
        ports: Vec::new(),
    }
}

/// web, db and worker running, job exited.
pub(crate) fn containers() -> Vec<ContainerSummary> {
    let mut list = vec![
        container("web", "nginx:latest", true),
        container("db", "postgres:16", true),
        container("worker", "python:3-slim", true),
        container("job", "alpine:latest", false),
    ];
    list[0].ports = vec!["8080:80".parse().unwrap()];
    list[1].ports = vec!["127.0.0.1:5432:5432".parse().unwrap()];
    list
}

pub(crate) fn images() -> Vec<ImageSummary> {
    let image = |id: &str, tags: &[&str], size| ImageSummary {
        id: format!("sha256:{id:0<64}"),
        repo_tags: tags.iter().map(|t| t.to_string()).collect(),
        created: Some("2023-11-12T22:13:20Z".into()),
        size,
    };
    vec![image("a1", &["nginx:latest", "nginx:1.27"], 187_000_000), image("b2", &[], 7_800_000)]
}

pub(crate) fn sample(cpu: f64, memory: u64) -> StatsSample {
    StatsSample {
        read_at: NOW,
        cpu_percent: cpu,
        cpu_usage_usec: 0,
        memory_usage: memory,
        memory_limit: Some(512 << 20),
        pids: 3,
        io_read_bytes: 1500,
        io_write_bytes: 2000,
        net_rx_bytes: 3000,
        net_tx_bytes: 4000,
    }
}

pub(crate) fn inspect(name: &str) -> Box<ContainerInspect> {
    let summary = container(name, "nginx:latest", true);
    let mut config: ContainerCreate = serde_json::from_str(r#"{"image":"nginx:latest"}"#).unwrap();
    config.mounts = vec![MountSpec { source: "/srv".into(), destination: "/data".into(), readonly: true }];
    Box::new(ContainerInspect {
        id: summary.id,
        name: name.to_string(),
        image: summary.image,
        image_id: summary.image_id,
        created: NOW,
        config,
        args: vec!["nginx".into(), "-g".into()],
        env: vec!["PATH=/bin".into(), "A=1".into()],
        state: summary.state,
        state_dir: "/var/lib/tug".into(),
        rootfs: "/var/lib/tug/rootfs".into(),
        network: NetworkSetting::Bridge,
        ports: Vec::new(),
    })
}

pub(crate) fn send(state: &mut State, message: Message) -> Vec<Effect> {
    update(state, message, NOW)
}

pub(crate) fn key(state: &mut State, code: KeyCode) -> Vec<Effect> {
    send(state, Message::Key(KeyEvent::new(code, KeyModifiers::NONE)))
}

pub(crate) fn ctrl_c(state: &mut State) -> Vec<Effect> {
    send(state, Message::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)))
}

/// Presses each character of `keys` and returns the effects of all of them.
pub(crate) fn typed(state: &mut State, keys: &str) -> Vec<Effect> {
    keys.chars().flat_map(|c| key(state, KeyCode::Char(c))).collect()
}

pub(crate) fn lines(state: &mut State, stream: u64, range: std::ops::Range<usize>) {
    let frames = range.map(|i| Frame::Stdout(format!("line {i}\n").into_bytes())).collect();
    send(state, Message::Logs { stream, frames });
}

/// A connected interface showing [`containers`] and [`images`].
pub(crate) fn loaded(cols: u16, rows: u16) -> State {
    let mut state = State::new(cols, rows, true);
    send(&mut state, Message::Connected);
    send(&mut state, Message::Containers(containers()));
    send(&mut state, Message::Images(images()));
    state
}
