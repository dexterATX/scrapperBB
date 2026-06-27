//! Periodic checkpoint flush during harvest (DESIGN PR9).

use crate::config::ScrapeConfig;
use crate::export::{write_leads, ExportError, ExportPaths};
use crate::parse::{search_meta_from_url, Listing, ScrapeOutput};
use dashmap::DashMap;
use std::path::PathBuf;

/// Gate for page- and listing-based checkpoint writes.
pub struct CheckpointGate {
    paths: ExportPaths,
    every_pages: u32,
    every_listings: Option<u32>,
    last_pages_mark: u32,
    last_listings_mark: usize,
    search_url: String,
}

impl CheckpointGate {
    pub fn new(
        output_dir: PathBuf,
        base_name: &str,
        search_url: &str,
        config: &ScrapeConfig,
    ) -> Self {
        let json = output_dir.join(format!("{base_name}.json"));
        let csv = output_dir.join(format!("{base_name}.csv"));
        Self {
            paths: ExportPaths::new(json, csv),
            every_pages: config.checkpoint_every.max(1),
            every_listings: config.checkpoint_every_listings,
            last_pages_mark: 0,
            last_listings_mark: 0,
            search_url: search_url.to_string(),
        }
    }

    pub fn paths(&self) -> &ExportPaths {
        &self.paths
    }

    /// Write current dedup snapshot (shutdown, harvest error, or final flush).
    pub fn flush_now(
        &mut self,
        dedup: &DashMap<String, Listing>,
    ) -> Result<(), ExportError> {
        let output = scrape_output_from_dedup(&self.search_url, dedup);
        write_leads(&output, &self.paths)
    }

    /// Flush when page or listing thresholds are crossed since the last checkpoint.
    pub fn maybe_checkpoint(
        &mut self,
        pages: u32,
        dedup: &DashMap<String, Listing>,
    ) -> Result<bool, ExportError> {
        let listings = dedup.len();
        let pages_due = pages >= self.last_pages_mark.saturating_add(self.every_pages);
        let listings_due = self
            .every_listings
            .is_some_and(|n| listings >= self.last_listings_mark.saturating_add(n as usize));
        if !pages_due && !listings_due {
            return Ok(false);
        }
        let output = scrape_output_from_dedup(&self.search_url, dedup);
        write_leads(&output, &self.paths)?;
        self.last_pages_mark = pages;
        self.last_listings_mark = listings;
        Ok(true)
    }
}

pub fn scrape_output_from_dedup(
    search_url: &str,
    dedup: &DashMap<String, Listing>,
) -> ScrapeOutput {
    let (query, location) = search_meta_from_url(search_url);
    let mut listings: Vec<Listing> = dedup.iter().map(|e| e.value().clone()).collect();
    listings.sort_by(|a, b| a.id.cmp(&b.id));
    ScrapeOutput::new(query, location, search_url, listings)
}