//! Binding and serving the HTTP listeners.
//!
//! Kept apart from the pages themselves: this is about sockets,
//! permissions and shutdown, and needs to know nothing about trips.
//! Several sockets can be served at once - a unix socket for a
//! reverse proxy alongside a TCP port for direct access - and all of
//! them are bound before any request is served, so a typo in the
//! second address fails at startup rather than leaving a server that
//! answers on only some of them.

use std::fs;
use std::net::SocketAddr;
use std::path::PathBuf;

use anyhow::{Context, Result};
use axum::Router;
use tracing::warn;

use crate::web::AppState;
use crate::web::router;

/// How the server should listen. Mirrors mailsift's
/// `--listen unix:/path` / `host:port` convention so the two are
/// deployed the same way.
///
/// Several of these can be served at once: a unix socket for a
/// reverse proxy and a TCP port for direct access, say.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Listen {
    Tcp(SocketAddr),
    Unix(PathBuf),
}

impl Listen {
    /// Parse `unix:/path`, or fall back to a TCP `SocketAddr`.
    pub fn parse(spec: &str) -> Result<Self> {
        if let Some(path) = spec.strip_prefix("unix:") {
            if path.is_empty() {
                anyhow::bail!("listen spec {spec:?} has an empty socket path");
            }
            return Ok(Self::Unix(PathBuf::from(path)));
        }
        let addr: SocketAddr = spec
            .parse()
            .with_context(|| format!("parsing listen spec {spec:?}"))?;
        Ok(Self::Tcp(addr))
    }
}

impl std::fmt::Display for Listen {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Tcp(addr) => write!(f, "{addr}"),
            Self::Unix(path) => write!(f, "unix:{}", path.display()),
        }
    }
}

/// Permissions for a unix listen socket. 0666 so a reverse proxy
/// running as another user can connect; the socket lives under $HOME,
/// so the directory is what actually restricts access.
pub const DEFAULT_SOCKET_MODE: u32 = 0o666;

/// Serve the app on every requested socket at once.
///
/// All of them are bound before any is served, so a half-usable
/// server isn't left running when the second address is already taken.
/// Ctrl-C stops them together.
pub async fn serve(state: AppState, listen: &[Listen], socket_mode: Option<u32>) -> Result<()> {
    if listen.is_empty() {
        anyhow::bail!("no listen address given");
    }
    let app = router(state);
    let mode = socket_mode.unwrap_or(DEFAULT_SOCKET_MODE);

    let mut bound = Vec::with_capacity(listen.len());
    for spec in listen {
        bound.push(bind(spec, mode).await?);
    }

    // One Ctrl-C wakes every accept loop: the signal future is
    // awaited once and the result fanned out over a watch channel,
    // since `tokio::signal::ctrl_c` can't be awaited from several
    // places at once.
    let (tx, rx) = tokio::sync::watch::channel(false);
    tokio::spawn(async move {
        shutdown().await;
        let _ = tx.send(true);
    });

    let mut tasks = Vec::with_capacity(bound.len());
    for listener in bound {
        let app = app.clone();
        let rx = rx.clone();
        tasks.push(tokio::spawn(async move { listener.serve(app, rx).await }));
    }

    // Any listener failing takes the whole server down: the remaining
    // ones would otherwise keep the process alive while silently
    // serving less than was asked for.
    let mut result = Ok(());
    for task in tasks {
        match task.await {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                if result.is_ok() {
                    result = Err(err);
                }
            }
            Err(err) => {
                if result.is_ok() {
                    result = Err(anyhow::Error::new(err).context("listener task panicked"));
                }
            }
        }
    }
    result
}

/// A bound socket, ready to accept.
enum Bound {
    Tcp(tokio::net::TcpListener),
    Unix(tokio::net::UnixListener, PathBuf),
}

