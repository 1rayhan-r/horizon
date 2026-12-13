//! The player's motion for mods (docs/modding/src/how-to/native-mods.md, "A player's motion"): a push for the local player, on a
//! client.
use super::Game;

/// Each component of a push is clamped to this, in blocks a tick.
const PUSH_MAX: f32 = 4.0;
/// Each component of a `move_local_player_by` displacement must stay within `[-64.0, 64.0]`
/// (inclusive), matching `move_gate`'s per-move bound so collision scans remain bounded.
const MOVE_BY_MAX: f64 = 64.0;
/// The velocity after a push: `kick` added, each component clamped; none when one of `kick`'s isn't a number.
fn pushed(velocity: [f64; 3], kick: [f32; 3]) -> Option<[f64; 3]> {
    if !kick.iter().all(|v| v.is_finite()) {
        return None;
    }
    Some(std::array::from_fn(|i| {
        velocity[i] + f64::from(kick[i].clamp(-PUSH_MAX, PUSH_MAX))
    }))
}

/// Validates a direct velocity write: none when any component is non-finite.
fn finite_velocity(velocity: [f64; 3]) -> Option<[f64; 3]> {
    velocity.iter().all(|v| v.is_finite()).then_some(velocity)
}

/// Validates a `move_local_player_by` displacement: every axis must be finite and within
/// `[-MOVE_BY_MAX, MOVE_BY_MAX]` (inclusive).
fn valid_move_delta(delta: [f64; 3]) -> Option<horizon_core::geometry::Vec3> {
    delta
        .iter()
        .all(|v| v.is_finite() && v.abs() <= MOVE_BY_MAX)
        .then_some(horizon_core::geometry::Vec3::new(
            delta[0], delta[1], delta[2],
        ))
}

#[allow(dead_code)]
impl Game<'_> {
    /// For a client mod: a push added to the local player's velocity, in blocks a tick, as an
    /// explosion's knockback is (the window's player moves itself, as vanilla's client does). Each component is
    /// clamped to -4..4; a spectator, or a value that is not a number, is left alone.
    pub(super) fn push_player(&mut self, kick: [f32; 3]) {
        if let Some(p) = self.player.as_mut()
            && !p.spectator
            && let Some([x, y, z]) = pushed([p.velocity.x, p.velocity.y, p.velocity.z], kick)
        {
            p.velocity = horizon_core::geometry::Vec3::new(x, y, z);
            if kick[1] > 0.0 {
                p.ground.on_ground = false;
            }
        }
    }

    /// For a client mod: sets the local player's velocity directly, in blocks a tick, without
    /// sending any network packet (typically called from `player_tick_pre`). Non-finite
    /// values, a spectator, or no local player leave velocity unchanged.
    pub(super) fn set_local_player_velocity(&mut self, velocity: [f64; 3]) {
        if let Some(p) = self.player.as_mut()
            && !p.spectator
            && let Some([x, y, z]) = finite_velocity(velocity)
        {
            p.velocity = horizon_core::geometry::Vec3::new(x, y, z);
        }
    }

    /// For a client mod: sets the local player's on-ground flag directly without sending any
    /// network packet (typically called from `player_tick_pre`). A spectator or no local
    /// player is left alone.
    pub(super) fn set_local_player_on_ground(&mut self, on_ground: bool) {
        if let Some(p) = self.player.as_mut()
            && !p.spectator
        {
            p.ground.on_ground = on_ground;
        }
    }

    /// Whether the local player can move itself right now: shares the player's own movement
    /// predicate (present, alive, not sleeping, not riding).
    pub(super) fn local_player_can_move(&self) -> bool {
        let Some(player) = self.player.as_ref() else {
            return false;
        };
        self.screen != super::Screen::Dead
            && player.health.health() > 0.0
            && self.sleeping.is_none()
            && self.riding.is_none()
    }

    /// For a client mod: moves the local player by `delta` through ordinary collision
    /// resolution (`Entity.move(MoverType.SELF, delta)`), keeping step height, ground,
    /// fall, and velocity effects. Returns the actual displacement made, or `Ok(None)`
    /// when no local player can move or `delta` is non-finite / out of bounds.
    pub(super) fn move_local_player_by(
        &mut self,
        delta: [f64; 3],
    ) -> Result<Option<[f64; 3]>, mod_api::LevelWriteError> {
        let Some(delta) = valid_move_delta(delta) else {
            return Ok(None);
        };
        if !self.local_player_can_move() {
            return Ok(None);
        }
        let entities = self.player_entity_collisions();
        self.with_local_player_section_observer(|game| {
            let Some(player) = game.player.as_mut() else {
                return Ok(None);
            };
            player.client_side = true;
            let moved = horizon_client::motion::MotionWorld {
                entities: &entities,
                player,
                scene: &mut game.world,
                assets: &game.pack.assets,
                collision_binding: game.collision,
                resources: game.motion,
                health: &game.health_resources,
                loop_context: &game.loop_context,
                damage_hooks: &game.damage_hooks,
                tag_items: None,
                block_registries: None,
            }
            .move_local_by(delta);
            match moved {
                Ok(v) => Ok(Some([v.x, v.y, v.z])),
                Err(_) => Err(mod_api::LevelWriteError::Unavailable),
            }
        })
    }
}

