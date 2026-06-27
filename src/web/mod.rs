//! Local operator web UI (PR12).

mod routes;
mod runner;
mod state;

pub use routes::{asset_dir, ui_port};
pub use runner::resolve_scrape_binary;
pub use state::AppState;

use std::net::SocketAddr;
use std::sync::Arc;

/// Bind address — localhost only (operator tool; no auth in v1).
pub fn bind_addr(port: u16) -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], port))
}

pub async fn serve(state: Arc<AppState>, port: u16) -> Result<(), std::io::Error> {
    let assets = routes::asset_dir();
    let app = routes::router(state, assets);
    let addr = bind_addr(port);
    eprintln!("scrape-web: http://{addr}");
    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, app).await
}