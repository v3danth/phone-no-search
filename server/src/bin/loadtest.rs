//! Keep-alive load generator for the lookup API: p50/p95/p99 latency and
//! throughput, from N connections each sending one request at a time.
//!
//!   cargo run --release --bin loadtest -- [ADDR] [CONNECTIONS] [SECONDS]
//!   defaults: 127.0.0.1:8090 64 10
//!
//! Numbers are synthetic: 90% random India mobiles (every block, known or
//! not), 10% from one US exchange. Running on the server's own machine takes
//! CPU from it, so treat the numbers as a lower bound.

use std::net::SocketAddr;
use std::time::{Duration, Instant};

use bytes::Bytes;
use http_body_util::{BodyExt, Empty};
use hyper::client::conn::http1;
use hyper::header::HOST;
use hyper::Request;
use hyper_util::rt::TokioIo;
use tokio::net::TcpStream;

const NUMBER_POOL: usize = 100_000;

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let addr: SocketAddr = args
        .first()
        .map_or("127.0.0.1:8090", String::as_str)
        .parse()
        .expect("ADDR");
    let connections: usize = args
        .get(1)
        .map_or(Ok(64), |n| n.parse())
        .expect("CONNECTIONS");
    let seconds: u64 = args.get(2).map_or(Ok(10), |n| n.parse()).expect("SECONDS");

    let paths: &'static [String] = Vec::leak(synthetic_paths(NUMBER_POOL));
    let deadline = Instant::now() + Duration::from_secs(seconds);
    let started = Instant::now();
    let workers: Vec<_> = (0..connections)
        .map(|id| tokio::spawn(worker(addr, paths, id, deadline)))
        .collect();
    let mut latencies = Vec::new();
    let mut errors = 0u64;
    for worker in workers {
        let (lat, err) = worker.await.expect("worker panicked");
        latencies.extend(lat);
        errors += err;
    }
    let elapsed = started.elapsed().as_secs_f64();
    latencies.sort_unstable();
    let pct = |p: f64| {
        latencies
            .get(((latencies.len() as f64 * p) as usize).min(latencies.len().saturating_sub(1)))
            .copied()
            .unwrap_or(0)
    };
    println!(
        "connections={connections} seconds={seconds} requests={} errors={errors} rps={:.0} \
         p50_us={} p95_us={} p99_us={} max_us={}",
        latencies.len(),
        latencies.len() as f64 / elapsed,
        pct(0.50),
        pct(0.95),
        pct(0.99),
        latencies.last().copied().unwrap_or(0),
    );
}

/// Sends requests on one keep-alive connection until the deadline; returns
/// each latency in microseconds and the error count.
async fn worker(
    addr: SocketAddr,
    paths: &'static [String],
    id: usize,
    deadline: Instant,
) -> (Vec<u32>, u64) {
    let mut latencies = Vec::with_capacity(200_000);
    let Ok(stream) = TcpStream::connect(addr).await else {
        return (latencies, 1);
    };
    let _ = stream.set_nodelay(true);
    let Ok((mut sender, connection)) = http1::handshake(TokioIo::new(stream)).await else {
        return (latencies, 1);
    };
    tokio::spawn(connection);
    let mut errors = 0;
    let mut i = id.wrapping_mul(7919);
    while Instant::now() < deadline {
        let path = &paths[i % paths.len()];
        i += 1;
        let request = Request::get(path.as_str())
            .header(HOST, "localhost")
            .body(Empty::<Bytes>::new())
            .expect("request");
        let sent = Instant::now();
        match sender.send_request(request).await {
            Ok(response) => {
                let ok = response.status().is_success();
                let read = response.into_body().collect().await.is_ok();
                latencies.push(sent.elapsed().as_micros() as u32);
                if !(ok && read) {
                    errors += 1;
                }
            }
            Err(_) => {
                errors += 1;
                break;
            }
        }
    }
    (latencies, errors)
}

/// Deterministic request paths (xorshift), so runs are comparable.
fn synthetic_paths(count: usize) -> Vec<String> {
    let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut next = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    (0..count)
        .map(|_| {
            let r = next();
            if r % 10 == 0 {
                format!("/v1/lookup/1650253{:04}", r / 10 % 10_000)
            } else {
                format!("/v1/lookup/91{}", 6_000_000_000 + r % 4_000_000_000)
            }
        })
        .collect()
}
