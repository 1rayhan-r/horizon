//! Actual murder notification, with no server or world tick.
use super::*;

#[test]
#[ignore = "daily"]
fn murder_uses_only_the_victims_sensor_memory() {
    crate::game::kill_die_vibration_tests::game(|game| {
        game.mobs.clear();
        let player = [0, 0, 0, 101];
        game.level.player_uuid = Some(player);
        let kind = game
            .res
            .mob_types()
            .get("minecraft:villager")
            .unwrap()
            .clone();
        let mut victim = Mob::new(91, kind.clone(), Vec3::new(1.0, 100.0, 1.0), 0.0);
        game.mobs
            .push(Mob::new(92, kind, Vec3::new(2.0, 100.0, 1.0), 0.0));
        game.villager_murdered(&victim, true, None);
        assert_eq!(
            game.villager_reputation_of(92, player),
            0,
            "a nearby villager absent from the last scan is not a witness"
        );
        let snapshot: Vec<_> = game
            .mobs
            .iter()
            .map(|m| m.seen(None, game.items()))
            .collect();
        let world = game.mob_world_base(&snapshot);
        let mut level = horizon_client::health::TestLevel::new(0);
        let mut events = Vec::new();
        for _ in 0..20 {
            villager_brain::tick(&mut victim, &world, &mut level.level(), &mut events);
        }
        assert_eq!(
            villager_brain::murder_witnesses(&mut victim, &world),
            vec![92]
        );
        game.villager_murdered(&victim, true, None);
        assert_eq!(game.villager_reputation_of(92, player), -125);
    });
}

#[test]
#[ignore = "daily"]
fn murder_by_the_trading_player_refreshes_the_witnesss_special_prices() {
    crate::game::kill_die_vibration_tests::game(|game| {
        game.mobs.clear();
        let player = [0, 0, 0, 101];
        game.level.player_uuid = Some(player);
        let kind = game
            .res
            .mob_types()
            .get("minecraft:villager")
            .unwrap()
            .clone();
        let mut victim = Mob::new(91, kind.clone(), Vec3::new(1.0, 100.0, 1.0), 0.0);
        let mut witness = Mob::new(92, kind, Vec3::new(2.0, 100.0, 1.0), 0.0);
        // One offer at the vanilla 0.05 multiplier and no price change yet:
        // reputation -125 must widen its cost by 7 once the murder lands.
        witness.extra.trade = Some(Box::new(horizon_client::merchant::Trader {
            offers: vec![horizon_client::merchant::MerchantOffer {
                base_cost_a: horizon_client::merchant::ItemCost {
                    stack: ItemStack::new("minecraft:wheat", 20),
                },
                cost_b: None,
                result: ItemStack::new("minecraft:emerald", 1),
                uses: 0,
                max_uses: 12,
                reward_exp: true,
                special_price_diff: 0,
                demand: 0,
                price_multiplier: 0.05,
                xp: 0,
            }],
            unset: false,
            ..Default::default()
        }));
        game.mobs.push(witness);
        assert!(game.interact_trader(0, "minecraft:air").unwrap());
        let diff = |game: &Game<'_>| {
            game.station
                .as_ref()
                .and_then(|s| s.merchant.as_ref())
                .map(|m| m.session.offers[0].special_price_diff)
        };
        assert_eq!(diff(game), Some(0), "opened at reputation zero");
        let snapshot: Vec<_> = game
            .mobs
            .iter()
            .map(|m| m.seen(None, game.items()))
            .collect();
        let world = game.mob_world_base(&snapshot);
        let mut level = horizon_client::health::TestLevel::new(0);
        let mut events = Vec::new();
        for _ in 0..20 {
            villager_brain::tick(&mut victim, &world, &mut level.level(), &mut events);
        }
        game.villager_murdered(&victim, true, None);
        assert_eq!(game.villager_reputation_of(92, player), -125);
        assert_eq!(
            diff(game),
            Some(7),
            "-floor(-125 * 0.05) widens the trading killer's price at once"
        );
    });
}
