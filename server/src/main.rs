//! Serves the lookup API.
//!
//! Settings come from the environment:
//!   PHONELOOKUP_ADDR     listen address (default 127.0.0.1:8090; the
//!                        Python tool already uses :8080 for the flow service)
//!   PHONELOOKUP_DB       snapshot path (default data/phonelookup.db)
//!   PHONELOOKUP_THREADS  worker threads (default: one per core)
//!
//! `kill -HUP <pid>` reloads the snapshot after scripts/build_db.py runs; a
//! failed reload keeps the old data.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use tokio::net::TcpListener;

use phonelookup_server::data;
use phonelookup_server::http::{handle, App};

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

/// A client that sends no complete request head in this time is dropped, so
/// idle half-open sockets cannot pile up.
const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(10);
/// Pause after a failed accept (e.g. out of file descriptors) instead of
/// spinning or exiting.
const ACCEPT_BACKOFF: Duration = Duration::from_millis(50);

struct Config {
    addr: SocketAddr,
    db: PathBuf,
    threads: usize,
}

fn config() -> Result<Config, String> {
    let var = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
    let addr = var("PHONELOOKUP_ADDR").unwrap_or_else(|| "127.0.0.1:8090".into());
    let threads = match var("PHONELOOKUP_THREADS") {
        Some(n) => n
            .parse()
            .map_err(|_| format!("PHONELOOKUP_THREADS={n} is not a number"))?,
        None => std::thread::available_parallelism().map_or(1, usize::from),
    };
    Ok(Config {
        addr: addr
            .parse()
            .map_err(|_| format!("PHONELOOKUP_ADDR={addr} is not host:port"))?,
        db: var("PHONELOOKUP_DB")
            .map_or_else(|| PathBuf::from("data/phonelookup.db"), PathBuf::from),
        threads: threads.max(1),
    })
}

fn main() -> ExitCode {
    let config = match config() {
        Ok(config) => config,
        Err(err) => {
            eprintln!("level=error msg=\"bad config\" error={err:?}");
            return ExitCode::from(2);
        }
    };
    let started = Instant::now();
    let snapshot = match data::load(&config.db) {
        Ok(snapshot) => snapshot,
        Err(err) => {
            eprintln!(
                "level=error msg=\"load snapshot\" error={:?}",
                err.to_string()
            );
            return ExitCode::FAILURE;
        }
    };
    eprintln!(
        "level=info msg=\"snapshot loaded\" path={} ms={} geo_prefixes={} carrier_prefixes={}",
        config.db.display(),
        started.elapsed().as_millis(),
        snapshot.geo.len(),
        snapshot.carrier.len(),
    );
    let app: &'static App = Box::leak(Box::new(App {
        snapshot: ArcSwap::from_pointee(snapshot),
        db_path: config.db.clone(),
    }));
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(config.threads)
        // Parse each worker's libphonenumber metadata before traffic arrives.
        .on_thread_start(move || phonelookup_server::lookup::warm(&app.snapshot.load()))
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => {
            eprintln!(
                "level=error msg=\"start runtime\" error={:?}",
                err.to_string()
            );
            return ExitCode::FAILURE;
        }
    };
    match runtime.block_on(serve(app, config.addr, config.threads)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("level=error msg=serve error={:?}", err.to_string());
            ExitCode::FAILURE
        }
    }
}

async fn serve(app: &'static App, addr: SocketAddr, threads: usize) -> std::io::Result<()> {
    let listener = TcpListener::bind(addr).await?;
    eprintln!("level=info msg=listening addr={addr} threads={threads}");
    tokio::spawn(reload_on_hangup(app));
    let mut builder = http1::Builder::new();
    builder
        .timer(TokioTimer::new())
        .header_read_timeout(HEADER_READ_TIMEOUT)
        .keep_alive(true);
    let shutdown = shutdown_signal();
    tokio::pin!(shutdown);
    loop {
        let stream = tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => stream,
                Err(err) => {
                    eprintln!("level=warn msg=\"accept failed\" error={:?}", err.to_string());
                    tokio::time::sleep(ACCEPT_BACKOFF).await;
                    continue;
                }
            },
            () = &mut shutdown => {
                eprintln!("level=info msg=\"shutting down\"");
                return Ok(());
            }
        };
        // Responses are one small write; Nagle would only delay them.
        let _ = stream.set_nodelay(true);
        let builder = builder.clone();
        tokio::spawn(async move {
            let service = service_fn(move |req| handle(app, req));
            // A client that disconnects mid-request is not a server error.
            let _ = builder
                .serve_connection(TokioIo::new(stream), service)
                .await;
        });
    }
}

/// Resolves on Ctrl-C or SIGTERM.
async fn shutdown_signal() {
    use tokio::signal::unix::{signal, SignalKind};
    let terminate = async {
        match signal(SignalKind::terminate()) {
            Ok(mut stream) => {
                stream.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        () = terminate => {}
    }
}

/// Swaps in a fresh snapshot on SIGHUP. Loading runs on a blocking thread, so
/// requests keep being answered from the old snapshot meanwhile.
async fn reload_on_hangup(app: &'static App) {
    use tokio::signal::unix::{signal, SignalKind};
    let Ok(mut hangups) = signal(SignalKind::hangup()) else {
        eprintln!("level=warn msg=\"SIGHUP reload unavailable\"");
        return;
    };
    while hangups.recv().await.is_some() {
        let path = app.db_path.clone();
        match tokio::task::spawn_blocking(move || data::load(&path)).await {
            Ok(Ok(snapshot)) => {
                app.snapshot.store(Arc::new(snapshot));
                eprintln!("level=info msg=\"snapshot reloaded\"");
            }
            Ok(Err(err)) => eprintln!(
                "level=error msg=\"reload failed; keeping old snapshot\" error={:?}",
                err.to_string()
            ),
            Err(err) => eprintln!(
                "level=error msg=\"reload task failed\" error={:?}",
                err.to_string()
            ),
        }
    }
}
