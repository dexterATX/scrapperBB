//! PR6 criterion gate: `serde_json` vs `simd-json` on fixture body.
//!
//! **simd-json:** Not a dependency yet (DESIGN requires owned `Vec<u8>` copy before parse).
//! Hot path and unit tests stay on `serde_json` until the optional bench below shows a clear win.
//! Enable with: `cargo bench -p scrapperv1 --bench parse_graphql --features bench-simd-json`
//! (feature stub — wire `simd-json` dev-dep when promoting to harvest hot path, likely PR8+).

use criterion::{black_box, criterion_group, criterion_main, Criterion};
use scrapperv1::parse::graphql::parse_listings_from_response;
use std::path::PathBuf;

fn fixture_body() -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/graphql/response_page1.json");
    std::fs::read_to_string(path).expect("response_page1.json")
}

fn bench_parse_listings(c: &mut Criterion) {
    let body = fixture_body();
    let paths = vec!["data.marketplace_search.feed_units.edges".to_string()];
    c.bench_function("parse_listings_serde_json", |b| {
        b.iter(|| {
            let listings =
                parse_listings_from_response(black_box(&body), black_box(&paths)).expect("parse");
            black_box(listings.len())
        });
    });
}

// Stub group for simd-json comparison (DESIGN PR6). Wire dev-dep + body copy when promoting.
// Run: `cargo bench -p scrapperv1 --bench parse_graphql --features bench-simd-json`
#[cfg(feature = "bench-simd-json")]
fn bench_parse_listings_simd(c: &mut Criterion) {
    let body = fixture_body();
    let _ = (c, body);
    // TODO(PR8+): simd_json::from_slice(&mut body.into_bytes()) vs serde_json above
}

#[cfg(feature = "bench-simd-json")]
criterion_group!(simd_benches, bench_parse_listings_simd);

criterion_group!(benches, bench_parse_listings);
#[cfg(feature = "bench-simd-json")]
criterion_group!(all_benches, benches, simd_benches);
#[cfg(feature = "bench-simd-json")]
criterion_main!(all_benches);
#[cfg(not(feature = "bench-simd-json"))]
criterion_main!(benches);
