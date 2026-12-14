//! A tight lookup loop to attach a profiler to (macOS: `sample <pid> 3`;
//! Linux: `perf record -g`). Numbers are synthetic India mobiles spread over
//! every block.
//!
//!   cargo build --release --example profile_loop
//!   ./target/release/examples/profile_loop [ITERATIONS]

use std::path::PathBuf;

fn main() {
    let path = std::env::var_os("PHONELOOKUP_DB").map_or_else(
        || PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../data/phonelookup.db"),
        PathBuf::from,
    );
    let iterations: u64 = std::env::args()
        .nth(1)
        .map_or(3_000_000, |n| n.parse().expect("ITERATIONS"));
    let snapshot = phonelookup_server::data::load(&path).expect("build the snapshot first");
    let mut out = Vec::with_capacity(4096);
    let mut number = String::with_capacity(16);
    let mut bytes = 0usize;
    for i in 0..iterations {
        out.clear();
        number.clear();
        number.push_str("91");
        number
            .push_str(itoa::Buffer::new().format(6_000_000_000 + (i * 7_919_993) % 4_000_000_000));
        phonelookup_server::lookup::write_lookup(&snapshot, &number, &mut out);
        bytes += out.len();
    }
    println!("{iterations} lookups, {bytes} bytes");
}
