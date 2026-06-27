//! Cooperative shutdown (SIGINT / SIGTERM / SIGHUP) for harvest flush (PR9).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// Spawn a task that sets `stop_requested` when the operator sends a stop signal.
pub fn spawn_shutdown_listener(stop_requested: Arc<AtomicBool>) {
    tokio::spawn(async move {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{signal, SignalKind};
            let mut sigint =
                signal(SignalKind::interrupt()).expect("register SIGINT for harvest shutdown");
            let mut sigterm =
                signal(SignalKind::terminate()).expect("register SIGTERM for harvest shutdown");
            let mut sighup =
                signal(SignalKind::hangup()).expect("register SIGHUP for harvest shutdown");
            tokio::select! {
                _ = sigint.recv() => {}
                _ = sigterm.recv() => {}
                _ = sighup.recv() => {}
            }
        }
        #[cfg(not(unix))]
        {
            tokio::signal::ctrl_c()
                .await
                .expect("register ctrl-c for harvest shutdown");
        }
        stop_requested.store(true, Ordering::SeqCst);
    });
}

pub fn shutdown_requested(stop: &AtomicBool) -> bool {
    stop.load(Ordering::SeqCst)
}