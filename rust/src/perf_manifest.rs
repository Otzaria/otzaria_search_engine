//! What a performance run measured: build, machine, index, sources and options, as one
//! `kind: "manifest"` record. Only std, serde_json and sha2, so `rust/tests` can include
//! this file by `#[path]` and old revisions can be measured with it.

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

const FEATURES: &[(&str, bool)] = &[
    ("flutter-bridge", cfg!(feature = "flutter-bridge")),
    ("sqlite-bundled", cfg!(feature = "sqlite-bundled")),
    ("sqlite-host", cfg!(feature = "sqlite-host")),
    (
        "semantic-integration",
        cfg!(feature = "semantic-integration"),
    ),
    ("semantic-onnx", cfg!(feature = "semantic-onnx")),
    ("semantic-mock", cfg!(feature = "semantic-mock")),
];

/// Environment variables that change what a run does; nothing else is recorded.
const KNOB_PREFIXES: &[&str] = &[
    "OTZ_",
    "OTZARIA_PERF_",
    "OTZARIA_BENCH_",
    "OTZARIA_ONNX_",
    "RAYON_",
    "CARGO_PROFILE_",
    "RUSTFLAGS",
];

/// Bytes hashed from each end of a large file for its quick identity.
const EDGE_BYTES: u64 = 1 << 20;

/// The whole record. `index` and `sources` come from [`index_identity`] and
/// [`file_identity`]; `engine` holds facts only an open engine knows; `options` the
/// effective search options of every run.
pub(crate) fn manifest(
    harness: &str,
    index: Value,
    sources: Value,
    engine: Value,
    options: Value,
) -> Value {
    json!({
        "kind": "manifest",
        "manifest_version": 1,
        "harness": harness,
        "recorded_at_unix": unix_now(),
        "build": build_identity(),
        "machine": machine(),
        "knobs": knobs(),
        "index": index,
        "sources": sources,
        "engine": engine,
        "options": options,
    })
}

pub(crate) fn build_identity() -> Value {
    let features: Vec<&str> = FEATURES
        .iter()
        .filter(|(_, on)| *on)
        .map(|(name, _)| *name)
        .collect();
    let (git_sha, git_source, dirty) = git_identity();
    let binary = std::env::current_exe().ok();
    json!({
        "package_version": env!("CARGO_PKG_VERSION"),
        "git_sha": git_sha,
        "git_sha_source": git_source,
        "git_dirty": dirty,
        "profile": if cfg!(debug_assertions) { "debug" } else { "release" },
        "debug_assertions": cfg!(debug_assertions),
        "features": features,
        "target": {
            "arch": std::env::consts::ARCH,
            "os": std::env::consts::OS,
            "family": std::env::consts::FAMILY,
            "pointer_width": usize::BITS,
            "env": target_env(),
        },
        "rustc_on_path": command_line("rustc", &["--version"]),
        // Hashing a debug test binary whole takes seconds; release runs pay ~0.3s.
        "binary": binary.as_deref().map(|path| {
            file_identity(path, if cfg!(debug_assertions) { Hashing::Edges } else { Hashing::Full })
        }),
    })
}

fn target_env() -> &'static str {
    if cfg!(target_env = "msvc") {
        "msvc"
    } else if cfg!(target_env = "gnu") {
        "gnu"
    } else if cfg!(target_env = "musl") {
        "musl"
    } else {
        ""
    }
}

