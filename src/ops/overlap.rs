//! Compare two `leads-*.json` exports (Node vs Rust overlap runbook, DESIGN PR11).

use crate::parse::ScrapeOutput;
use std::collections::HashSet;
use std::fs;
use std::path::Path;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum OverlapError {
    #[error("failed to read leads file: {0}")]
    Io(#[from] std::io::Error),
    #[error("failed to parse leads JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("leads JSON missing listings array")]
    MissingListings,
}

/// Overlap statistics between two harvest exports (informational; not a v1.0 pass/fail gate).
#[derive(Debug, Clone, PartialEq)]
pub struct LeadsOverlapReport {
    pub node_count: usize,
    pub rust_count: usize,
    pub intersection: usize,
    pub union: usize,
    pub jaccard: f64,
    pub node_only: Vec<String>,
    pub rust_only: Vec<String>,
}

impl LeadsOverlapReport {
    pub fn format_summary(&self) -> String {
        format!(
            "overlap: node={} rust={} |∩|={} |∪|={} jaccard={:.4} node_only={} rust_only={}",
            self.node_count,
            self.rust_count,
            self.intersection,
            self.union,
            self.jaccard,
            self.node_only.len(),
            self.rust_only.len()
        )
    }
}

pub fn listing_ids_from_leads_json(raw: &str) -> Result<HashSet<String>, OverlapError> {
    let output: ScrapeOutput = serde_json::from_str(raw)?;
    Ok(output
        .listings
        .into_iter()
        .map(|l| l.id)
        .collect())
}

pub fn compare_leads_sets(
    node_ids: HashSet<String>,
    rust_ids: HashSet<String>,
    sample_limit: usize,
) -> LeadsOverlapReport {
    let node_count = node_ids.len();
    let rust_count = rust_ids.len();
    let intersection = node_ids.intersection(&rust_ids).count();
    let union = node_ids.union(&rust_ids).count();
    let jaccard = if union == 0 {
        0.0
    } else {
        intersection as f64 / union as f64
    };

    let mut node_only: Vec<String> = node_ids.difference(&rust_ids).cloned().collect();
    node_only.sort();
    node_only.truncate(sample_limit);

    let mut rust_only: Vec<String> = rust_ids.difference(&node_ids).cloned().collect();
    rust_only.sort();
    rust_only.truncate(sample_limit);

    LeadsOverlapReport {
        node_count,
        rust_count,
        intersection,
        union,
        jaccard,
        node_only,
        rust_only,
    }
}

/// Load two leads JSON paths (label order: first = node/reference, second = rust).
pub fn compare_leads_files(
    node_path: &Path,
    rust_path: &Path,
    sample_limit: usize,
) -> Result<LeadsOverlapReport, OverlapError> {
    let node_raw = fs::read_to_string(node_path)?;
    let rust_raw = fs::read_to_string(rust_path)?;
    let node_ids = listing_ids_from_leads_json(&node_raw)?;
    let rust_ids = listing_ids_from_leads_json(&rust_raw)?;
    Ok(compare_leads_sets(node_ids, rust_ids, sample_limit))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jaccard_matches_design_formula() {
        let a = ["1", "2", "3", "4"].into_iter().map(str::to_string).collect();
        let b = ["3", "4", "5", "6"].into_iter().map(str::to_string).collect();
        let r = compare_leads_sets(a, b, 20);
        assert_eq!(r.intersection, 2);
        assert_eq!(r.union, 6);
        assert!((r.jaccard - 2.0 / 6.0).abs() < f64::EPSILON);
        assert_eq!(r.node_only, vec!["1".to_string(), "2".to_string()]);
        assert_eq!(r.rust_only, vec!["5".to_string(), "6".to_string()]);
    }
}