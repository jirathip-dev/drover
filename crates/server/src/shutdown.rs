use crate::api::AppState;
use anyhow::Result;
use axum::Router;
use drover_core::DroverService;
use std::future::{Future, IntoFuture};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio_stream::wrappers::WatchStream;

pub(crate) const CONNECTIONS_WAIT: Duration = Duration::from_secs(3);

#[derive(Clone, Default)]
pub(crate) struct Shutdown(Arc<watch::Sender<bool>>);

impl Shutdown {
    pub(crate) fn begin(&self) {
        self.0.send_replace(true);
    }

    pub(crate) fn begun(&self) -> impl Future<Output = ()> + Send + 'static {
        let own = self.clone();
        async move { drop(own.0.subscribe().wait_for(|begun| *begun).await) }
    }

    pub(crate) fn changes(&self) -> WatchStream<bool> {
        WatchStream::new(self.0.subscribe())
    }

    pub(crate) async fn unless_begun<T>(&self, wait: impl Future<Output = T>) -> Option<T> {
        tokio::select! {
            biased;
            () = self.begun() => None,
            done = wait => Some(done),
        }
    }
}

pub(crate) async fn serve_until(
    signal: impl Future<Output = ()>,
    listener: TcpListener,
    router: Router,
    st: &AppState,
    connections_wait: Duration,
) -> Result<()> {
    let server = axum::serve(listener, router).with_graceful_shutdown(st.shutdown.begun());
    let too_long = async {
        st.shutdown.begun().await;
        tokio::time::sleep(connections_wait).await;
    };
    let connections = async {
        tokio::select! {
            done = server.into_future() => done,
            () = too_long => Ok(()),
        }
    };
    let checks = async {
        signal.await;
        st.service.begin_shutdown();
        st.shutdown.begin();
        blocking(&st.service, DroverService::drain_check_worker).await;
        Ok(())
    };
    tokio::try_join!(connections, checks)?;
    blocking(&st.service, |service| {
        service.drain_apns();
        service.drain_webhooks();
    })
    .await;
    Ok(())
}

async fn blocking(service: &Arc<DroverService>, work: fn(&DroverService)) {
    let service = Arc::clone(service);
    drop(tokio::task::spawn_blocking(move || work(&service)).await);
}

pub(crate) async fn signal() {
    #[cfg(unix)]
    if let Ok(mut term) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
        tokio::select! {
            _ = term.recv() => return,
            _ = tokio::signal::ctrl_c() => return,
        }
    }
    drop(tokio::signal::ctrl_c().await);
}

#[cfg(test)]
mod tests;
