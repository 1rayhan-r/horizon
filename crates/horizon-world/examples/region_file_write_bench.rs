//! Deterministic bench for the real autosave write path:
//! `RegionFile::open_writable` + `RegionFile::write` per chunk, `sync` per
//! round — the path a server takes when it saves dirty chunks, unlike
//! `region_write_bench`, which measures the export-only `RegionWriter`.
//!
//! Payloads are pre-generated outside the timed section: deterministic
//! splitmix64 bytes at realistic compressed-chunk sizes (a few KiB to
//! ~90 KiB, always inline, never an oversized `.mcc` stub), so the timed
//! work is the write path itself — sector allocation, the on-disk record
//! framing and padding, the writes, and the per-round syncs.
//!
//! After timing, the file is hashed (the oracle: identical `sha256` across
//! base and branch means byte-identical saves) and every chunk is read
//! back and compared with its input record, outside the timed section.
//!
//! Usage: `region_file_write_bench [--json] [--small] [--chunks N]
//! [--rounds N] [scratch-dir]`. `--small` is the callgrind-sized workload.
//! The bench writes into an exclusively created per-run subdirectory of
//! the scratch dir (or the current dir), never into an existing region,
//! and removes only what that subdirectory holds.
use horizon_core::position::ChunkPos;
use horizon_world::{
    compression::Compression,
    region::{ChunkRecord, RegionFile},
};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    env, fs,
    io::{self, Read},
    path::{Path, PathBuf},
    process,
    time::Instant,
};

fn payload(seed: u64, len: usize) -> Vec<u8> {
    // splitmix64 finalizer, stepped per 8 bytes.
    let mut state = seed ^ 0xd1b5_4a32_d192_ed03;
    let mut bytes = vec![0u8; len];
    for word in bytes.chunks_mut(8) {
        state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        let n = (z ^ (z >> 31)).to_le_bytes();
        word.copy_from_slice(&n[..word.len()]);
    }
    bytes
}

/// Realistic compressed chunk sizes: most terrain chunks land in the
/// 10-50 KiB range once compressed; the spread here also exercises every
/// padding remainder modulo one 4 KiB sector.
fn size_for(i: usize) -> usize {
    const SIZES: [usize; 9] = [
        3_100, 9_800, 17_600, 26_300, 38_900, 47_200, 59_700, 74_100, 91_300,
    ];
    let mut r = (i as u64).wrapping_mul(0x2545_f491_4f6c_dd1d);
    r ^= r >> 33;
    SIZES[(r as usize) % SIZES.len()] + (i * 37) % 4093
}

fn sha256_of_file(path: &Path) -> io::Result<String> {
    let mut file = fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

fn main() -> io::Result<()> {
    let mut chunks: usize = 1024;
    let mut rounds: usize = 6;
    let mut dir: Option<PathBuf> = None;
    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--json" => {}
            "--small" => {
                chunks = 128;
                rounds = 3;
            }
            "--chunks" => {
                chunks = args
                    .next()
                    .and_then(|v| v.parse().ok())
                    .ok_or_else(|| {
                        io::Error::new(io::ErrorKind::InvalidInput, "--chunks needs a number")
                    })?;
            }
            "--rounds" => {
                rounds = args
                    .next()
                    .and_then(|v| v.parse().ok())
                    .ok_or_else(|| {
                        io::Error::new(io::ErrorKind::InvalidInput, "--rounds needs a number")
                    })?;
            }
            other if other.starts_with("--") => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("unknown flag {other}"),
                ));
            }
            other => dir = Some(PathBuf::from(other)),
        }
    }

    // One region file holds 1024 chunk slots (`r.0.0.mca`): a larger count
    // would put positions outside it and fail mid-run, after the fresh
    // run directory below was created.
    if chunks == 0 || chunks > 1024 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "--chunks must be between 1 and 1024",
        ));
    }

    let parent = dir.unwrap_or_else(|| PathBuf::from("."));
    fs::create_dir_all(&parent)?;
    // An exclusively created per-run directory, even inside a supplied
    // scratch parent: an existing `r.0.0.mca` there is never deleted or
    // written into, and the fresh directory keeps the file (and its hash)
    // free of stale sectors. `create_dir` fails rather than reuse a name.
    let mut run_dir = None;
    for attempt in 0..100 {
        let candidate = parent.join(format!(
            ".region_file_write_bench-{}-{attempt}",
            process::id()
        ));
        match fs::create_dir(&candidate) {
            Ok(()) => {
                run_dir = Some(candidate);
                break;
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
    let Some(run_dir) = run_dir else {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "could not create a fresh bench directory",
        ));
    };
    let path = run_dir.join("r.0.0.mca");

    // One record per chunk slot, generated outside the timed section.
    let records: Vec<(ChunkPos, ChunkRecord)> = (0..chunks)
        .map(|i| {
            let pos = ChunkPos::new((i % 32) as i32, (i / 32) as i32);
            (
                pos,
                ChunkRecord {
                    compression: Compression::Zlib,
                    compressed: payload(i as u64 + 1, size_for(i)),
                    timestamp: 1_700_000_000 + i as u32,
                },
            )
        })
        .collect();
    let payload_bytes: usize = records.iter().map(|(_, r)| r.compressed.len()).sum();

    let started = Instant::now();
    let mut region = RegionFile::open_writable(&path, true)?;
    let write_started = Instant::now();
    for _ in 0..rounds {
        for (pos, record) in &records {
            region.write(*pos, record)?;
        }
        region.sync()?;
    }
    let write_elapsed = write_started.elapsed();
    let total_elapsed = started.elapsed();
    drop(region);

    // The oracle: byte-identical file, and every chunk reads back equal
    // to what was written (reloaded state identical to the input).
    let sha256 = sha256_of_file(&path)?;
    let mut reopened = RegionFile::open(&path)?;
    for (pos, record) in &records {
        let back = reopened
            .read(*pos)?
            .ok_or_else(|| io::Error::other("chunk missing after rewrite"))?;
        if back.compression != record.compression
            || back.timestamp != record.timestamp
            || back.compressed != record.compressed
        {
            return Err(io::Error::other("reloaded chunk differs from written record"));
        }
    }
    drop(reopened);
    // Clean up only what this run created, inside its exclusive directory.
    if let Ok(entries) = fs::read_dir(&run_dir) {
        for entry in entries.flatten() {
            let _ = fs::remove_file(entry.path());
        }
    }
    let _ = fs::remove_dir(&run_dir);

    let writes = (chunks * rounds) as u128;
    println!(
        "{}",
        json!({
            "chunks": chunks,
            "rounds": rounds,
            "writes": writes,
            "payload_bytes": payload_bytes,
            "write_ns": write_elapsed.as_nanos(),
            "total_ns": total_elapsed.as_nanos(),
            "ns_per_chunk": write_elapsed.as_nanos() / writes.max(1),
            "sha256": sha256,
        })
    );
    Ok(())
}
