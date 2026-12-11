//! Store write-latency benchmark: legacy write path vs the buffered / per-key / background
//! paths, at realistic lyrics-cache sizes.
//!
//! ```text
//! cargo run --release -p biu-core --example store_bench -- [entries...] [--dir DIR] [--reps N]
//! cargo run --release -p biu-core --example store_bench -- 1000 3000
//! ```
//!
//! Columns (median of `--reps` runs, default 5; every write is durable: fsync + rename +
//! dir fsync):
//! * `legacy put` — the pre-change path, replicated exactly: parse the whole
//!   lyrics-cache.json, merge, `to_writer_pretty` straight into an unbuffered `File`.
//! * `buf put` — the same monolithic merge through today's `Store::merge` (BufWriter).
//! * `per-key put` / `per-key get` — `lyrics::cache::save` / `load` after migration.
//! * `legacy get` — full parse of the monolithic file for one key (old `load_cached_lyrics`).
//! * `queue sync` / `queue enqueue` — persisting a play queue of N items synchronously
//!   (what the UI thread used to pay) vs `StoreWriter::merge` (what it pays now).
//! * `migrate` — one-time copy of N legacy entries into per-key files.

use biu_core::lyrics::cache;
use biu_core::store::Store;
use biu_core::store_writer::StoreWriter;
use serde_json::{Map, Value, json};
use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

