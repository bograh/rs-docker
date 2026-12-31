//! `POST /v1/build`: the request frame and context, then the build's events as NDJSON.
//!
//! The order is fixed:
//! 1. read the frame and check the request (`plan`); an error is a plain 400, once the rest of
//!    the body has been drained;
//! 2. create the build dir and unpack the context, reading the body to its end; an error
//!    removes the dir, then is a plain 400 or 500;
//! 3. answer 200 and stream the events, with a bare `\n` every [`HEARTBEAT`] so that a client
//!    that has gone is noticed (the write fails, hyper drops the body, and with it the
//!    events' receiver: the build sees its `out` closed and cancels);
//! 4. after the build, whatever its outcome (a panic included), remove its dir, **then** send
//!    the final `Done` or `Error` event, then close the stream.
//!
//! Everything from step 2 on runs in its own task, so a handler dropped by a disconnect
//! never leaves a build dir behind; the build itself is never dropped or aborted.
use std::collections::BTreeMap;
use std::convert::Infallible;
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::{Request, State};
use axum::response::Response;
use futures::{Stream, stream};
use tokio::sync::{mpsc, oneshot};
use tokio::time::{Instant, MissedTickBehavior};
use tug_api::ApiError;
use tug_api::build::BuildEvent;

use super::{ndjson_line, ndjson_response};
use crate::build::context::{self, BodyStream};
use crate::build::driver::{self, Plan};
use crate::build::{BuildDir, cleanup};
use crate::daemon::AppState;
use crate::error::ApiErr;

/// How often a running build writes a bare `\n`.
pub const HEARTBEAT: Duration = Duration::from_secs(2);

/// Events in flight to the response.
const EVENTS: usize = 64;

type Ready = oneshot::Sender<Result<mpsc::Receiver<BuildEvent>, ApiError>>;

pub async fn build(State(d): State<AppState>, req: Request) -> Result<Response, ApiErr> {
    let (request, rest) = context::read_request(req.into_body()).await?;
    let plan = match driver::plan(&d, &request) {
        Ok(plan) => plan,
        Err(e) => {
            let _ = rest.drain().await;
            return Err(e.into());
        }
    };
    let (ready, started) = oneshot::channel();
    tokio::spawn(run_build(d, plan, request.build_args, rest, ready));
    match started.await {
        Ok(Ok(events)) => Ok(ndjson_response(Body::from_stream(with_heartbeat(events, HEARTBEAT)))),
        Ok(Err(e)) => Err(e.into()),
        Err(_) => Err(ApiErr(ApiError::internal("the build task failed"))),
    }
}

/// Steps 2 to 4 of the module doc. `ready` gets the events' receiver once the context is
/// unpacked, or the error.
async fn run_build(d: AppState, plan: Plan, args: BTreeMap<String, String>, rest: BodyStream, ready: Ready) {
    let root = d.config.root.clone();
    let dir = match tokio::task::spawn_blocking(move || BuildDir::create(&root)).await {
        Ok(Ok(dir)) => dir,
        Ok(Err(e)) => return fail_early(rest, ready, e).await,
        Err(e) => return fail_early(rest, ready, ApiError::internal(format!("creating the build dir: {e}"))).await,
    };
    if let Err(e) = context::extract(rest, &dir).await {
        remove(&d, &dir).await;
        let _ = ready.send(Err(e));
        return;
    }

    let (out, events) = mpsc::channel(EVENTS);
    if ready.send(Ok(events)).is_err() {
        // The handler is gone, and so is the client.
        remove(&d, &dir).await;
        return;
    }
    let tags = plan.tags.iter().map(|t| t.familiar()).collect();
    // Its own task, so a panic is caught; awaited to the end, never aborted.
    let executed = {
        let (d, dir, out) = (d.clone(), dir.clone(), out.clone());
        tokio::spawn(async move { driver::execute(&d, &dir, plan, args, out).await }).await
    };
    remove(&d, &dir).await;
    let last = match executed {
        Ok(Ok(id)) => BuildEvent::Done { image_id: id.to_string(), tags },
        Ok(Err(e)) => BuildEvent::Error { message: e.message, code: e.code },
        Err(e) => {
            tracing::error!("build {}: {e}", dir.id);
            BuildEvent::Error { message: format!("the build failed: {e}"), code: None }
        }
    };
    // A client that has gone gets nothing.
    let _ = out.send(last).await;
}

async fn fail_early(rest: BodyStream, ready: Ready, e: ApiError) {
    let _ = rest.drain().await;
    let _ = ready.send(Err(e));
}

/// `cleanup` on a blocking thread, awaited.
async fn remove(d: &AppState, dir: &BuildDir) {
    let (d, dir) = (d.clone(), dir.clone());
    if let Err(e) = tokio::task::spawn_blocking(move || cleanup(&d, &dir)).await {
        tracing::error!("build cleanup failed: {e}");
    }
}

/// The events as NDJSON lines, with a bare `\n` every `period` in between. Ends when every
/// sender is gone.
fn with_heartbeat(
    events: mpsc::Receiver<BuildEvent>,
    period: Duration,
) -> impl Stream<Item = Result<Bytes, Infallible>> + Send + 'static {
    let mut tick = tokio::time::interval_at(Instant::now() + period, period);
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    stream::unfold((events, tick), |(mut events, mut tick)| async move {
        let line = tokio::select! {
            biased;
            event = events.recv() => ndjson_line(&event?),
            _ = tick.tick() => Bytes::from_static(b"\n"),
        };
        Some((Ok(line), (events, tick)))
    })
}

#[cfg(test)]
mod tests;