/// The engine's commit: stamped at build time, else given at run time, else the checkout
/// the test was built from (with whether it had uncommitted changes).
fn git_identity() -> (Option<String>, &'static str, Option<bool>) {
    if let Some(sha) = option_env!("OTZARIA_ENGINE_GIT_SHA").filter(|s| !s.is_empty()) {
        return (Some(sha.to_string()), "build", None);
    }
    if let Some(sha) = std::env::var("OTZARIA_ENGINE_GIT_SHA")
        .ok()
        .filter(|s| !s.is_empty())
    {
        return (Some(sha), "env", None);
    }
    let dir = env!("CARGO_MANIFEST_DIR");
    match command_line("git", &["-C", dir, "rev-parse", "HEAD"]) {
        Some(sha) => {
            let dirty = Command::new("git")
                .args(["-C", dir, "status", "--porcelain", "--untracked-files=no"])
                .output()
                .ok()
                .map(|out| !out.stdout.is_empty());
            (Some(sha), "checkout", dirty)
        }
        None => (None, "unknown", None),
    }
}

fn command_line(program: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(program).args(args).output().ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
}

pub(crate) fn machine() -> Value {
    let mut value = json!({
        "cpu_available": std::thread::available_parallelism().map(|n| n.get()).ok(),
        "storage": "not recorded",
    });
    let object = value.as_object_mut().expect("object");
    platform_machine(object);
    value
}

#[cfg(target_os = "macos")]
fn platform_machine(out: &mut Map<String, Value>) {
    let sysctl = |name: &str| command_line("sysctl", &["-n", name]);
    out.insert(
        "cpu_model".into(),
        json!(sysctl("machdep.cpu.brand_string")),
    );
    out.insert(
        "cpu_physical".into(),
        json!(sysctl("hw.physicalcpu").and_then(|n| n.parse::<u64>().ok())),
    );
    out.insert(
        "cpu_logical".into(),
        json!(sysctl("hw.logicalcpu").and_then(|n| n.parse::<u64>().ok())),
    );
    out.insert(
        "memory_total_bytes".into(),
        json!(sysctl("hw.memsize").and_then(|n| n.parse::<u64>().ok())),
    );
}

#[cfg(target_os = "linux")]
fn platform_machine(out: &mut Map<String, Value>) {
    let cpuinfo = std::fs::read_to_string("/proc/cpuinfo").unwrap_or_default();
    let model = cpuinfo
        .lines()
        .find_map(|line| line.strip_prefix("model name"))
        .and_then(|rest| rest.split_once(':'))
        .map(|(_, model)| model.trim().to_string());
    out.insert("cpu_model".into(), json!(model));
    let meminfo = std::fs::read_to_string("/proc/meminfo").unwrap_or_default();
    let kib = |field: &str| {
        meminfo
            .lines()
            .find_map(|line| line.strip_prefix(field))
            .and_then(|rest| rest.split_whitespace().next())
            .and_then(|n| n.parse::<u64>().ok())
            .map(|n| n * 1024)
    };
    out.insert("memory_total_bytes".into(), json!(kib("MemTotal:")));
    out.insert("memory_available_bytes".into(), json!(kib("MemAvailable:")));
    let read = |path: &str| {
        std::fs::read_to_string(path)
            .ok()
            .map(|s| s.trim().to_string())
    };
    out.insert(
        "cgroup_memory_max".into(),
        json!(read("/sys/fs/cgroup/memory.max")),
    );
    out.insert(
        "cgroup_cpu_max".into(),
        json!(read("/sys/fs/cgroup/cpu.max")),
    );
}