#[cfg(test)]
mod motion_tests {
    use super::*;

    #[test]
    fn a_push_adds_to_the_velocity_clamped() {
        assert_eq!(
            pushed([0.1, -0.08, 0.0], [0.8, 0.55, -0.5]),
            Some([0.1 + 0.8f32 as f64, -0.08 + 0.55f32 as f64, -0.5])
        );
        assert_eq!(pushed([0.0; 3], [9.0, -9.0, 0.0]), Some([4.0, -4.0, 0.0]));
        assert_eq!(pushed([1.0; 3], [f32::NAN, 0.0, 0.0]), None);
        assert_eq!(pushed([1.0; 3], [0.0, f32::INFINITY, 0.0]), None);
    }

    #[test]
    fn local_player_velocity_rejects_non_finite_components() {
        assert_eq!(
            finite_velocity([0.25, 0.42, -0.5]),
            Some([0.25, 0.42, -0.5])
        );
        assert_eq!(finite_velocity([f64::NAN, 0.0, 0.0]), None);
        assert_eq!(finite_velocity([0.0, f64::INFINITY, 0.0]), None);
        assert_eq!(finite_velocity([0.0, 0.0, f64::NEG_INFINITY]), None);
    }

    #[test]
    fn local_player_velocity_and_on_ground_update_player_and_ignore_spectator() {
        if std::env::var_os("HORIZON_TEST_RESOURCES").is_none() {
            return;
        }
        let mut resources = None;
        let mut game = crate::game::native_machines::tests::server_game(&mut resources);
        game.player = Some(
            horizon_client::motion::PlayerMotion::new(
                game.motion,
                horizon_core::geometry::Vec3::new(0.0, 64.0, 0.0),
            )
            .unwrap(),
        );

        <dyn mod_api::ClientHost>::set_local_player_velocity(&mut game, [0.3, 0.42, -0.15]);
        <dyn mod_api::ClientHost>::set_local_player_on_ground(&mut game, false);
        let p = game.player.as_ref().unwrap();
        assert_eq!(
            [p.velocity.x, p.velocity.y, p.velocity.z],
            [0.3, 0.42, -0.15]
        );
        assert!(!p.ground.on_ground);

        // Non-finite velocity is ignored without disturbing existing velocity.
        <dyn mod_api::ClientHost>::set_local_player_velocity(&mut game, [f64::NAN, 1.0, 0.0]);
        let p = game.player.as_ref().unwrap();
        assert_eq!(
            [p.velocity.x, p.velocity.y, p.velocity.z],
            [0.3, 0.42, -0.15]
        );

        // Spectators are left alone by both setters.
        game.player.as_mut().unwrap().spectator = true;
        <dyn mod_api::ClientHost>::set_local_player_velocity(&mut game, [1.0, 2.0, 3.0]);
        <dyn mod_api::ClientHost>::set_local_player_on_ground(&mut game, true);
        let p = game.player.as_ref().unwrap();
        assert_eq!(
            [p.velocity.x, p.velocity.y, p.velocity.z],
            [0.3, 0.42, -0.15]
        );
        assert!(!p.ground.on_ground);
    }

