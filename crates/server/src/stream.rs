use crate::api::AppState;
use axum::extract::State;
use axum::response::sse::{Event, KeepAlive, Sse};
use std::convert::Infallible;
use std::time::Duration;
use tokio_stream::wrappers::BroadcastStream;
use tokio_stream::{Stream, StreamExt};

enum Next {
    Tick,
    End,
}

pub(crate) async fn stream(State(st): State<AppState>) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let update = |data| Ok(Event::default().event("update").data(data));
    let ticks = BroadcastStream::new(st.events_tx.subscribe()).filter_map(|res| res.ok().map(|()| Next::Tick));
    let end = st.shutdown.changes().filter_map(|begun| begun.then_some(Next::End));
    let updates = ticks
        .merge(end)
        .take_while(|next| matches!(next, Next::Tick))
        .map(move |_| update("tick"));
    Sse::new(tokio_stream::once(update("init")).chain(updates))
        .keep_alive(KeepAlive::new().interval(Duration::from_secs(15)).text("ping"))
}
