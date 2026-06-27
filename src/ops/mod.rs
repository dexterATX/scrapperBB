//! Operator utilities (PR11 overlap / benchmark helpers).

mod overlap;

pub use overlap::{
    compare_leads_files, listing_ids_from_leads_json, LeadsOverlapReport, OverlapError,
};

/// Harvest-phase throughput (listings per second). DESIGN v1.0 gate: ≥ 30 on benchmark profile.
pub fn sustained_listings_per_sec(unique_listings: usize, harvest_duration_ms: u64) -> f64 {
    if harvest_duration_ms == 0 {
        return 0.0;
    }
    unique_listings as f64 / (harvest_duration_ms as f64 / 1000.0)
}