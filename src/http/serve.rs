//! Binding a socket and running a router until asked to stop.

use std::fmt;
use std::future::IntoFuture;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use tokio::net::TcpListener;

use crate::service::Service;

use super::assets::StaticFiles;

/// Serves `router` on `address` until the process is asked to shut down.
///
/// In-flight requests are allowed to finish: a `SIGINT` in the middle of a Prolog query that is
/// about to `assertz` should not take the answer — or the file write that follows it — with it.
pub async fn serve(router: Router, address: SocketAddr) -> Result<(), ServeError> {
    serve_reloadable(router, address, None, None).await
}

/// [`serve`], with `SIGHUP` re-reading the knowledge base from disk.
///
/// A signal rather than an endpoint. Charon has no authentication, so an HTTP reload route would
/// let anyone who can reach the port force a re-read of the file — and a reload is the one
/// operation that can change what every subsequent request answers. A signal can only be sent by
/// someone who can already signal the process.
///
/// With `files`, the signal re-reads the static folder too, and the two are swapped in together
/// or not at all ([`StaticFiles::reload`]).
pub async fn serve_reloadable(
    router: Router,
    address: SocketAddr,
    service: Option<Arc<Service>>,
    files: Option<Arc<StaticFiles>>,
) -> Result<(), ServeError> {
    let listener = TcpListener::bind(address)
        .await
        .map_err(|cause| ServeError::Bind { address, cause })?;
    let bound = listener.local_addr().unwrap_or(address);
    if !bound.ip().is_loopback() {
        // Worth saying out loud: a knowledge base is often the only thing standing between a
        // reader and data that was never meant to leave the machine, and there is no auth here.
        tracing::warn!(
            address = %bound,
            "bound to a non-loopback address; anyone who can reach this port can query the \
             knowledge base"
        );
    }
    tracing::info!(address = %bound, "listening");

    if let Some(service) = &service {
        tokio::spawn(reload_on_hangup(Arc::clone(service), files));
    }

    // The reason for stopping travels out of the shutdown future, which axum owns.
    let (stopping, reason) = tokio::sync::oneshot::channel();
    let server = axum::serve(listener, router)
        .with_graceful_shutdown(async move {
            let _ = stopping.send(stop_reason(service).await);
        })
        .into_future();
    let mut server = std::pin::pin!(server);

    let mut reason = reason;
    let reason = tokio::select! {
        finished = &mut server => {
            finished.map_err(ServeError::Serve)?;
            // With nothing in flight the server can finish in the same instant the reason
            // arrives, and `select!` may pick this branch; the reason must not be lost to that.
            reason.try_recv().unwrap_or(Stop::Requested)
        }
        reason = &mut reason => {
            // In-flight requests may finish, but only for so long: without a deadline on
            // queries, one that never ends would otherwise keep the process alive after it was
            // told to stop.
            match tokio::time::timeout(SHUTDOWN_GRACE, &mut server).await {
                Ok(finished) => finished.map_err(ServeError::Serve)?,
                Err(_) => tracing::warn!(
                    grace = ?SHUTDOWN_GRACE,
                    "requests were still running when the grace period ended; stopping anyway"
                ),
            }
            reason.unwrap_or(Stop::Requested)
        }
    };
    match reason {
        Stop::Requested => Ok(()),
        Stop::Exhausted => Err(ServeError::Exhausted),
    }
}

/// How long in-flight requests may run on after the process is asked to stop.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(10);

/// Why a server is stopping.
enum Stop {
    /// A signal asked it to.
    Requested,
    /// Too many queries were abandoned at their deadline; see
    /// [`crate::service::MAX_ABANDONED_QUERIES`].
    Exhausted,
}

/// Resolves when the server should stop, saying why.
async fn stop_reason(service: Option<Arc<Service>>) -> Stop {
    let exhausted = async {
        match &service {
            Some(service) => service.exhausted().await,
            None => std::future::pending().await,
        }
    };
    tokio::select! {
        () = shutdown_requested() => Stop::Requested,
        () = exhausted => Stop::Exhausted,
    }
}

/// Re-reads the knowledge base whenever the process is sent `SIGHUP`.
///
/// A failed reload is logged and otherwise ignored: [`Service::reload`] leaves the previous
/// catalog in place, so a half-saved file degrades to "the last good version keeps serving"
/// rather than to a dead server.
#[cfg(unix)]
async fn reload_on_hangup(service: Arc<Service>, files: Option<Arc<StaticFiles>>) {
    let Ok(mut hangup) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())
    else {
        tracing::warn!("cannot listen for SIGHUP; reloading on signal is unavailable");
        return;
    };
    tracing::debug!("SIGHUP will reload the knowledge base");

    while hangup.recv().await.is_some() {
        tracing::info!(path = %service.path().display(), "reloading on SIGHUP");
        let reloaded = match &files {
            Some(files) => files.reload(&service),
            None => service.reload(),
        };
        match reloaded {
            Ok(()) => {
                let catalog = service.catalog();
                tracing::info!(
                    operations = catalog.available().count(),
                    withheld = catalog.withheld().count(),
                    "reloaded"
                );
            }
            // Worth an error rather than a warning: the operator asked for something and did not
            // get it, and is otherwise serving an older file than they think.
            Err(error) => tracing::error!(%error, "reload failed; the previous version is still \
                                                   being served"),
        }
    }
}

#[cfg(not(unix))]
async fn reload_on_hangup(_service: Arc<Service>, _files: Option<Arc<StaticFiles>>) {}

/// Resolves when the process is asked to stop, by `SIGINT` or (on Unix) `SIGTERM`.
async fn shutdown_requested() {
    let interrupt = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            // Nothing to wait for, so wait forever and let the other arm win.
            Err(_) => std::future::pending().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = interrupt => {}
        () = terminate => {}
    }
    tracing::info!("shutting down");
}

/// Why the server stopped, other than being asked to.
#[derive(Debug)]
pub enum ServeError {
    Bind {
        address: SocketAddr,
        cause: io::Error,
    },
    Serve(io::Error),
    /// Too many queries were abandoned at their deadline to keep going.
    Exhausted,
}

impl fmt::Display for ServeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ServeError::Bind { address, cause } => {
                write!(f, "could not bind to {address}: {cause}")
            }
            ServeError::Serve(cause) => write!(f, "the server stopped: {cause}"),
            ServeError::Exhausted => f.write_str(crate::service::EXHAUSTED),
        }
    }
}

impl std::error::Error for ServeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            ServeError::Bind { cause, .. } | ServeError::Serve(cause) => Some(cause),
            ServeError::Exhausted => None,
        }
    }
}
