//! Tells browsers which records changed, as Server-Sent Events, so that they need not poll.

use std::{convert::Infallible, sync::Arc, time::Duration};

use axum::{
    extract::State,
    response::{
        IntoResponse, Response, Sse,
        sse::{Event, KeepAlive},
    },
};
use futures::{StreamExt, stream};
use tokio::{
    sync::broadcast::{Receiver, error::RecvError},
    time::timeout,
};
use tokio_util::sync::CancellationToken;
use utoipa_axum::routes;

use super::access::{Role, Routes};
use crate::{
    App,
    live::{Hint, Update},
};

/// The session is only checked when a request arrives, so a stream ends after this long. The
/// browser reconnects by itself and is checked again.
const LIFETIME: Duration = Duration::from_mins(5);
/// Keeps proxies from closing a quiet connection.
const KEEP_ALIVE: Duration = Duration::from_secs(15);

pub fn routes() -> Routes {
    Routes::new("live").allow(Role::Viewer, routes!(watch))
}

/// Streams what changes while the stream is open.
#[utoipa::path(
    get,
    path = "/live",
    responses((
        status = OK,
        description = "`resync` events ask to load everything again. The data of a `hint` event \
            names the records that changed.",
        body = Hint,
        content_type = "text/event-stream",
    )),
)]
async fn watch(State(app): State<Arc<App>>) -> Response {
    stream_of(app.live.subscribe(), app.shutdown.clone())
}

/// Takes a receiver that already listens, so nothing is missed after the first `resync`.
fn stream_of(updates: Receiver<Update>, shutdown: CancellationToken) -> Response {
    let changes = stream::unfold(updates, |mut updates| async {
        let event = match updates.recv().await {
            Ok(Update::Hint(hint)) => Event::default()
                .event("hint")
                .json_data(&*hint)
                .expect("ids always serialise"),
            Ok(Update::Resync) | Err(RecvError::Lagged(_)) => resync(),
            Err(RecvError::Closed) => return None,
        };
        Some((event, updates))
    });
    // The server waits for open connections before it stops.
    let end = async move {
        let _ = timeout(LIFETIME, shutdown.cancelled()).await;
    };
    let events = stream::iter([resync()])
        .chain(changes)
        .take_until(end)
        .map(Ok::<_, Infallible>);
    Sse::new(events)
        .keep_alive(KeepAlive::new().interval(KEEP_ALIVE))
        .into_response()
}

/// Asks the browser to load everything again.
fn resync() -> Event {
    // A browser drops an event without data.
    Event::default().event("resync").data("{}")
}

#[cfg(test)]
mod tests {
    use axum::body::BodyDataStream;
    use tokio::{sync::broadcast, time::Instant};
    use uuid::Uuid;

    use super::*;
    use crate::live::Change;

    const RESYNC: &str = "event: resync\ndata: {}\n\n";

    fn open(updates: Receiver<Update>) -> BodyDataStream {
        stream_of(updates, CancellationToken::new())
            .into_body()
            .into_data_stream()
    }

    /// `None` once the stream has ended. The clock is paused, so waiting takes no time.
    async fn next(body: &mut BodyDataStream) -> Option<String> {
        let frame = timeout(LIFETIME * 2, body.next())
            .await
            .expect("the stream neither says anything nor ends");
        frame.map(|frame| String::from_utf8(frame.unwrap().into()).unwrap())
    }

    #[tokio::test(start_paused = true)]
    async fn a_quiet_stream_is_kept_alive_and_ends_after_five_minutes() {
        let (_sender, updates) = broadcast::channel(1);
        let started = Instant::now();
        let mut body = open(updates);
        assert_eq!(next(&mut body).await.as_deref(), Some(RESYNC));

        assert_eq!(next(&mut body).await.as_deref(), Some(":\n\n"));
        assert_eq!(started.elapsed(), Duration::from_secs(15));

        while let Some(frame) = next(&mut body).await {
            assert_eq!(frame, ":\n\n");
        }
        assert_eq!(started.elapsed(), Duration::from_secs(300));
    }

    #[tokio::test(start_paused = true)]
    async fn lost_hints_are_answered_with_resync() {
        let (sender, updates) = broadcast::channel(1);
        let mut body = open(updates);
        assert_eq!(next(&mut body).await.as_deref(), Some(RESYNC));

        let hint = |id| Update::Hint(Arc::new([Change::Site(id)].into_iter().collect()));
        // The second pushes the first out of the queue before it was read.
        sender.send(hint(Uuid::nil())).unwrap();
        sender.send(hint(Uuid::max())).unwrap();
        assert_eq!(next(&mut body).await.as_deref(), Some(RESYNC));
        let kept = format!("event: hint\ndata: {{\"sites\":[\"{}\"]}}\n\n", Uuid::max());
        assert_eq!(next(&mut body).await, Some(kept));

        // The node lost hints on the way from the database.
        sender.send(Update::Resync).unwrap();
        assert_eq!(next(&mut body).await.as_deref(), Some(RESYNC));
    }
}
