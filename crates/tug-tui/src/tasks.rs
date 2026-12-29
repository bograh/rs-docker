//! Carries out [`Effect`]s: requests, streams and actions. Results come back as [`Message`]s.

use std::collections::{BTreeSet, HashMap};
use std::future::{Future, pending};
use std::time::Duration;

use futures::StreamExt;
use futures::stream::BoxStream;
use hyper::Method;
use hyper::body::Bytes;
use tokio::sync::mpsc;
use tokio::task::{AbortHandle, JoinError, JoinSet};
use tokio::time::{Instant, MissedTickBehavior, interval_at, sleep, sleep_until, timeout};
use tug_api::container::{ContainerInspect, ContainerSummary, Event, EventType, ImageDeleteResponse, StatsSample};
use tug_api::image::{ImageSummary, PullProgress, PullRequest};
use tug_api::stream::FrameDecoder;
use tug_client::client::{Client, ClientError, encode_segment, image_path, ndjson};

use crate::app::{Action, Effect, Message};

/// Messages the channel to the main loop holds; tasks wait when it is full.
pub const CHANNEL_CAPACITY: usize = 256;

/// From the first event of a burst to the reload.
const EVENT_DELAY: Duration = Duration::from_millis(100);
/// Lists are reloaded this often even without events, since the daemon may skip some.
const RELOAD_EVERY: Duration = Duration::from_secs(10);
const LIST_TIMEOUT: Duration = Duration::from_secs(10);
/// Waits between attempts to reconnect, in seconds; the last one repeats.
const BACKOFF: [u64; 3] = [1, 2, 5];
/// From the last change of the wanted stats to the streams following it.
const STATS_DELAY: Duration = Duration::from_millis(200);

type Sender = mpsc::Sender<Message>;
type Body = BoxStream<'static, Result<Bytes, ClientError>>;

/// The running tasks. Dropping this aborts them all; the daemon finishes what it was asked to do.
pub struct Tasks {
    client: Client,
    tx: Sender,
    set: JoinSet<()>,
    /// Wanted stats sets, for the task that owns the stats streams.
    stats: mpsc::UnboundedSender<BTreeSet<String>>,
    logs: Option<AbortHandle>,
}

impl Tasks {
    /// Also starts the connection task. Must be called within a tokio runtime.
    pub fn new(client: Client, tx: mpsc::Sender<Message>) -> Self {
        let mut set = JoinSet::new();
        set.spawn(connection(client.clone(), tx.clone()));
        let (stats, wanted) = mpsc::unbounded_channel();
        set.spawn(stats_streams(client.clone(), tx.clone(), wanted));
        Tasks { client, tx, set, stats, logs: None }
    }

    /// Never waits. `Shell` and `Quit` belong to the main loop and are ignored.
    pub fn start(&mut self, effect: Effect) {
        let (client, tx) = (self.client.clone(), self.tx.clone());
        match effect {
            Effect::WatchStats(wanted) => {
                // The receiver only goes away if its task panicked, which `failed` reports.
                let _ = self.stats.send(wanted);
            }
            Effect::OpenLogs { id, stream } => {
                self.close_logs();
                self.logs = Some(self.set.spawn(follow_logs(client, tx, id, stream)));
            }
            Effect::CloseLogs => self.close_logs(),
            Effect::Inspect(id) => {
                self.set.spawn(inspect(client, tx, id));
            }
            Effect::Act { id, action } => {
                self.set.spawn(act(client, tx, id, action));
            }
            Effect::Pull(reference) => {
                self.set.spawn(pull(client, tx, reference));
            }
            Effect::RemoveImage { name, target } => {
                self.set.spawn(remove_image(client, tx, name, target));
            }
            Effect::Shell { .. } | Effect::Quit => {}
        }
    }

    /// Resolves when a task panicked, otherwise never. Also clears away finished tasks.
    pub async fn failed(&mut self) -> JoinError {
        loop {
            match self.set.join_next().await {
                Some(Err(error)) if error.is_panic() => return error,
                Some(_) => {}
                None => return pending().await,
            }
        }
    }

    fn close_logs(&mut self) {
        if let Some(handle) = self.logs.take() {
            handle.abort();
        }
    }
}

/// Sends a message, waiting while the channel is full. False once nobody is listening.
async fn send(tx: &Sender, message: Message) -> bool {
    tx.send(message).await.is_ok()
}