/// Bind one [`Listen`], logging what was bound. Binding is separated
/// from accepting so every address is checked before the first
/// request is served.
async fn bind(listen: &Listen, mode: u32) -> Result<Bound> {
    match listen {
        Listen::Tcp(addr) => {
            let listener = tokio::net::TcpListener::bind(addr)
                .await
                .with_context(|| format!("binding {addr}"))?;
            let bound = listener.local_addr().unwrap_or(*addr);
            tracing::info!(%bound, "listening");
            Ok(Bound::Tcp(listener))
        }
        Listen::Unix(path) => {
            // Best-effort removal of a stale socket. systemd's
            // ExecStartPre does this too, but running by hand benefits.
            let _ = fs::remove_file(path);
            let listener = tokio::net::UnixListener::bind(path)
                .with_context(|| format!("binding {}", path.display()))?;
            {
                use std::os::unix::fs::PermissionsExt;
                let mut perms = fs::metadata(path)
                    .with_context(|| format!("stat {}", path.display()))?
                    .permissions();
                perms.set_mode(mode);
                fs::set_permissions(path, perms)
                    .with_context(|| format!("chmod {}", path.display()))?;
            }
            tracing::info!(path = %path.display(), mode = format!("{mode:o}"), "listening");
            Ok(Bound::Unix(listener, path.clone()))
        }
    }
}

impl Bound {
    /// Accept until `shutdown` flips. The unix socket is unlinked on
    /// the way out so a restart doesn't trip over it.
    async fn serve(
        self,
        app: Router,
        mut shutdown: tokio::sync::watch::Receiver<bool>,
    ) -> Result<()> {
        match self {
            Self::Tcp(listener) => axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    let _ = shutdown.wait_for(|stop| *stop).await;
                })
                .await
                .context("serving HTTP"),
            Self::Unix(listener, path) => {
                let result = serve_unix(listener, app, shutdown).await;
                let _ = fs::remove_file(&path);
                result
            }
        }
    }
}

/// Accept-loop for a unix socket. axum 0.7's `serve` only takes a
/// `TcpListener`, so hyper is driven directly here. Each connection
/// gets its own task and a `Router` clone, which is cheap (an `Arc`
/// internally).
async fn serve_unix(
    listener: tokio::net::UnixListener,
    app: Router,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) -> Result<()> {
    use hyper::body::Incoming;
    use hyper::service::service_fn;
    use hyper_util::rt::{TokioExecutor, TokioIo};
    use hyper_util::server::conn::auto::Builder;
    use tower_service::Service;

    loop {
        let stream = tokio::select! {
            accepted = listener.accept() => accepted.context("accepting connection")?.0,
            _ = shutdown.wait_for(|stop| *stop) => return Ok(()),
        };
        let io = TokioIo::new(stream);
        let app = app.clone();
        tokio::spawn(async move {
            let svc = service_fn(move |req: hyper::Request<Incoming>| {
                let mut app = app.clone();
                let req = req.map(axum::body::Body::new);
                async move { app.call(req).await }
            });
            if let Err(err) = Builder::new(TokioExecutor::new())
                .serve_connection(io, svc)
                .await
            {
                warn!(error = %err, "connection failed");
            }
        });
    }
}

async fn shutdown() {
    if let Err(e) = tokio::signal::ctrl_c().await {
        warn!(error = %e, "failed to install Ctrl-C handler");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listen_spec_picks_transport() {
        assert_eq!(
            Listen::parse("unix:/run/tripmate.sock").unwrap(),
            Listen::Unix(PathBuf::from("/run/tripmate.sock"))
        );
        assert_eq!(
            Listen::parse("127.0.0.1:3000").unwrap(),
            Listen::Tcp("127.0.0.1:3000".parse().unwrap())
        );
        assert_eq!(
            Listen::parse("not-an-address").unwrap_err().to_string(),
            "parsing listen spec \"not-an-address\""
        );
        assert_eq!(
            Listen::parse("unix:").unwrap_err().to_string(),
            "listen spec \"unix:\" has an empty socket path"
        );
    }

    #[test]
    fn listen_spec_round_trips_through_display() {
        for spec in ["127.0.0.1:3000", "unix:/run/tripmate.sock"] {
            assert_eq!(Listen::parse(spec).unwrap().to_string(), spec);
        }
    }
}