    #[test]
    fn move_local_player_delta_checks_finite_inclusive_bounds() {
        assert_eq!(
            valid_move_delta([0.0, 0.0, 0.0]),
            Some(horizon_core::geometry::Vec3::ZERO)
        );
        assert_eq!(
            valid_move_delta([MOVE_BY_MAX, -MOVE_BY_MAX, MOVE_BY_MAX]),
            Some(horizon_core::geometry::Vec3::new(
                MOVE_BY_MAX,
                -MOVE_BY_MAX,
                MOVE_BY_MAX
            ))
        );
        assert_eq!(
            valid_move_delta([-MOVE_BY_MAX, MOVE_BY_MAX, -MOVE_BY_MAX]),
            Some(horizon_core::geometry::Vec3::new(
                -MOVE_BY_MAX,
                MOVE_BY_MAX,
                -MOVE_BY_MAX
            ))
        );
        let over = MOVE_BY_MAX + 1.0e-6;
        for bad in [
            [over, 0.0, 0.0],
            [-over, 0.0, 0.0],
            [0.0, over, 0.0],
            [0.0, -over, 0.0],
            [0.0, 0.0, over],
            [0.0, 0.0, -over],
            [f64::NAN, 0.0, 0.0],
            [0.0, f64::INFINITY, 0.0],
            [0.0, 0.0, f64::NEG_INFINITY],
        ] {
            assert_eq!(valid_move_delta(bad), None, "expected refusal for {bad:?}");
        }
    }