#[cfg(windows)]
fn platform_machine(out: &mut Map<String, Value>) {
    #[repr(C)]
    struct MemoryStatus {
        length: u32,
        load: u32,
        total_phys: u64,
        avail_phys: u64,
        total_page_file: u64,
        avail_page_file: u64,
        total_virtual: u64,
        avail_virtual: u64,
        avail_extended_virtual: u64,
    }
    extern "system" {
        fn GlobalMemoryStatusEx(buffer: *mut MemoryStatus) -> i32;
    }
    out.insert(
        "cpu_model".into(),
        json!(std::env::var("PROCESSOR_IDENTIFIER").ok()),
    );
    // SAFETY: a zeroed MEMORYSTATUSEX with its length set, as the API requires.
    let mut status: MemoryStatus = unsafe { std::mem::zeroed() };
    status.length = std::mem::size_of::<MemoryStatus>() as u32;
    if unsafe { GlobalMemoryStatusEx(&mut status) } != 0 {
        out.insert("memory_total_bytes".into(), json!(status.total_phys));
        out.insert("memory_available_bytes".into(), json!(status.avail_phys));
        out.insert("commit_limit_bytes".into(), json!(status.total_page_file));
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
fn platform_machine(_out: &mut Map<String, Value>) {}

fn knobs() -> Value {
    let mut knobs: Vec<(String, String)> = std::env::vars()
        .filter(|(name, _)| KNOB_PREFIXES.iter().any(|p| name.starts_with(p)))
        .filter(|(name, _)| {
            !["TOKEN", "SECRET", "PASSWORD"]
                .iter()
                .any(|s| name.contains(s))
        })
        .collect();
    knobs.sort();
    Value::Object(knobs.into_iter().map(|(k, v)| (k, json!(v))).collect())
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// How much of a file [`file_identity`] reads.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Hashing {
    /// Size, mtime and the 100-byte SQLite header only: safe before cold measurements.
    Metadata,
    /// Also a SHA-256 over the size and both 1 MiB ends; the whole file under
    /// `OTZARIA_PERF_HASH_FULL`.
    Edges,
    Full,
}

/// Size, mtime, SQLite header fields and the hashes `hashing` asks for.
pub(crate) fn file_identity(path: &Path, hashing: Hashing) -> Value {
    let Ok(metadata) = std::fs::metadata(path) else {
        return json!({"path": path, "missing": true});
    };
    let modified = metadata
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs());
    let mut value = json!({
        "path": path,
        "bytes": metadata.len(),
        "modified_unix": modified,
    });
    let object = value.as_object_mut().expect("object");
    if hashing != Hashing::Metadata {
        object.insert(
            "edges_sha256".into(),
            json!(edges_sha256(path, metadata.len()).ok()),
        );
    }
    if hashing == Hashing::Full
        || std::env::var_os("OTZARIA_PERF_HASH_FULL").is_some() && hashing == Hashing::Edges
    {
        object.insert("sha256".into(), json!(full_sha256(path).ok()));
    }
    if let Some(header) = sqlite_header(path) {
        object.insert("sqlite".into(), header);
    }
    value
}

fn edges_sha256(path: &Path, len: u64) -> std::io::Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    hasher.update(len.to_le_bytes());
    let mut buffer = vec![0; EDGE_BYTES.min(len) as usize];
    file.read_exact(&mut buffer)?;
    hasher.update(&buffer);
    if len > EDGE_BYTES {
        let tail = EDGE_BYTES.min(len - EDGE_BYTES);
        file.seek(SeekFrom::End(-(tail as i64)))?;
        buffer.resize(tail as usize, 0);
        file.read_exact(&mut buffer)?;
        hasher.update(&buffer);
    }
    Ok(hex(&hasher.finalize()))
}

fn full_sha256(path: &Path) -> std::io::Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0; 1 << 20];
    loop {
        let n = file.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        hasher.update(&buffer[..n]);
    }
    Ok(hex(&hasher.finalize()))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The SQLite header read as bytes: no connection, so nothing can write beside the file.
fn sqlite_header(path: &Path) -> Option<Value> {
    let mut header = [0u8; 100];
    File::open(path).ok()?.read_exact(&mut header).ok()?;
    if &header[..16] != b"SQLite format 3\0" {
        return None;
    }
    let be32 = |at: usize| u32::from_be_bytes(header[at..at + 4].try_into().expect("4 bytes"));
    let page_size = match u16::from_be_bytes([header[16], header[17]]) {
        1 => 65_536,
        n => u32::from(n),
    };
    Some(json!({
        "page_size": page_size,
        "page_count": be32(28),
        "file_change_counter": be32(24),
        "schema_cookie": be32(40),
        "user_version": be32(60),
        "application_id": be32(68),
        "wal": header[18] == 2,
    }))
}

