//! Scoped position-write observer and client-mod `move_local_by` entry for [`MotionWorld`].
use super::{MotionWorld, PlayerMotion, Result};
use horizon_core::geometry::Vec3;
use horizon_world::entity_move::{self, MoverType};
use horizon_world::entity_obstruction::EntityIdentity;

/// Snapshot of the moving player at the moment `Entity.setPosRaw` writes its position,
/// before `Entity.move` updates collision flags, ground, fall, and velocity.
#[derive(Clone, Copy, Debug)]
pub struct PlayerPositionWrite {
    pub from: Vec3,
    pub to: Vec3,
    pub on_ground: bool,
    pub velocity: Vec3,
}

/// Scoped observer for `MotionWorld::set_position`. When unset (the unsubscribed fast path),
/// `set_position` checks one empty thread-local slot with zero allocation.
pub trait PlayerPositionObserver {
    fn on_position_write(&mut self, write: PlayerPositionWrite);
}

pub type PositionObserver = std::rc::Rc<std::cell::RefCell<dyn PlayerPositionObserver>>;

thread_local! {
    static POSITION_OBSERVER: std::cell::RefCell<Option<PositionObserver>> =
        const { std::cell::RefCell::new(None) };
}

/// Run `f` with `observer` receiving every `MotionWorld::set_position` write on this thread.
/// Restores any outer observer on return or unwind.
pub fn with_position_observer<R>(observer: PositionObserver, f: impl FnOnce() -> R) -> R {
    struct Reset(Option<PositionObserver>);
    impl Drop for Reset {
        fn drop(&mut self) {
            POSITION_OBSERVER.with(|slot| *slot.borrow_mut() = self.0.take());
        }
    }
    let previous = POSITION_OBSERVER.with(|slot| slot.borrow_mut().replace(observer));
    let _reset = Reset(previous);
    f()
}

pub(super) fn notify_position_written(from: Vec3, to: Vec3, player: &PlayerMotion) {
    let observer = POSITION_OBSERVER.with(|slot| slot.borrow().clone());
    if let Some(observer) = observer {
        observer
            .borrow_mut()
            .on_position_write(PlayerPositionWrite {
                from,
                to,
                on_ground: player.ground.on_ground,
                velocity: player.velocity,
            });
    }
}

impl MotionWorld<'_, '_, '_> {
    pub(super) fn entity_identity(&self) -> EntityIdentity {
        EntityIdentity(u64::try_from(self.player.entity_id).unwrap_or(0))
    }

    /// `Entity.move(MoverType.SHULKER_BOX or SHULKER, movement)`: a shulker
    /// box's or a shulker's lid pushed the player.
    pub fn lid_push(&mut self, mover: MoverType, movement: Vec3) -> Result<()> {
        let gate = crate::move_gate::armed(
            self.loop_context,
            self.player.entity_id as u32,
            "minecraft:player",
            mover,
            movement,
        );
        if gate.skipped() {
            return Ok(());
        }
        entity_move::move_entity(self, mover, gate.delta())
    }

    /// `Entity.move(MoverType.SELF, movement)` for a client mod's `move_local_player_by`:
    /// runs ordinary collision-resolved movement (step height, ground, fall, velocity,
    /// edge backoff, block speed factor) without firing the server-only `entity_move` hook
    /// or auto-jump, returning the actual displacement made.
    pub fn move_local_by(&mut self, movement: Vec3) -> Result<Vec3> {
        let before = self.player.position;
        entity_move::move_entity(self, MoverType::SelfMovement, movement)?;
        Ok(self.player.position.subtract(before))
    }
}
