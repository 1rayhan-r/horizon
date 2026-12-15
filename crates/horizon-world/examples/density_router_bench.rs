//! Density-router sampling cost: the noise stage's two production shapes
//! (whole-chunk `sample_terrain` over a [16, height, 16] volume, and the
//! interpolated cell lattice) plus pointwise climate-field sampling, for a
//! vanilla dimension's real router compiled from the prepared resources
//! (`worldgen/noises.json`, `densities.json`, `settings.json` — the same
//! files `GeneratorData::load` reads).
//!
//! ```
//! cargo run --release -p horizon-world --example density_router_bench -- <resources> --json --repeats 7
//! cargo run --release -p horizon-world --example density_router_bench -- <resources> --small  # callgrind-sized
//! ```
//!
//! Setup (registry decode + sampler compilation per seed) is outside the
//! timed regions. Sample values are hashed (FNV-1a over f32 bits) in
//! deterministic order; the hash is printed in both modes and the process
//! exits non-zero if any repeat's hash differs.
use horizon_core::{density::SamplerContext, noise::DensityVolume};
use horizon_world::worldgen::{
    density::DensityRegistry,
    router::{NoiseRouter, RouterField, RouterSamplers},
};
use serde_json::{Value, json};
use std::{collections::BTreeMap, fs, path::PathBuf, time::Instant};

#[path = "support/bench_support.rs"]
mod bench_support;
use bench_support::stats;

type Error = Box<dyn std::error::Error + Send + Sync>;