fn lrc(seed: usize, lines: usize, text: &str) -> String {
    (0..lines)
        .map(|i| {
            format!(
                "[{:02}:{:02}.{:02}]{text}{i}",
                (i * 4) / 60,
                (i * 4) % 60,
                (seed + i) % 100
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// ~6–8 KB on disk, like the real entries measured in the audit (5.6–8.3 KB).
fn entry(i: usize) -> Value {
    json!({
        "lyrics": lrc(i, 48, "我们在风里唱着不会结束的歌"),
        "tLyrics": lrc(i, 48, "We sing a song that never ends in the wind"),
        "rLyrics": lrc(i, 48, "wo men zai feng li chang zhe bu hui jie shu de ge"),
        "offset": 0.0,
        "source": "netease",
        "matcherVersion": 7
    })
}

fn key(i: usize) -> String {
    format!("BV{i:08}:1")
}

/// The pre-change `Store::merge` + `write_json` + `atomic_write`, byte for byte.
fn legacy_put(path: &Path, key: &str, value: &Value) {
    let mut current: Map<String, Value> = match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap(),
        Err(_) => Map::new(),
    };
    current.extend(json!({ key: value }).as_object().unwrap().clone());
    let value = Value::Object(current);
    let parent = path.parent().unwrap();
    let temp = parent.join(format!(".{}.part", uuid::Uuid::new_v4()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)
        .unwrap();
    serde_json::to_writer_pretty(&mut file, &value).unwrap();
    file.write_all(b"\n").unwrap();
    file.sync_all().unwrap();
    drop(file);
    fs::rename(&temp, path).unwrap();
    File::open(parent).unwrap().sync_all().unwrap();
}

fn legacy_get(path: &Path, key: &str) -> bool {
    let bytes = fs::read(path).unwrap();
    let map: Map<String, Value> = serde_json::from_slice(&bytes).unwrap();
    map.get(key).is_some()
}

fn median(mut samples: Vec<Duration>) -> Duration {
    samples.sort();
    samples[samples.len() / 2]
}

fn time(reps: usize, mut f: impl FnMut(usize)) -> Duration {
    median(
        (0..reps)
            .map(|rep| {
                let started = Instant::now();
                f(rep);
                started.elapsed()
            })
            .collect(),
    )
}

fn ms(d: Duration) -> String {
    let ms = d.as_secs_f64() * 1e3;
    if ms < 1.0 {
        format!("{ms:.3}")
    } else {
        format!("{ms:.1}")
    }
}

fn seed_legacy(dir: &Path, n: usize) -> (PathBuf, u64) {
    let path = dir.join("lyrics-cache.json");
    let map: Map<String, Value> = (0..n).map(|i| (key(i), entry(i))).collect();
    let mut file = BufWriter::new(File::create(&path).unwrap());
    serde_json::to_writer_pretty(&mut file, &Value::Object(map)).unwrap();
    file.flush().unwrap();
    let len = fs::metadata(&path).unwrap().len();
    (path, len)
}

fn run(root: &Path, n: usize, reps: usize) {
    let dir = root.join(format!("n{n}"));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let store = Store::new(&dir);
    let (legacy, bytes) = seed_legacy(&dir, n);
    let probe = key(n / 2);

    let legacy_get_t = time(reps, |_| assert!(legacy_get(&legacy, &probe)));
    let legacy_put_t = time(reps, |rep| {
        legacy_put(&legacy, &format!("new-legacy-{rep}"), &entry(rep))
    });
    let buf_put_t = time(reps, |rep| {
        store
            .merge(
                "lyrics-cache",
                json!({ format!("new-buf-{rep}"): entry(rep) }),
                false,
            )
            .unwrap()
    });

    let started = Instant::now();
    let report = cache::migrate_legacy(&store).unwrap();
    let migrate_t = started.elapsed();
    assert!(report.copied >= n, "{report:?}");

    let perkey_put_t = time(reps, |rep| {
        cache::save(&store, &format!("new-perkey-{rep}"), entry(rep), false).unwrap()
    });
    let perkey_get_t = time(reps, |_| {
        assert!(cache::load(&store, &probe).unwrap().is_some())
    });

    // Play queue with N items: synchronous write vs enqueue on the background writer.
    let queue = json!({
        "items": (0..n).map(|i| json!({"id": key(i), "title": format!("曲目 {i}"), "page": 1, "cover": "https://i0.hdslb.com/bfs/archive/x.jpg"})).collect::<Vec<_>>(),
        "currentIndex": 0,
        "mode": "sequence",
    });
    let queue_sync_t = time(reps, |rep| {
        let mut q = queue.clone();
        q["currentIndex"] = json!(rep);
        store.write("play-queue", q).unwrap();
    });
    let writer = StoreWriter::spawn(store.clone());
    let enqueue_samples: Vec<Duration> = (0..50)
        .map(|rep| {
            let mut q = queue.clone();
            q["currentIndex"] = json!(rep);
            let started = Instant::now();
            writer.merge("play-queue", q).unwrap();
            started.elapsed()
        })
        .collect();
    let flush_started = Instant::now();
    writer.flush();
    let drain_t = flush_started.elapsed();
    let enqueue_max = *enqueue_samples.iter().max().unwrap();
    let enqueue_t = median(enqueue_samples);
    let stats = writer.stats();
    assert_eq!(store.read("play-queue").unwrap()["currentIndex"], 49);

    println!(
        "| {n} | {:.1} MB | {} | {} | {} | {} | {} | {} | {} | {} (max {}) | {} | {} → {} writes |",
        bytes as f64 / 1e6,
        ms(legacy_put_t),
        ms(buf_put_t),
        ms(perkey_put_t),
        ms(legacy_get_t),
        ms(perkey_get_t),
        ms(migrate_t),
        ms(queue_sync_t),
        ms(enqueue_t),
        ms(enqueue_max),
        ms(drain_t),
        stats.submitted,
        stats.applied,
    );
    let _ = fs::remove_dir_all(&dir);
}

fn main() {
    let mut sizes = Vec::new();
    let mut root = std::env::temp_dir().join("biu-store-bench");
    let mut reps = 5;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--dir" => root = PathBuf::from(args.next().expect("--dir DIR")),
            "--reps" => reps = args.next().expect("--reps N").parse().expect("reps"),
            n => sizes.push(n.parse::<usize>().expect("entry count")),
        }
    }
    if sizes.is_empty() {
        sizes = vec![1_000, 3_000];
    }
    println!(
        "all times in ms (median of {reps}); dir = {}",
        root.display()
    );
    println!(
        "| entries | legacy file | legacy put (unbuffered) | buf put (monolithic) | per-key put | legacy get | per-key get | migrate (once) | queue sync write | queue enqueue (UI thread) | writer drain | coalescing |"
    );
    println!("|---|---|---|---|---|---|---|---|---|---|---|---|");
    for n in sizes {
        run(&root, n, reps);
    }
}
