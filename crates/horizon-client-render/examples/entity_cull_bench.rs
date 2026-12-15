//! Deterministic CPU entity-cull benchmark: a fixed-seed set of mixed-kind
//! entities (items, orbs, mobs, large mobs at mixed distances) is moved each
//! iteration (the bench-side tick/integration phase) and then culled with the
//! production queries the client runs per entity per frame:
//! `Frustum::intersects` for box entities (`Game::sight`) and
//! `JoinedFrusta::intersects_sphere` for orbs (`orb_in_view`).
//!
//! The visible set and the integrated state are folded into FNV-1a hashes;
//! the whole workload runs twice from the same seed and the hashes must
//! match, so a base/branch comparison can use them as its oracle.
//! No game resources, GPU or display are needed.
//!
//! ```sh
//! cargo run --release -p horizon-client-render --example entity_cull_bench -- --json
//! cargo run --release -p horizon-client-render --example entity_cull_bench -- --small --json  # callgrind-sized
//! ```
use glam::Vec3;
use horizon_client_render::gfx::{Frustum, JoinedFrusta};
use std::time::Instant;

const DEFAULT_SEED: u64 = 0x5eed_c171_1e5a_0001;

struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        // xorshift64*
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    /// Uniform in `[lo, hi)`.
    fn f32_range(&mut self, lo: f32, hi: f32) -> f32 {
        let unit = (self.next_u64() >> 40) as f32 / (1u64 << 24) as f32;
        lo + unit * (hi - lo)
    }
}

#[derive(Clone, Copy)]
struct Entity {
    /// 0 item, 1 orb, 2 mob, 3 large mob.
    kind: u32,
    base: Vec3,
    vel: Vec3,
    half: Vec3,
    radius: f32,
}

fn build_entities(seed: u64, count: usize) -> Vec<Entity> {
    let mut rng = Rng(seed);
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let kind = (i % 4) as u32;
        // Mixed distances: a near cluster, a mid ring and a far shell, so
        // most entities are frustum-culled and the rest pass every plane.
        let (lo, hi) = match i % 3 {
            0 => (-40.0, 40.0),
            1 => (-200.0, 200.0),
            _ => (-420.0, 420.0),
        };
        let base = Vec3::new(
            rng.f32_range(lo, hi),
            rng.f32_range(-160.0, 160.0),
            rng.f32_range(lo, hi),
        );
        let vel = Vec3::new(
            rng.f32_range(-0.4, 0.4),
            rng.f32_range(-0.05, 0.1),
            rng.f32_range(-0.4, 0.4),
        );
        let (half, radius) = match kind {
            0 => (Vec3::splat(0.125), 0.25),
            1 => (Vec3::splat(0.3), 0.3),
            2 => (Vec3::new(0.4, 1.0, 0.4), 1.1),
            _ => (Vec3::new(2.0, 2.0, 2.0), 3.5),
        };
        out.push(Entity {
            kind,
            base,
            vel,
            half,
            radius,
        });
    }
    out
}

fn fold(hash: &mut u64, value: u64) {
    *hash ^= value;
    *hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
}

/// One full workload pass. Returns (visible count, visible-set hash,
/// state hash, update ns, cull ns).
fn workload(
    entities: &[Entity],
    frustum: &Frustum,
    joined: &JoinedFrusta,
    iters: usize,
) -> (usize, u64, u64, u128, u128) {
    let mut state_hash = 0xcbf2_9ce4_8422_2325u64;
    let mut update_ns: u128 = 0;
    let mut cull_ns: u128 = 0;
    let mut visible_count = 0usize;
    let mut visible_hash = 0xcbf2_9ce4_8422_2325u64;
    // Bench-side integrated positions (the tick phase's state).
    let mut pos: Vec<Vec3> = entities.iter().map(|e| e.base).collect();
    for iter in 0..iters {
        let t = iter as f32 * 0.05;
        let start = Instant::now();
        for (p, e) in pos.iter_mut().zip(entities.iter()) {
            *p = e.base + e.vel * t;
            fold(
                &mut state_hash,
                p.x.to_bits() as u64
                    ^ ((p.y.to_bits() as u64) << 21)
                    ^ ((p.z.to_bits() as u64) << 42),
            );
        }
        update_ns += start.elapsed().as_nanos();
        let start = Instant::now();
        for (i, (p, e)) in pos.iter().zip(entities.iter()).enumerate() {
            let visible = if e.kind == 1 {
                joined.intersects_sphere(*p, e.radius)
            } else {
                frustum.intersects(*p - e.half, *p + e.half)
            };
            if visible {
                visible_count += 1;
                fold(&mut visible_hash, i as u64 + 1);
            }
        }
        cull_ns += start.elapsed().as_nanos();
    }
    (
        visible_count,
        visible_hash,
        state_hash,
        update_ns,
        cull_ns,
    )
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let json = args.iter().any(|a| a == "--json");
    let small = args.iter().any(|a| a == "--small");
    let arg = |name: &str| -> Option<String> {
        args.windows(2)
            .find(|w| w[0] == name)
            .map(|w| w[1].clone())
    };
    let seed: u64 = arg("--seed").and_then(|v| v.parse().ok()).unwrap_or(DEFAULT_SEED);
    let count: usize = if small { 256 } else { 8192 };
    let count: usize = arg("--count").and_then(|v| v.parse().ok()).unwrap_or(count);
    let iters: usize = if small { 20 } else { 200 };
    let iters: usize = arg("--iters").and_then(|v| v.parse().ok()).unwrap_or(iters);

    // A 512-block cull volume around the camera at the origin; plane order
    // and per-plane credit are the production `Frustum`'s own.
    let frustum = Frustum::boxed(Vec3::splat(-256.0), Vec3::splat(256.0));
    let joined = JoinedFrusta::from(frustum);

    let entities = build_entities(seed, count);
    let (visible, vhash, shash, update_ns, cull_ns) =
        workload(&entities, &frustum, &joined, iters);
    // Repeat from the same seed: hashes must be identical across repeats.
    let again = build_entities(seed, count);
    let (visible2, vhash2, shash2, _, _) = workload(&again, &frustum, &joined, iters);
    let identical = visible == visible2 && vhash == vhash2 && shash == shash2;
    assert!(identical, "hash mismatch across repeats");

    let total_ns = update_ns + cull_ns;
    if json {
        println!(
            "{{\"seed\":{seed},\"count\":{count},\"iters\":{iters},\"small\":{small},\
\"update_ns\":{update_ns},\"cull_ns\":{cull_ns},\"total_ns\":{total_ns},\
\"visible_per_iter\":{},\"visible_hash\":\"{vhash:#018x}\",\"state_hash\":\"{shash:#018x}\",\
\"hash_identical\":{identical}}}",
            visible / iters.max(1)
        );
    } else {
        println!("entity_cull_bench seed={seed:#x} count={count} iters={iters} small={small}");
        println!("  update: {update_ns} ns total");
        println!("  cull:   {cull_ns} ns total");
        println!("  total:  {total_ns} ns");
        println!(
            "  visible/iter={} visible_hash={vhash:#018x} state_hash={shash:#018x} identical={identical}",
            visible / iters.max(1)
        );
    }
}
