//! Atomic `leads-*.json` / `.csv` export and harvest checkpoints (PR9).

mod checkpoint;
mod shutdown;
mod writer;

pub use checkpoint::{scrape_output_from_dedup, CheckpointGate};
pub use shutdown::{shutdown_requested, spawn_shutdown_listener};
pub use writer::{atomic_write, csv_escape, write_leads, ExportError, ExportPaths};