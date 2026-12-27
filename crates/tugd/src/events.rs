//! Daemon event bus and the `GET /v1/events` NDJSON stream.
use std::collections::BTreeMap;
use std::convert::Infallible;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::body::Body;
use axum::extract::State;
use axum::response::Response;
use futures::stream;
use tug_api::container::{Event, EventType};
use tokio::sync::broadcast;
use tokio::sync::broadcast::error::RecvError;

use crate::api::{ndjson_line, ndjson_response};
use crate::daemon::AppState;

/// Events buffered per subscriber before it starts lagging.
pub const EVENT_CAPACITY: usize = 256;

pub struct Events {
    tx: broadcast::Sender<Event>,
}

impl Default for Events {
    fn default() -> Self {
        Self::new()
    }
}

impl Events {
    pub fn new() -> Self {
        let (tx, _) = broadcast::channel(EVENT_CAPACITY);
        Self { tx }
    }

    pub fn emit(&self, r#type: EventType, action: &str, id: &str, attrs: BTreeMap<String, String>) {
        let time = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(0);
        tracing::debug!(?r#type, action, id, "event");
        // An error only means nobody is subscribed.
        let _ = self.tx.send(Event { r#type, action: action.to_string(), id: id.to_string(), time, attrs });
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.tx.subscribe()
    }
}

/// `GET /v1/events`: one `Event` per line until the client disconnects (or the daemon
/// shuts down). A lagging client skips the events it missed.
pub async fn stream_events(State(d): State<AppState>) -> Response {
    let rx = d.events.subscribe();
    let lines = stream::unfold(rx, |mut rx| async move {
        loop {
            match rx.recv().await {
                Ok(ev) => return Some((Ok::<_, Infallible>(ndjson_line(&ev)), rx)),
                Err(RecvError::Lagged(n)) => tracing::debug!(skipped = n, "events subscriber lagged"),
                Err(RecvError::Closed) => return None,
            }
        }
    });
    ndjson_response(Body::from_stream(lines))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn subscriber_receives_emitted_event() {
        let events = Events::new();
        let mut rx = events.subscribe();
        events.emit(EventType::Image, "pull", "sha256:ab", BTreeMap::from([("name".into(), "alpine".into())]));
        let ev = rx.recv().await.unwrap();
        assert_eq!(ev.r#type, EventType::Image);
        assert_eq!((ev.action.as_str(), ev.id.as_str()), ("pull", "sha256:ab"));
        assert_eq!(ev.attrs["name"], "alpine");
        assert!(ev.time > 0);
    }

    #[test]
    fn emit_without_subscribers_is_fine() {
        Events::new().emit(EventType::Container, "start", "x", BTreeMap::new());
    }
}