/// Keeps the lists up to date, reconnecting for as long as anybody listens.
async fn connection(client: Client, tx: Sender) {
    let mut attempt = 0;
    while !tx.is_closed() {
        let reason = session(&client, &tx, &mut attempt).await;
        if !send(&tx, Message::Disconnected(reason)).await {
            return;
        }
        sleep(Duration::from_secs(BACKOFF[attempt])).await;
        attempt = (attempt + 1).min(BACKOFF.len() - 1);
    }
}

/// One connection, from subscribing to its loss. Returns why it was lost.
async fn session(client: &Client, tx: &Sender, attempt: &mut usize) -> String {
    // Subscribing before loading means a change during the load is not missed.
    let body = match in_time(client.stream_lines(Method::GET, "/events", None)).await {
        Ok(body) => body,
        Err(reason) => return reason,
    };
    let mut events = Box::pin(ndjson::<Event, _>(body));
    if !send(tx, Message::Connected).await {
        return String::new();
    }
    if let Err(reason) = reload(client, tx, true, true).await {
        return reason;
    }
    *attempt = 0;

    let mut periodic = interval_at(Instant::now() + RELOAD_EVERY, RELOAD_EVERY);
    periodic.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let (mut containers, mut images) = (false, false);
    let mut due = None;
    loop {
        tokio::select! {
            event = events.next() => match event {
                Some(Ok(event)) => {
                    match event.r#type {
                        EventType::Container => containers = true,
                        EventType::Image => images = true,
                        // No view lists volumes.
                        EventType::Volume => continue,
                    }
                    due.get_or_insert_with(|| Instant::now() + EVENT_DELAY);
                }
                Some(Err(error)) => return error.to_string(),
                None => return "the daemon closed the event stream".to_string(),
            },
            () = sleep_until(due.unwrap_or_else(Instant::now)), if due.is_some() => {
                due = None;
                let reloaded = reload(client, tx, std::mem::take(&mut containers), std::mem::take(&mut images)).await;
                if let Err(reason) = reloaded {
                    return reason;
                }
            }
            _ = periodic.tick() => {
                if let Err(reason) = reload(client, tx, true, true).await {
                    return reason;
                }
            }
        }
    }
}

async fn reload(client: &Client, tx: &Sender, containers: bool, images: bool) -> Result<(), String> {
    if containers {
        let list = in_time(client.get::<Vec<ContainerSummary>>("/containers?all=true")).await?;
        send(tx, Message::Containers(list)).await;
    }
    if images {
        let list = in_time(client.get::<Vec<ImageSummary>>("/images")).await?;
        send(tx, Message::Images(list)).await;
    }
    Ok(())
}

async fn in_time<T>(request: impl Future<Output = Result<T, ClientError>>) -> Result<T, String> {
    match timeout(LIST_TIMEOUT, request).await {
        Ok(result) => result.map_err(|error| error.to_string()),
        Err(_) => Err("the daemon did not answer in time".to_string()),
    }
}

/// Owns the stats streams and makes them follow the wanted set once it has stopped changing.
async fn stats_streams(client: Client, tx: Sender, mut sets: mpsc::UnboundedReceiver<BTreeSet<String>>) {
    let mut tasks = JoinSet::new();
    let mut streams: HashMap<String, AbortHandle> = HashMap::new();
    let mut wanted = BTreeSet::new();
    let mut due = None;
    loop {
        tokio::select! {
            set = sets.recv() => {
                let Some(set) = set else { return };
                // Asking again for the same set must not put it off for ever.
                if due.is_none() || set != wanted {
                    wanted = set;
                    due = Some(Instant::now() + STATS_DELAY);
                }
            }
            () = sleep_until(due.unwrap_or_else(Instant::now)), if due.is_some() => {
                due = None;
                streams.retain(|id, handle| {
                    let keep = wanted.contains(id);
                    if !keep {
                        handle.abort();
                    }
                    keep && !handle.is_finished()
                });
                for id in &wanted {
                    streams
                        .entry(id.clone())
                        .or_insert_with(|| tasks.spawn(follow_stats(client.clone(), tx.clone(), id.clone())));
                }
            }
            Some(finished) = tasks.join_next() => {
                // Passed on, so that `Tasks::failed` sees it.
                if let Err(error) = finished
                    && error.is_panic()
                {
                    std::panic::resume_unwind(error.into_panic());
                }
            }
        }
    }
}

