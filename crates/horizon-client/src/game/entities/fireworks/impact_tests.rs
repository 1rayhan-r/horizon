//! Real rocket tick coverage for impact payloads and canceled explosions.
use super::*;
use crate::game::native_projectiles::impact_probe::{Action, point, with_probe};
use horizon_client::mobs::Mob;

fn launch(game: &mut Game<'_>, lifetime: i32) {
    let mut r = Rocket::remote(71, Vec3::new(0.5, 64.5, 0.5), Vec3::new(4.0, 0.0, 0.0));
    r.angled = true;
    r.owner = Some(Who::Player);
    r.left_owner = true;
    r.lifetime = lifetime;
    r.explosions.push(FireworkExplosion::default());
    game.rockets.push(r);
}

#[test]
#[ignore = "daily"]
fn rocket_hits_report_geometry_and_cancellation_skips_the_explosion() {
    for entity in [false, true] {
        for action in [Action::Allow, Action::Cancel] {
            with_probe(action, true, |game, observed| {
                if entity {
                    let kind = game.res.mob_types().get("minecraft:pig").unwrap().clone();
                    game.mobs
                        .push(Mob::new(72, kind, Vec3::new(3.0, 64.0, 0.5), 0.0));
                } else {
                    let stone = game
                        .pack
                        .assets
                        .registry
                        .default_state("minecraft:stone")
                        .unwrap();
                    game.world.set(2, 64, 0, stone).unwrap();
                }
                launch(game, 100);
                game.tick_rockets();
                let hits = observed.hits.lock().unwrap();
                assert_eq!(hits.len(), 1);
                let hit = &hits[0];
                assert_eq!(hit.projectile, 71);
                assert_eq!(hit.kind, "minecraft:firework_rocket");
                assert_eq!(hit.owner, 7);
                assert_eq!(hit.dimension, "minecraft:overworld");
                if entity {
                    assert_eq!(hit.entity, Some(72));
                    assert_eq!(hit.entity_kind, "minecraft:pig");
                    point(hit.at, [2.55, 64.5, 0.5]);
                } else {
                    assert_eq!(hit.entity, None);
                    assert_eq!(hit.block, [2, 64, 0]);
                    assert_eq!(hit.face, [-1, 0, 0]);
                    point(hit.at, [2.0, 64.5, 0.5]);
                }
                if matches!(action, Action::Cancel) {
                    assert_eq!(game.rockets.len(), 1);
                    assert!(game.entity(71).is_some());
                    assert_eq!(game.rockets[0].life, 1);
                    if entity {
                        assert_eq!(game.mobs[0].health, 10.0);
                    }
                } else {
                    assert!(game.rockets.is_empty());
                    if entity {
                        assert!(game.mobs[0].health < 10.0);
                    }
                }
            });
        }
    }
}

/// `Projectile.canHitEntity` / `checkLeftOwner` over the owner's root-vehicle
/// tree: a rocket fired by a rider (owner pig 72 riding vehicle pig 70, with
/// fellow passenger pig 73 on the same vehicle) meets none of the tree until
/// its swept box has cleared every box in it, then hits the owner first.
#[test]
#[ignore = "daily"]
fn a_rider_rocket_misses_the_whole_vehicle_tree_until_it_leaves_it() {
    with_probe(Action::Allow, true, |game, observed| {
        let kind = game.res.mob_types().get("minecraft:pig").unwrap().clone();
        let pig = |id, x, mount| {
            let mut m = Mob::new(id, kind.clone(), Vec3::new(x, 64.0, 0.5), 0.0);
            m.extra.mount = mount;
            m
        };
        game.mobs.push(pig(70, 4.0, None));
        game.mobs.push(pig(72, 2.0, Some(70)));
        game.mobs.push(pig(73, 3.0, Some(70)));
        let mut r = Rocket::remote(71, Vec3::new(0.5, 64.5, 0.5), Vec3::new(2.0, 0.0, 0.0));
        r.angled = true;
        r.owner = Some(Who::Mob(72));
        r.lifetime = 100;
        r.explosions.push(FireworkExplosion::default());
        game.rockets.push(r);
        // Through the owner, the fellow passenger and towards the vehicle:
        // no hit, and still inside the tree.
        game.tick_rockets();
        assert!(observed.hits.lock().unwrap().is_empty());
        assert_eq!(game.rockets.len(), 1);
        assert!(!game.rockets[0].left_owner);
        assert!(game.mobs.iter().all(|m| m.health == 10.0));
        // Past the owner and the fellow passenger, its swept box still
        // reaches the vehicle pig: still not left.
        game.rockets[0].position = Vec3::new(4.8, 64.5, 0.5);
        game.rockets[0].velocity = Vec3::new(2.0, 0.0, 0.0);
        game.tick_rockets();
        assert!(observed.hits.lock().unwrap().is_empty());
        assert!(!game.rockets[0].left_owner);
        // Clear of every box in the tree: left, though nothing was met.
        game.rockets[0].position = Vec3::new(8.0, 64.5, 0.5);
        game.rockets[0].velocity = Vec3::new(2.0, 0.0, 0.0);
        game.tick_rockets();
        assert!(game.rockets[0].left_owner);
        // Back on the same line, the tree can be hit now: the owner first.
        game.rockets[0].position = Vec3::new(0.5, 64.5, 0.5);
        game.rockets[0].velocity = Vec3::new(2.0, 0.0, 0.0);
        game.tick_rockets();
        let hits = observed.hits.lock().unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].entity, Some(72));
        assert!(game.rockets.is_empty());
        assert!(game.mobs[1].health < 10.0);
    });
}

#[test]
#[ignore = "daily"]
fn rockets_skip_misses_deflections_and_a_closed_gate_but_keep_lifetime_expiry() {
    for case in 0..5 {
        let action = if case == 4 {
            Action::Allow
        } else {
            Action::Cancel
        };
        with_probe(action, case != 2, |game, observed| {
            if case == 1 {
                let kind = game
                    .res
                    .mob_types()
                    .get("minecraft:breeze")
                    .unwrap()
                    .clone();
                game.mobs
                    .push(Mob::new(72, kind, Vec3::new(3.0, 64.0, 0.5), 0.0));
            } else if case >= 2 {
                let stone = game
                    .pack
                    .assets
                    .registry
                    .default_state("minecraft:stone")
                    .unwrap();
                game.world.set(2, 64, 0, stone).unwrap();
            }
            launch(game, if case >= 3 { 0 } else { 100 });
            if case == 4 {
                // A plain rocket still reports its block hit, but does not
                // explode on that hit even when it is allowed.
                game.rockets[0].explosions.clear();
                game.rockets[0].lifetime = 100;
            }
            game.tick_rockets();
            assert_eq!(observed.hits.lock().unwrap().len(), usize::from(case >= 3));
            match case {
                1 => {
                    assert_eq!(game.rockets.len(), 1);
                    assert_eq!(game.rockets[0].velocity.x, -2.0);
                }
                2 | 3 => assert!(game.rockets.is_empty()),
                _ => assert_eq!(game.rockets.len(), 1),
            }
        });
    }
}
