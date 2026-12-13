//! Retain the live observer's allocations across borrowed creature and player motion passes.
use super::{EntitySections, LivePlayerSectionObserver, LiveSectionObserver, Scope};
use crate::mobs::living::section_writes::Observer;
use horizon_client::motion::PositionObserver;
use std::{cell::RefCell, rc::Rc};

type SharedSections = Rc<RefCell<EntitySections>>;
type SharedObserver = Rc<RefCell<LiveSectionObserver>>;
type SharedPlayerObserver = Rc<RefCell<LivePlayerSectionObserver>>;

#[derive(Default)]
pub(crate) struct ObserverCache {
    sections: Option<SharedSections>,
    observer: Option<SharedObserver>,
    player_observer: Option<SharedPlayerObserver>,
}

impl ObserverCache {
    pub(in crate::game) fn begin(
        &mut self,
        sections: &mut EntitySections,
        scope: Option<Scope>,
    ) -> (Option<SharedSections>, Option<Observer>) {
        let shared = self.sections.get_or_insert_with(Default::default);
        std::mem::swap(sections, &mut shared.borrow_mut());
        let observer = scope.map(|scope| {
            let observer = self.observer.get_or_insert_with(|| {
                Rc::new(RefCell::new(LiveSectionObserver::new(
                    Rc::clone(shared),
                    scope,
                )))
            });
            {
                let mut observer = observer.borrow_mut();
                observer.scope = scope;
                observer.current = None;
            }
            Rc::clone(observer) as Observer
        });
        (Some(Rc::clone(shared)), observer)
    }

    pub(in crate::game) fn begin_player(
        &mut self,
        sections: &mut EntitySections,
        scope: Scope,
        player_id: u32,
        client_side: bool,
        local_player: Option<mod_api::PlayerRef>,
    ) -> (SharedSections, PositionObserver) {
        let shared = self.sections.get_or_insert_with(Default::default);
        std::mem::swap(sections, &mut shared.borrow_mut());
        let observer = self.player_observer.get_or_insert_with(|| {
            Rc::new(RefCell::new(LivePlayerSectionObserver::new(
                Rc::clone(shared),
                scope,
                player_id,
                client_side,
                local_player,
            )))
        });
        {
            let mut observer = observer.borrow_mut();
            observer.scope = scope;
            observer.player_id = player_id;
            observer.client_side = client_side;
            observer.local_player = local_player;
        }
        (Rc::clone(shared), Rc::clone(observer) as PositionObserver)
    }
}

#[cfg(all(test, feature = "alloc-count", not(feature = "system-allocator")))]
mod tests {
    use super::*;

    #[test]
    fn subscribed_observer_pass_allocates_only_on_first_use() {
        use horizon_threads::alloc_count::here;
        let mut cache = ObserverCache::default();
        let mut sections = EntitySections::default();
        let scope = Scope {
            epoch: mod_api::WorldEpoch::new(1),
            level: crate::game::Dim::Overworld.key(),
        };
        for expected in [2, 0, 0] {
            let before = here();
            let (table, observer) = cache.begin(&mut sections, Some(scope));
            drop(observer);
            std::mem::swap(&mut sections, &mut table.unwrap().borrow_mut());
            let counts = here().since(before);
            assert_eq!(counts.allocs, expected);
            assert_eq!(counts.frees, 0);
        }
    }
}