fn fnv(hash: &mut u64, value: f32) {
    for byte in value.to_bits().to_le_bytes() {
        *hash ^= u64::from(byte);
        *hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
}

struct Dimension {
    name: &'static str,
    min_y: i32,
    height: i32,
}

fn dimension(name: &str) -> Result<Dimension, Error> {
    let bare = name.strip_prefix("minecraft:").unwrap_or(name);
    match bare {
        "overworld" => Ok(Dimension {
            name: "minecraft:overworld",
            min_y: -64,
            height: 384,
        }),
        "the_nether" | "nether" => Ok(Dimension {
            name: "minecraft:nether",
            min_y: 0,
            height: 128,
        }),
        "the_end" | "end" => Ok(Dimension {
            name: "minecraft:the_end",
            min_y: 0,
            height: 256,
        }),
        _ => Err(format!(
            "unsupported --dimension {name:?} (use overworld, the_nether or the_end: min_y/height come from the dimension type)"
        )
        .into()),
    }
}

/// One compiled router per seed, with a fresh cached sampler context each
/// (the worker-owned context is reused across chunks, replicated here).
struct Seeded {
    samplers: RouterSamplers,
    context: SamplerContext,
}

fn main() -> Result<(), Error> {
    let mut args = std::env::args().skip(1);
    let resources = PathBuf::from(args.next().ok_or(
        "usage: density_router_bench <client resource dir> [--dimension ...] [--json] [--repeats N] [--small]",
    )?);
    let (mut dim_name, mut json, mut small, mut repeats) =
        (String::from("overworld"), false, false, 7usize);
    let mut seed_override: Option<i64> = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--dimension" => dim_name = args.next().ok_or("--dimension D")?,
            "--seed" => seed_override = Some(args.next().ok_or("--seed S")?.parse()?),
            "--json" => json = true,
            "--small" | "--callgrind" => small = true,
            "--repeats" => {
                repeats = args
                    .next()
                    .and_then(|arg| arg.parse().ok())
                    .filter(|&n| n > 0)
                    .expect("--repeats requires a positive integer");
            }
            _ => return Err(format!("unknown argument {arg}").into()),
        }
    }
    if small {
        repeats = 1;
    }
    let dim = dimension(&dim_name)?;
    let worldgen = resources.join("worldgen");
    let noises: BTreeMap<String, String> =
        serde_json::from_str(&fs::read_to_string(worldgen.join("noises.json"))?)?;
    let densities: BTreeMap<String, String> =
        serde_json::from_str(&fs::read_to_string(worldgen.join("densities.json"))?)?;
    let settings: BTreeMap<String, String> =
        serde_json::from_str(&fs::read_to_string(worldgen.join("settings.json"))?)?;
    let setting: Value = serde_json::from_str(
        settings
            .get(dim.name)
            .ok_or_else(|| format!("no noise settings for {}", dim.name))?,
    )?;
    let legacy = setting["legacy_random_source"].as_bool().unwrap_or(false);
    let router_json = setting["noise_router"].to_string();

    let seeds: Vec<i64> = match seed_override {
        Some(seed) => vec![seed],
        None if small => vec![3],
        None => vec![3, 0x0123_4567_89ab_cdef, -987_654_321],
    };
    let chunks: [(i32, i32); 3] = [(0, 0), (7, -13), (-40, 25)];
    let chunk_count = if small { 1 } else { chunks.len() };
    let chunks = &chunks[..chunk_count];

    let setup = Instant::now();
    let mut seeded: Vec<Seeded> = Vec::new();
    for &seed in &seeds {
        let mut definitions = DensityRegistry::from_json(&noises, &densities)?;
        let router = NoiseRouter::from_json(&router_json, &mut definitions)?;
        let mut compiler = horizon_core::density::graph::DensityCompiler::new_seeded(
            definitions.into_graph(),
            seed,
            legacy,
        );
        let samplers = router.compile(&mut compiler)?;
        seeded.push(Seeded {
            samplers,
            context: SamplerContext::cached(),
        });
    }
    eprintln!(
        "compiled {} seed(s) for {} in {:.2?}",
        seeds.len(),
        dim.name,
        setup.elapsed()
    );

    // Phase A: production noise-fill shape. Fresh context per repeat pass so
    // caches do not leak timing between repeats (the worker reuses one
    // context across chunks, so within a pass it is shared, as here).
    let run_terrain = |seeded: &mut [Seeded], collect: bool| -> Result<u64, Error> {
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        let mut buf = vec![0.0f32; (16 * dim.height * 16) as usize];
        for entry in seeded.iter_mut() {
            entry.context = SamplerContext::cached();
            let final_density = entry.samplers.get(RouterField::FinalDensity);
            for &(cx, cz) in chunks {
                let volume = DensityVolume::new(
                    [16, dim.height, 16],
                    [cx.wrapping_shl(4), dim.min_y, cz.wrapping_shl(4)],
                    [1; 3],
                )?;
                entry
                    .context
                    .sample_terrain(&**final_density, &mut buf, volume, i32::MIN)?;
                if collect {
                    for &value in &buf {
                        fnv(&mut hash, value);
                    }
                }
            }
        }
        Ok(hash)
    };
    // Phase B: interpolated cell lattice (the [5, h/8+1, 5] volume a
    // cell-based fill samples final_density over).
    let run_cells = |seeded: &mut [Seeded], collect: bool| -> Result<u64, Error> {
        let ny = dim.height / 8 + 1;
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        let mut buf = vec![0.0f32; (5 * ny * 5) as usize];
        for entry in seeded.iter_mut() {
            entry.context = SamplerContext::cached();
            let final_density = entry.samplers.get(RouterField::FinalDensity);
            for &(cx, cz) in chunks {
                let volume = DensityVolume::new(
                    [5, ny, 5],
                    [cx.wrapping_shl(4), dim.min_y, cz.wrapping_shl(4)],
                    [4, 8, 4],
                )?;
                final_density.sample_volume(&mut entry.context, &mut buf, volume)?;
                if collect {
                    for &value in &buf {
                        fnv(&mut hash, value);
                    }
                }
            }
        }
        Ok(hash)
    };
    // Phase C: pointwise sampling of the six climate fields plus
    // chunk_surface_level over a chunk's quart lattice (the biome stage's
    // per-quart work, without biome lookup).
    let climate_fields = [
        RouterField::Temperature,
        RouterField::Vegetation,
        RouterField::Continents,
        RouterField::Erosion,
        RouterField::Depth,
        RouterField::Ridges,
        RouterField::ChunkSurfaceLevel,
    ];
    let run_climate = |seeded: &mut [Seeded], collect: bool| -> Result<u64, Error> {
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        for entry in seeded.iter_mut() {
            entry.context = SamplerContext::cached();
            for &(cx, cz) in chunks {
                for qz in 0..4 {
                    for qx in 0..4 {
                        for qy in (dim.min_y >> 2)..((dim.min_y + dim.height) >> 2) {
                            let pos = [
                                cx.wrapping_shl(4).wrapping_add(qx * 4),
                                qy.wrapping_mul(4),
                                cz.wrapping_shl(4).wrapping_add(qz * 4),
                            ];
                            for field in climate_fields {
                                let value = entry
                                    .samplers
                                    .get(field)
                                    .sample_value(&mut entry.context, pos)?;
                                if collect {
                                    fnv(&mut hash, value);
                                }
                            }
                        }
                    }
                }
            }
        }
        Ok(hash)
    };
    let quart_points = 4 * 4 * ((dim.height >> 2) as usize) * climate_fields.len();

    let phases: [(
        &str,
        &dyn Fn(&mut [Seeded], bool) -> Result<u64, Error>,
        f64,
    ); 3] = [
        ("final_density_terrain_volume", &run_terrain, 1.0),
        ("final_density_cell_volume", &run_cells, 1.0),
        ("climate_quart_points", &run_climate, quart_points as f64),
    ];
    let chunks_per_pass = (seeds.len() * chunks.len()) as f64;
    let mut rows: Vec<Value> = Vec::new();
    for (name, run, units_per_chunk) in phases {
        // Untimed verification: two hashed passes must agree; timed repeats
        // then skip hashing so it cannot dilute the measured cost.
        let hash = run(&mut seeded, true)?;
        let again = run(&mut seeded, true)?;
        if again != hash {
            eprintln!(
                "density_router_bench: hash differs across repeats for {name}: {hash:016x} != {again:016x}"
            );
            std::process::exit(1);
        }
        let mut samples = Vec::with_capacity(repeats);
        for _ in 0..repeats {
            let start = Instant::now();
            run(&mut seeded, false)?;
            samples.push(start.elapsed().as_secs_f64() * 1e9 / (chunks_per_pass * units_per_chunk));
        }
        let hashes = [hash];
        rows.push(json!({
            "phase": name,
            "ns_per_unit": stats(&samples),
            "unit": if name == "climate_quart_points" { "ns/sample" } else { "ns/chunk" },
            "hash": format!("{:016x}", hashes[0]),
        }));
    }
    if json {
        println!(
            "{}",
            json!({
                "benchmark": "density_router",
                "dimension": dim.name,
                "min_y": dim.min_y,
                "height": dim.height,
                "legacy_random_source": legacy,
                "seeds": seeds,
                "chunks": chunks,
                "small": small,
                "phases": rows,
            })
        );
    } else {
        println!("Density router ({}, {repeats} repeats)", dim.name);
        for row in &rows {
            let stats = &row["ns_per_unit"];
            println!(
                "{:>28}: median {:.1} {} (MAD {:.1}), hash {}",
                row["phase"].as_str().unwrap(),
                stats["median"].as_f64().unwrap(),
                row["unit"].as_str().unwrap(),
                stats["mad"].as_f64().unwrap(),
                row["hash"].as_str().unwrap(),
            );
        }
    }
    Ok(())
}