    #[test]
    fn move_local_player_by_handles_wall_step_ground_fall_and_refusals() {
        if std::env::var_os("HORIZON_TEST_RESOURCES").is_none() {
            return;
        }
        let mut resources = None;
        let mut game = crate::game::native_machines::tests::server_game(&mut resources);
        let stone = game
            .pack
            .assets
            .registry
            .default_state("minecraft:stone")
            .unwrap();
        let slab = game
            .pack
            .assets
            .registry
            .default_state("minecraft:stone_slab")
            .unwrap();
        // Flat stone floor at y = 63 across x = 0..12, z = 0..4.
        for x in 0..12 {
            for z in 0..4 {
                game.world.set(x, 63, z, stone).unwrap();
            }
        }
        // Bottom slab at (4, 64, 1) to test step-up (0.5 block <= 0.6 default step height).
        game.world.set(4, 64, 1, slab).unwrap();
        // Solid wall at x = 6, y = 64..66 to test horizontal collision.
        for z in 0..4 {
            game.world.set(6, 64, z, stone).unwrap();
            game.world.set(6, 65, z, stone).unwrap();
        }

        // No player -> Ok(None).
        game.player = None;
        assert_eq!(
            <dyn mod_api::ClientHost>::move_local_player_by(&mut game, [1.0, 0.0, 0.0]),
            Ok(None)
        );

        let mut player = horizon_client::motion::PlayerMotion::new(
            game.motion,
            horizon_core::geometry::Vec3::new(2.5, 64.0, 1.5),
        )
        .unwrap();
        player.ground.on_ground = true;
        player.velocity = horizon_core::geometry::Vec3::new(0.5, 0.0, 0.0);
        game.player = Some(player);

        // Non-finite and out-of-bounds deltas return Ok(None) without moving.
        for bad in [[f64::NAN, 0.0, 0.0], [65.0, 0.0, 0.0], [0.0, -65.0, 0.0]] {
            assert_eq!(
                <dyn mod_api::ClientHost>::move_local_player_by(&mut game, bad),
                Ok(None)
            );
            assert_eq!(game.player.as_ref().unwrap().position.x, 2.5);
        }

        // Dead, sleeping, or riding player returns Ok(None) without moving.
        game.screen = super::super::Screen::Dead;
        assert_eq!(
            <dyn mod_api::ClientHost>::move_local_player_by(&mut game, [1.0, 0.0, 0.0]),
            Ok(None)
        );
        game.screen = super::super::Screen::Playing;
        game.sleeping = Some([2, 64, 1]);
        assert_eq!(
            <dyn mod_api::ClientHost>::move_local_player_by(&mut game, [1.0, 0.0, 0.0]),
            Ok(None)
        );
        game.sleeping = None;
        game.riding = Some(99);
        assert_eq!(
            <dyn mod_api::ClientHost>::move_local_player_by(&mut game, [1.0, 0.0, 0.0]),
            Ok(None)
        );
        game.riding = None;

        // Step up onto the bottom slab at x = 4 (from x = 2.5 to x = 4.5, y: 64.0 -> 64.5).
        let stepped = <dyn mod_api::ClientHost>::move_local_player_by(&mut game, [2.0, 0.0, 0.0])
            .unwrap()
            .expect("step move should succeed");
        assert!((stepped[0] - 2.0).abs() < 1e-6, "stepped={stepped:?}");
        assert!((stepped[1] - 0.5).abs() < 1e-6, "stepped={stepped:?}");
        let p = game.player.as_ref().unwrap();
        assert!((p.position.y - 64.5).abs() < 1e-6);

        // Move into the stone wall at x = 6: player width is 0.6 (half-width 0.3), so x stops at 5.7.
        game.player.as_mut().unwrap().velocity = horizon_core::geometry::Vec3::new(0.4, 0.0, 0.0);
        let hit_wall = <dyn mod_api::ClientHost>::move_local_player_by(&mut game, [3.0, 0.0, 0.0])
            .unwrap()
            .expect("wall move should succeed");
        let p = game.player.as_ref().unwrap();
        assert!((p.position.x - 5.7).abs() < 1e-6, "pos={:?}", p.position);
        assert!((hit_wall[0] - 1.2).abs() < 1e-6, "hit_wall={hit_wall:?}");
        assert!(p.collision.horizontal);
        assert_eq!(p.velocity.x, 0.0, "horizontal collision zeroes velocity.x");

        // Fall and land on the stone floor: updates on_ground and resets fall_distance.
        {
            let p = game.player.as_mut().unwrap();
            p.position = horizon_core::geometry::Vec3::new(1.5, 67.0, 1.5);
            p.ground.on_ground = false;
            p.fall_distance = 0.0;
            p.velocity = horizon_core::geometry::Vec3::new(0.0, -0.5, 0.0);
        }
        let fell = <dyn mod_api::ClientHost>::move_local_player_by(&mut game, [0.0, -1.5, 0.0])
            .unwrap()
            .expect("air fall should succeed");
        assert!((fell[1] + 1.5).abs() < 1e-6);
        let p = game.player.as_ref().unwrap();
        assert!(!p.ground.on_ground);
        assert!(p.fall_distance > 1.0, "fall_distance={}", p.fall_distance);

        let landed = <dyn mod_api::ClientHost>::move_local_player_by(&mut game, [0.0, -2.5, 0.0])
            .unwrap()
            .expect("landing move should succeed");
        assert!((landed[1] + 1.5).abs() < 1e-6, "landed={landed:?}");
        let p = game.player.as_ref().unwrap();
        assert!((p.position.y - 64.0).abs() < 1e-6);
        assert!(p.ground.on_ground);
        assert_eq!(p.fall_distance, 0.0);
        assert_eq!(p.velocity.y, 0.0);

        // Outside the world phase -> LevelWriteError::Unavailable without unwinding.
        let outside = {
            let _phase = mod_api::__private::PhaseOwner::scope(mod_api::__private::ModPhase::Setup);
            <dyn mod_api::ClientHost>::move_local_player_by(&mut game, [1.0, 0.0, 0.0])
        };
        assert_eq!(outside, Err(mod_api::LevelWriteError::Unavailable));
    }

