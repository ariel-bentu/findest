//! Content-search benchmark (`content:` queries).
//!
//! Build an index once (kept fixed so runs compare like with like):
//!   cargo run --release -p findest-core --example content_bench -- build <index-file> <root>...
//! Time a query (one process per query, so peak memory is per query):
//!   cargo run --release -p findest-core --example content_bench -- run <index-file> <runs> <query>...
//! Several queries in one `run` are timed back to back as one total, like typing.
//! The app's two-phase search (Spotlight's files first), phase by phase:
//!   cargo run --release -p findest-core --example content_bench -- staged <index-file> <query>
//! `scripts/content-bench.sh` runs a fixed set of queries.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use findest_core::search::*;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("build") => build(&args[1], &args[2..]),
        Some("run") => run(&args[1], args[2].parse().expect("runs"), &args[3..]),
        Some("staged") => staged(&args[1], &args[2]),
        _ => eprintln!("usage: content_bench build <index> <root>... | run <index> <runs> <query>... | staged <index> <query>"),
    }
}

fn build(file: &str, roots: &[String]) {
    let roots: Vec<_> = roots.iter().map(std::path::PathBuf::from).collect();
    let ex = Excludes::new(&["**/node_modules".into(), "**/.git".into()]);
    let index = Index::build(&roots, &ex, &AtomicUsize::new(0), &AtomicBool::new(false));
    index.save(std::path::Path::new(file)).unwrap();
    println!("indexed {} entries", index.len());
}

fn run(file: &str, runs: usize, queries: &[String]) {
    let index = Index::load(std::path::Path::new(file)).unwrap();
    let queries: Vec<Query> = queries.iter().map(|q| parse(q).unwrap()).collect();
    let opts = SearchOptions::default();
    let once = || {
        let scanned = AtomicUsize::new(0);
        let mut hits = 0;
        for q in &queries {
            hits = search(&index, q, &opts, &scanned, &AtomicBool::new(false)).unwrap().ids.len();
        }
        (hits, scanned.load(Ordering::Relaxed))
    };
    let rss_before = max_rss();
    once(); // warm the page cache
    let cpu0 = cpu_time();
    let mut times = Vec::new();
    let mut last = (0, 0);
    for _ in 0..runs {
        let t = Instant::now();
        last = once();
        times.push(t.elapsed());
    }
    let cpu = (cpu_time() - cpu0) / runs as u32;
    times.sort();
    let ms = |d: Duration| d.as_secs_f64() * 1000.0;
    println!(
        "median {:8.1} ms  min {:8.1} ms  cpu {:8.1} ms  hits {:6}  read {:6}  +rss {:5} MB",
        ms(times[runs / 2]),
        ms(times[0]),
        ms(cpu),
        last.0,
        last.1,
        (max_rss() - rss_before) / 1_000_000,
    );
}

/// When the first phase ends and what it had found by then, against the whole search.
fn staged(file: &str, q: &str) {
    let index = Index::load(std::path::Path::new(file)).unwrap();
    let query = parse(q).unwrap();
    let progress = ContentProgress::default();
    let t = Instant::now();
    let done = AtomicBool::new(false);
    std::thread::scope(|s| {
        s.spawn(|| {
            while !done.load(Ordering::Relaxed) {
                if progress.second_phase.load(Ordering::Relaxed) > 0 {
                    let found = progress.found.lock().unwrap().len();
                    let read = progress.read.load(Ordering::Relaxed);
                    println!("phase 1:   {found:6} found, {read:6} files read, {:8.1?}", t.elapsed());
                    return;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        let result = search_staged(&index, &query, &SearchOptions::default(), &progress, &AtomicBool::new(false)).unwrap();
        done.store(true, Ordering::Relaxed);
        println!("all:       {:6} found, {:6} files read, {:8.1?}", result.ids.len(), progress.read.load(Ordering::Relaxed), t.elapsed());
    });
}

fn usage() -> libc::rusage {
    let mut u: libc::rusage = unsafe { std::mem::zeroed() };
    unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut u) };
    u
}

/// Peak resident memory in bytes (macOS reports bytes, Linux kilobytes).
fn max_rss() -> i64 {
    let rss = usage().ru_maxrss as i64;
    if cfg!(target_os = "macos") { rss } else { rss * 1024 }
}

fn cpu_time() -> Duration {
    let u = usage();
    let tv = |t: libc::timeval| Duration::new(t.tv_sec as u64, t.tv_usec as u32 * 1000);
    tv(u.ru_utime) + tv(u.ru_stime)
}
