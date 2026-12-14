//! Micro-benchmark of one lookup (no HTTP), per number shape.
//!
//!   cargo bench          (needs data/phonelookup.db; run scripts/build_db.py)

use std::hint::black_box;
use std::path::PathBuf;

use criterion::{criterion_group, criterion_main, Criterion};
use phonelookup_server::{data, lookup::write_lookup};

fn lookups(c: &mut Criterion) {
    let path = std::env::var_os("PHONELOOKUP_DB").map_or_else(
        || PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../data/phonelookup.db"),
        PathBuf::from,
    );
    let snapshot = data::load(&path).expect("build the snapshot first: scripts/build_db.py");
    let mut out = Vec::with_capacity(4096);
    let cases = [
        ("india_known_block", "919738400000"),
        ("india_unallocated", "916000000123"),
        ("us_landline_or_mobile", "16502530000"),
        ("uk_mobile", "447400123456"),
        ("unparseable", "abc"),
    ];
    for (name, number) in cases {
        c.bench_function(name, |b| {
            b.iter(|| {
                out.clear();
                write_lookup(&snapshot, black_box(number), &mut out);
                black_box(out.len())
            })
        });
    }
}

criterion_group!(benches, lookups);
criterion_main!(benches);