async fn follow_stats(client: Client, tx: Sender, id: String) {
    let error = read_stats(&client, &tx, &id).await.err().map(|error| error.to_string());
    send(&tx, Message::StatsEnded { id, error }).await;
}

async fn read_stats(client: &Client, tx: &Sender, id: &str) -> Result<(), ClientError> {
    let path = format!("/containers/{}/stats?stream=true", encode_segment(id));
    let body = client.stream_lines(Method::GET, &path, None).await?;
    // The first sample has nothing to compare with and always reports 0% CPU.
    // Only a good sample is skipped: an error in its place must still end the stream with it.
    let mut samples = Box::pin(ndjson::<StatsSample, _>(body));
    let mut first = true;
    while let Some(sample) = samples.next().await {
        let sample = sample?;
        if std::mem::take(&mut first) {
            continue;
        }
        if !send(tx, Message::Stats { id: id.to_string(), sample }).await {
            break;
        }
    }
    Ok(())
}

async fn follow_logs(client: Client, tx: Sender, id: String, stream: u64) {
    let path = format!("/containers/{}/logs?follow=true&tail=1000", encode_segment(&id));
    let error = match client.stream_lines(Method::GET, &path, None).await {
        Ok(body) => read_logs(body, &tx, stream).await.err(),
        Err(error) => Some(error.to_string()),
    };
    send(&tx, Message::LogsEnded { stream, error }).await;
}

async fn read_logs(mut body: Body, tx: &Sender, stream: u64) -> Result<(), String> {
    let mut decoder = FrameDecoder::new();
    while let Some(chunk) = body.next().await {
        decoder.push(&chunk.map_err(|error| error.to_string())?);
        let mut frames = Vec::new();
        let broken = loop {
            match decoder.next() {
                Ok(Some(frame)) => frames.push(frame),
                Ok(None) => break None,
                Err(error) => break Some(error.to_string()),
            }
        };
        if !frames.is_empty() && !send(tx, Message::Logs { stream, frames }).await {
            break;
        }
        if let Some(error) = broken {
            return Err(error);
        }
    }
    Ok(())
}

async fn inspect(client: Client, tx: Sender, id: String) {
    let path = format!("/containers/{}", encode_segment(&id));
    let result = client.get::<ContainerInspect>(&path).await.map(Box::new).map_err(|error| error.to_string());
    send(&tx, Message::Inspected { id, result }).await;
}

async fn act(client: Client, tx: Sender, id: String, action: Action) {
    let path = format!("/containers/{}", encode_segment(&id));
    let result = match action {
        Action::Start => client.post::<(), ()>(&format!("{path}/start"), None).await,
        Action::Stop => client.post::<(), ()>(&format!("{path}/stop"), None).await,
        Action::Restart => client.post::<(), ()>(&format!("{path}/restart"), None).await,
        Action::Remove { force } => {
            let query = if force { "?force=true" } else { "" };
            client.delete::<()>(&format!("{path}{query}")).await
        }
    };
    let result = result.map_err(|error| error.to_string());
    send(&tx, Message::ActionDone { id, action, result }).await;
}

async fn remove_image(client: Client, tx: Sender, name: String, target: String) {
    let result = client.delete::<ImageDeleteResponse>(&image_path(&target)).await;
    let result = result.map(drop).map_err(|error| error.to_string());
    send(&tx, Message::ImageRemoved { name, result }).await;
}

/// Forwards the pull's progress. It always ends with `Done` or `Error`.
async fn pull(client: Client, tx: Sender, reference: String) {
    if let Err(message) = read_pull(&client, &tx, reference).await {
        send(&tx, Message::Pull(PullProgress::Error { message })).await;
    }
}

async fn read_pull(client: &Client, tx: &Sender, reference: String) -> Result<(), String> {
    let body = serde_json::to_vec(&PullRequest { reference }).map_err(|error| error.to_string())?;
    let body = client.stream_lines(Method::POST, "/images/pull", Some(body)).await;
    let mut lines = Box::pin(ndjson::<PullProgress, _>(body.map_err(|error| error.to_string())?));
    while let Some(progress) = lines.next().await {
        let progress = progress.map_err(|error| error.to_string())?;
        let last = matches!(progress, PullProgress::Done { .. } | PullProgress::Error { .. });
        if !send(tx, Message::Pull(progress)).await || last {
            return Ok(());
        }
    }
    Err("the daemon ended the pull without a result".to_string())
}
