//! `FlintAndSteelItem.useOn`'s placement branch: placing fire with flint
//! and steel fires `PLACED_BLOCK` at the fire's cell. A fire charge never
//! fires it, lighting a candle never fires it, and a refused placement
//! fires nothing.
use crate::game::game_tests::tests::server_game;
use crate::game::*;
use horizon_client::{
    advancements::{Advancement, Criterion, Rewards, Tree},
    command::args::GameMode,
    items::ItemStack,
    motion::PlayerMotion,
};
use horizon_core::geometry::Vec3;
use horizon_world::lazy_json::LazyJson;
use std::sync::Arc;

fn hit_top(pos: [i32; 3]) -> Hit {
    Hit {
        pos,
        face: [0, 1, 0],
        point: [
            f64::from(pos[0]) + 0.5,
            f64::from(pos[1]) + 1.0,
            f64::from(pos[2]) + 0.5,
        ],
        inside: false,
    }
}

/// One `placed_block` criterion per id, keyed on the block standing at the
/// position the trigger names (`advancements` read the block there).
fn install_criteria(game: &mut Game<'_>, cases: &[(&str, &str, [f64; 3])]) {
    let mut tree = Tree::default();
    for (id, block, centre) in cases {
        let index = tree.list.len();
        tree.by_id.insert((*id).into(), index);
        tree.by_trigger
            .entry("minecraft:placed_block".into())
            .or_default()
            .push((index, 0));
        tree.list.push(Advancement {
            id: (*id).into(),
            parent: None,
            display: None,
            criteria: vec![Criterion {
                name: "placed".into(),
                trigger: "minecraft:placed_block".into(),
                conditions: LazyJson::from(serde_json::json!({
                    "location": [
                        {"type": "minecraft:match_block", "blocks": block},
                        {"type": "minecraft:location_check", "predicate": {"position": {"x": centre[0], "y": centre[1], "z": centre[2]}}},
                    ]
                })),
            }],
            requirements: vec![vec!["placed".into()]],
            rewards: Rewards::default(),
        });
    }
    game.adv.tree = Arc::new(tree);
    game.adv.loaded = true;
}

fn place(game: &mut Game<'_>, pos: [i32; 3], name: &str) {
    let state = game.pack.assets.registry.default_state(name).unwrap();
    game.world.set(pos[0], pos[1], pos[2], state).unwrap();
}

fn block_name(game: &Game<'_>, pos: [i32; 3]) -> String {
    game.res
        .facts()
        .get(game.world.block(pos[0], pos[1], pos[2]))
        .name
        .to_string()
}

fn click(game: &mut Game<'_>, pos: [i32; 3], stack: ItemStack) -> bool {
    game.using = None;
    game.cooldowns = Default::default();
    *game.held_mut() = Some(stack);
    let hit = hit_top(pos);
    game.forced_hit = Some(hit);
    game.use_hand(Some(&hit)).unwrap()
}

#[test]
fn flint_and_steel_fire_fires_placed_block_but_fire_charges_candles_and_refusals_do_not() {
    if std::env::var_os("HORIZON_TEST_RESOURCES").is_none() {
        return;
    }
    let mut resources = None;
    let mut game = server_game(&mut resources);
    // A local player, not a dedicated server's silent world: criteria apply.
    game.options.dedicated = None;
    game.set_mode(GameMode::Survival);
    game.creative = false;
    game.player = Some(PlayerMotion::new(game.motion, Vec3::new(2.5, 4.0, 5.5)).unwrap());
    install_criteria(
        &mut game,
        &[
            ("horizon:test/flint_fire", "minecraft:fire", [2.5, 5.5, 3.5]),
            (
                "horizon:test/charge_fire",
                "minecraft:fire",
                [5.5, 5.5, 3.5],
            ),
            (
                "horizon:test/candle_lit",
                "minecraft:candle",
                [8.5, 4.5, 3.5],
            ),
            (
                "horizon:test/blocked_fire",
                "minecraft:stone",
                [11.5, 5.5, 3.5],
            ),
        ],
    );

    // Flint and steel places fire above the stone: placed_block at the fire.
    place(&mut game, [2, 4, 3], "minecraft:stone");
    assert!(click(
        &mut game,
        [2, 4, 3],
        ItemStack::new("minecraft:flint_and_steel", 1)
    ));
    assert_eq!(
        block_name(&game, [2, 5, 3]),
        "minecraft:fire",
        "the fire went in"
    );
    assert!(
        game.adv.progress.has("horizon:test/flint_fire", "placed"),
        "lighting fire with flint and steel fires placed_block at the fire"
    );

    // A fire charge places the same fire but never fires the trigger.
    place(&mut game, [5, 4, 3], "minecraft:stone");
    assert!(click(
        &mut game,
        [5, 4, 3],
        ItemStack::new("minecraft:fire_charge", 1)
    ));
    assert_eq!(
        block_name(&game, [5, 5, 3]),
        "minecraft:fire",
        "the charge lit fire"
    );
    assert!(
        !game.adv.progress.has("horizon:test/charge_fire", "placed"),
        "a fire charge fires no placed_block"
    );

    // Lighting a candle sets it lit without placing a block.
    place(&mut game, [8, 4, 3], "minecraft:candle");
    assert!(click(
        &mut game,
        [8, 4, 3],
        ItemStack::new("minecraft:flint_and_steel", 1)
    ));
    let candle = game.world.block(8, 4, 3);
    let lit = game
        .pack
        .assets
        .registry
        .state(candle)
        .unwrap()
        .properties
        .get("lit");
    assert_eq!(lit.map(String::as_str), Some("true"), "the candle lit");
    assert!(
        !game.adv.progress.has("horizon:test/candle_lit", "placed"),
        "lighting a candle fires no placed_block"
    );

    // The cell above the clicked block is taken: the placement is refused.
    // Its criterion keys on the stone that stays, so an erroneous trigger
    // would grant it; keying on fire would pass vacuously either way.
    place(&mut game, [11, 4, 3], "minecraft:stone");
    place(&mut game, [11, 5, 3], "minecraft:stone");
    let _ended = click(
        &mut game,
        [11, 4, 3],
        ItemStack::new("minecraft:flint_and_steel", 1),
    );
    assert_eq!(
        block_name(&game, [11, 5, 3]),
        "minecraft:stone",
        "no fire went in"
    );
    assert!(
        !game.adv.progress.has("horizon:test/blocked_fire", "placed"),
        "a refused placement fires no placed_block"
    );
}
