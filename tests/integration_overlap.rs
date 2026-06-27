//! Leads overlap / Jaccard (PR11, informational compare procedure).

use scrapperv1::ops::compare_leads_files;
use std::path::PathBuf;

fn fixtures() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

#[test]
fn overlap_fixture_samples_match_expected_jaccard() {
    let r = compare_leads_files(
        &fixtures().join("leads_node_sample.json"),
        &fixtures().join("leads_rust_sample.json"),
        20,
    )
    .expect("compare fixture leads");
    assert_eq!(r.node_count, 4);
    assert_eq!(r.rust_count, 4);
    assert_eq!(r.intersection, 2);
    assert_eq!(r.union, 6);
    assert!((r.jaccard - 1.0 / 3.0).abs() < 1e-9);
}