    #[test]
    fn move_local_player_by_notifies_section_crossings_with_pre_update_ground_flag() {
        if std::env::var_os("HORIZON_TEST_RESOURCES").is_none() {
            return;
        }
        use mod_api::{EntityEnteringSectionEvent, Hooks, HostSide};
        use std::sync::{Arc, Mutex};

        type Seen = Arc<
            Mutex<
                Vec<(
                    [i32; 3],
                    [i32; 3],
                    Option<[f64; 3]>,
                    Option<bool>,
                    Option<[f64; 3]>,
                )>,
            >,
        >;
        struct SectionWatcher(Seen);
        #[mod_api::__subscriptions]
        impl Hooks for SectionWatcher {
            fn entity_entering_section(
                &self,
                host: HostSide<'_>,
                event: &mut EntityEnteringSectionEvent,
            ) {
                let (pos, ground, vel) = match host {
                    HostSide::Client(h) => (
                        event.entity.position(&*h),
                        event.entity.on_ground(&*h),
                        event.entity.velocity(&*h),
                    ),
                    HostSide::Server(h) => (
                        event.entity.position(&*h),
                        event.entity.on_ground(&*h),
                        event.entity.velocity(&*h),
                    ),
                };
                self.0.lock().unwrap().push((
                    event.old_section,
                    event.new_section,
                    pos,
                    ground,
                    vel,
                ));
            }
        }

        let seen = Seen::default();
        let mods = vec![mod_api::ModEntry::new(
            "move-sections",
            Box::new(SectionWatcher(seen.clone())),
        )]
        .into();
        mod_platform::testing::with_mods(mods, || {
            let mut resources = None;
            let mut game = crate::game::native_machines::tests::server_game(&mut resources);
            let stone = game
                .pack
                .assets
                .registry
                .default_state("minecraft:stone")
                .unwrap();
            for x in 14..18 {
                game.world.set(x, 63, 1, stone).unwrap();
            }
            let mut player = horizon_client::motion::PlayerMotion::new(
                game.motion,
                horizon_core::geometry::Vec3::new(15.5, 65.0, 1.5),
            )
            .unwrap();
            player.entity_id = 7;
            player.ground.on_ground = false;
            player.velocity = horizon_core::geometry::Vec3::new(0.25, -0.5, 0.0);
            game.player = Some(player);

            // Move out of section 0 into section 1 while landing on the stone floor at y = 64.
            let out = <dyn mod_api::ClientHost>::move_local_player_by(&mut game, [1.0, -2.0, 0.0])
                .unwrap()
                .expect("out move");
            assert!((out[0] - 1.0).abs() < 1e-6);
            assert!((out[1] + 1.0).abs() < 1e-6);
            // Caller sees the updated on_ground flag after the move finishes.
            assert!(game.player.as_ref().unwrap().ground.on_ground);

            // Move back from section 1 into section 0.
            let back = <dyn mod_api::ClientHost>::move_local_player_by(&mut game, [-1.0, 0.0, 0.0])
                .unwrap()
                .expect("back move");
            assert!((back[0] + 1.0).abs() < 1e-6);

            let log = seen.lock().unwrap();
            assert_eq!(log.len(), 2, "expected two crossings, got {log:?}");
            assert_eq!(log[0].0, [0, 4, 0]);
            assert_eq!(log[0].1, [1, 4, 0]);
            assert_eq!(log[0].2, Some([16.5, 64.0, 1.5]));
            // Crossing listener observed the old ground flag at the position write.
            assert_eq!(log[0].3, Some(false));
            assert_eq!(log[0].4, Some([0.25, -0.5, 0.0]));

            assert_eq!(log[1].0, [1, 4, 0]);
            assert_eq!(log[1].1, [0, 4, 0]);
            assert_eq!(log[1].3, Some(true));
        });
    }
}