/// The committed state of a Tantivy index, read from its files: segments and deletes from
/// `meta.json`, the engine's schema metadata, and the bytes on disk.
pub(crate) fn index_identity(index: &Path) -> Value {
    let meta_path = index.join("meta.json");
    let meta: Option<Value> = std::fs::read(&meta_path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok());
    let segments: Vec<Value> = meta
        .as_ref()
        .and_then(|m| m["segments"].as_array())
        .map(|segments| {
            segments
                .iter()
                .map(|s| {
                    json!({
                        "id": s["segment_id"],
                        "max_doc": s["max_doc"],
                        "deleted": s["deletes"]["num_deleted_docs"].as_u64().unwrap_or(0),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let max_docs: u64 = segments.iter().filter_map(|s| s["max_doc"].as_u64()).sum();
    let deleted: u64 = segments.iter().filter_map(|s| s["deleted"].as_u64()).sum();
    let bytes: u64 = std::fs::read_dir(index)
        .map(|entries| {
            entries
                .flatten()
                .filter_map(|e| e.metadata().ok())
                .filter(|m| m.is_file())
                .map(|m| m.len())
                .sum()
        })
        .unwrap_or(0);
    let engine_meta: Option<Value> = std::fs::read(index.join("otzaria_index_meta.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok());
    json!({
        "path": index,
        "meta_sha256": std::fs::read(&meta_path).ok().map(|b| hex(&Sha256::digest(b))),
        "opstamp": meta.as_ref().map(|m| m["opstamp"].clone()),
        "engine_metadata": engine_meta,
        "segment_count": segments.len(),
        "max_docs": max_docs,
        "deleted_docs": deleted,
        "live_docs": max_docs - deleted.min(max_docs),
        "deletion_ratio": if max_docs == 0 { 0.0 } else { deleted as f64 / max_docs as f64 },
        "bytes": bytes,
        "segments": segments,
    })
}

/// A vector set's identity: its `CURRENT` generation and the model identity's hash.
pub(crate) fn vectors_identity(vectors: &Path, model_identity: Option<&Path>) -> Value {
    json!({
        "path": vectors,
        "current": std::fs::read_to_string(vectors.join("CURRENT")).ok().map(|s| s.trim().to_string()),
        "model_identity": model_identity.map(|path| file_identity(path, Hashing::Full)),
    })
}

/// Descriptive nearest-rank percentiles with the Windows harness's sample floors: p95 needs
/// 20 samples and p99 100, else they are `null`.
pub(crate) fn quantiles(samples: &[f64]) -> Value {
    let mut sorted: Vec<f64> = samples.iter().copied().filter(|v| v.is_finite()).collect();
    sorted.sort_by(f64::total_cmp);
    let n = sorted.len();
    let rank = |p: f64, minimum: usize| {
        (n >= minimum.max(1)).then(|| sorted[((n as f64 * p).ceil() as usize).clamp(1, n) - 1])
    };
    json!({
        "n": n,
        "min": sorted.first(),
        "p50": rank(0.5, 1),
        "p95": rank(0.95, 20),
        "p99": rank(0.99, 100),
        "max": sorted.last(),
        "mean": (n > 0).then(|| sorted.iter().sum::<f64>() / n as f64),
        "quantile_method": "nearest_rank_descriptive",
        "p95_min_samples": 20,
        "p99_min_samples": 100,
    })
}

/// CPU time, peak resident memory and page faults of this whole process; `None` where the
/// platform does not report one (never a zero standing in for "unknown").
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct ProcessUsage {
    pub cpu_seconds: Option<f64>,
    pub peak_rss_bytes: Option<u64>,
    pub page_faults: Option<u64>,
}

impl ProcessUsage {
    pub(crate) fn to_json(self) -> Value {
        json!({
            "cpu_seconds": self.cpu_seconds,
            "peak_rss_bytes": self.peak_rss_bytes,
            "page_faults": self.page_faults,
        })
    }

    /// CPU seconds spent since `earlier`.
    pub(crate) fn cpu_since(self, earlier: ProcessUsage) -> Option<f64> {
        Some(self.cpu_seconds? - earlier.cpu_seconds?)
    }
}

#[cfg(all(unix, target_pointer_width = "64"))]
pub(crate) fn process_usage() -> ProcessUsage {
    #[cfg(target_os = "macos")]
    type Micros = i32;
    #[cfg(not(target_os = "macos"))]
    type Micros = i64;
    #[repr(C)]
    struct Timeval {
        seconds: i64,
        micros: Micros,
    }
    #[repr(C)]
    struct Rusage {
        user: Timeval,
        system: Timeval,
        max_rss: i64,
        ixrss: i64,
        idrss: i64,
        isrss: i64,
        minor_faults: i64,
        major_faults: i64,
        rest: [i64; 8],
    }
    extern "C" {
        fn getrusage(who: i32, usage: *mut Rusage) -> i32;
    }
    // SAFETY: `Rusage` matches `struct rusage` on 64-bit Linux and macOS; 0 is RUSAGE_SELF.
    let mut usage: Rusage = unsafe { std::mem::zeroed() };
    if unsafe { getrusage(0, &mut usage) } != 0 {
        return ProcessUsage::default();
    }
    let seconds = |t: &Timeval| t.seconds as f64 + t.micros as f64 / 1e6;
    // Linux reports kibibytes, macOS bytes.
    let rss_unit = if cfg!(target_os = "macos") { 1 } else { 1024 };
    ProcessUsage {
        cpu_seconds: Some(seconds(&usage.user) + seconds(&usage.system)),
        peak_rss_bytes: Some(usage.max_rss as u64 * rss_unit),
        page_faults: Some((usage.minor_faults + usage.major_faults) as u64),
    }
}

#[cfg(windows)]
pub(crate) fn process_usage() -> ProcessUsage {
    #[repr(C)]
    #[derive(Default)]
    struct FileTime {
        low: u32,
        high: u32,
    }
    #[repr(C)]
    #[derive(Default)]
    struct Counters {
        cb: u32,
        page_fault_count: u32,
        peak_working_set: usize,
        working_set: usize,
        quota_peak_paged_pool: usize,
        quota_paged_pool: usize,
        quota_peak_non_paged_pool: usize,
        quota_non_paged_pool: usize,
        pagefile_usage: usize,
        peak_pagefile_usage: usize,
    }
    extern "system" {
        fn GetCurrentProcess() -> isize;
        fn GetProcessTimes(
            process: isize,
            creation: *mut FileTime,
            exit: *mut FileTime,
            kernel: *mut FileTime,
            user: *mut FileTime,
        ) -> i32;
        fn K32GetProcessMemoryInfo(process: isize, counters: *mut Counters, cb: u32) -> i32;
    }
    let ticks = |t: &FileTime| ((u64::from(t.high) << 32) | u64::from(t.low)) as f64 / 1e7;
    let (mut creation, mut exit, mut kernel, mut user) = Default::default();
    let mut counters = Counters {
        cb: std::mem::size_of::<Counters>() as u32,
        ..Default::default()
    };
    // SAFETY: the pseudo-handle of this process and out-pointers of the documented types.
    let (timed, counted) = unsafe {
        let process = GetCurrentProcess();
        (
            GetProcessTimes(process, &mut creation, &mut exit, &mut kernel, &mut user) != 0,
            K32GetProcessMemoryInfo(process, &mut counters, counters.cb) != 0,
        )
    };
    ProcessUsage {
        cpu_seconds: timed.then(|| ticks(&kernel) + ticks(&user)),
        peak_rss_bytes: counted.then_some(counters.peak_working_set as u64),
        page_faults: counted.then_some(u64::from(counters.page_fault_count)),
    }
}

#[cfg(not(any(all(unix, target_pointer_width = "64"), windows)))]
pub(crate) fn process_usage() -> ProcessUsage {
    ProcessUsage::default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quantiles_withhold_tails_without_enough_samples() {
        let few: Vec<f64> = (1..=19).map(f64::from).collect();
        let q = quantiles(&few);
        assert_eq!(q["n"], 19);
        assert_eq!(q["p50"], 10.0);
        assert!(q["p95"].is_null() && q["p99"].is_null());
        let some: Vec<f64> = (1..=20).map(f64::from).collect();
        assert_eq!(quantiles(&some)["p95"], 19.0);
        assert!(quantiles(&some)["p99"].is_null());
        let many: Vec<f64> = (1..=100).map(f64::from).collect();
        assert_eq!(quantiles(&many)["p99"], 99.0);
        assert!(quantiles(&[])["p50"].is_null());
    }

    #[test]
    fn manifest_names_build_machine_and_index() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("meta.json"),
            r#"{"segments":[{"segment_id":"a","max_doc":10,"deletes":{"num_deleted_docs":4}},
                {"segment_id":"b","max_doc":6,"deletes":null}],"opstamp":7}"#,
        )
        .unwrap();
        let db = dir.path().join("x.db");
        let mut header = b"SQLite format 3\0".to_vec();
        header.extend([0x10, 0x00, 1, 1]);
        header.resize(100, 0);
        header[60..64].copy_from_slice(&41u32.to_be_bytes());
        std::fs::write(&db, &header).unwrap();
        let record = manifest(
            "unit",
            index_identity(dir.path()),
            json!({"library_db": file_identity(&db, Hashing::Full), "bare": file_identity(&db, Hashing::Metadata)}),
            json!({}),
            json!([{"limit": 100}]),
        );
        assert_eq!(record["kind"], "manifest");
        assert_eq!(
            record["build"]["package_version"],
            env!("CARGO_PKG_VERSION")
        );
        assert_eq!(record["build"]["debug_assertions"], cfg!(debug_assertions));
        assert_eq!(
            record["build"]["features"]
                .as_array()
                .unwrap()
                .iter()
                .any(|f| f == "sqlite-bundled"),
            cfg!(feature = "sqlite-bundled")
        );
        assert!(record["build"]["binary"]["edges_sha256"].is_string());
        assert!(record["machine"]["cpu_available"].as_u64().unwrap() >= 1);
        let index = &record["index"];
        assert_eq!(index["segment_count"], 2);
        assert_eq!(index["live_docs"], 12);
        assert_eq!(index["deletion_ratio"], 0.25);
        assert_eq!(index["opstamp"], 7);
        let sqlite = &record["sources"]["library_db"]["sqlite"];
        assert_eq!(sqlite["page_size"], 4096);
        assert_eq!(sqlite["user_version"], 41);
        assert_eq!(record["sources"]["library_db"]["bytes"], 100);
        assert!(record["sources"]["library_db"]["sha256"].is_string());
        let bare = &record["sources"]["bare"];
        assert!(bare.get("edges_sha256").is_none() && bare.get("sha256").is_none());
        assert_eq!(bare["sqlite"]["user_version"], 41);
    }

    #[test]
    fn process_usage_is_reported_or_explicitly_unknown() {
        let before = process_usage();
        let mut x = 0u64;
        for i in 0..2_000_000u64 {
            x = x.wrapping_mul(31).wrapping_add(i);
        }
        std::hint::black_box(x);
        let after = process_usage();
        if cfg!(any(all(unix, target_pointer_width = "64"), windows)) {
            assert!(after.cpu_since(before).unwrap() >= 0.0);
            assert!(after.peak_rss_bytes.unwrap() > 1 << 20);
        } else {
            assert_eq!(after, ProcessUsage::default());
        }
    }
}
