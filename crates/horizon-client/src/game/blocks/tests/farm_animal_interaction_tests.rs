//! Milking a farm animal and shearing a sheep or mooshroom by hand: the milk
//! pitch is fixed at 1.0 (`AbstractCow.mobInteract`, `Goat.mobInteract`,
//! `MushroomCow.mobInteract`) and shearing posts `GameEvent.SHEAR` with the
//! player (`Sheep.mobInteract`, `MushroomCow.mobInteract`).
use crate::game::*;
use horizon_client::chunk::Chunk;
use horizon_client::mobs::{Mob, Who};
use horizon_client::motion::PlayerMotion;
use horizon_core::{geometry::Vec3, position::ChunkPos};
use std::sync::Arc;

fn game<'a>(resources: &'a mut Option<Arc<Resources>>) -> Game<'a> {
    let root = std::path::PathBuf::from(
        std::env::var_os("HORIZON_TEST_RESOURCES")
            .expect("set HORIZON_TEST_RESOURCES to prepared resources"),
    );
    let settings = Settings::default();
    let loaded = load_resources(
        horizon_assets::resource_source::ResourceRoot::directory(root.clone()),
        Vec::new(),
        None,
        &root,
        &settings,
        std::time::Instant::now(),
        false,
        crate::game::execution_role::ExecutionRole::IntegratedServer,
        &Progress::new(),
        &mut |_, _| unreachable!(),
    )
    .unwrap();
    let mut options = Options::parse(std::iter::empty()).unwrap().unwrap();
    options.resources = root.clone();
    options.execution_role = execution_role::ExecutionRole::IntegratedServer;
    let res = resources.insert(loaded.resources);
    let mut game = Game::new(
        res,
        loaded.pack,
        loaded.gui.unwrap(),
        options,
        settings,
        Audio::silent(&horizon_assets::resource_source::ResourceSource::directory(
            root.clone(),
        )),
        None,
    )
    .unwrap();
    game.build_registries();
    game.set_allow_commands(true);
    game.world
        .chunks
        .insert((0, 0), Arc::new(Chunk::empty(0, 0)));
    game.block_ticks
        .add_empty_chunk(ChunkPos::new(0, 0))
        .unwrap();
    game.player = Some(PlayerMotion::new(game.motion, Vec3::new(0.5, 64.0, 0.5)).unwrap());
    game.screen = Screen::Playing;
    game.selected = 0;
    game.set_mode_id(0);
    game
}

fn spawn(game: &mut Game<'_>, kind: &str, id: u32, at: [f64; 3]) {
    game.mobs.clear();
    let kind = game.res.mob_types().get(kind).unwrap().clone();
    game.mobs
        .push(Mob::new(id, kind, Vec3::new(at[0], at[1], at[2]), 0.0));
}

fn target(id: u32) -> Option<InteractTarget> {
    Some(InteractTarget {
        id: id as i32,
        location: [0.0, 0.0, 0.0],
    })
}

fn take_shear_events() -> Vec<(&'static str, [f64; 3], Option<Who>)> {
    super::TEST_POSTED_EVENTS.with(|events| {
        std::mem::take(events.borrow_mut().as_mut().unwrap())
            .into_iter()
            .filter(|event| event.0 == "minecraft:shear")
            .collect()
    })
}

#[test]
#[ignore = "daily"]
fn milk_sounds_carry_pitch_one_and_draw_no_level_random() {
    let mut resources = None;
    let mut game = game(&mut resources);
    for (kind, item, sound) in [
        (
            "minecraft:cow",
            "minecraft:bucket",
            "minecraft:entity.cow.milk",
        ),
        (
            "minecraft:goat",
            "minecraft:bucket",
            "minecraft:entity.goat.milk",
        ),
        (
            "minecraft:mooshroom",
            "minecraft:bowl",
            "minecraft:entity.mooshroom.milk",
        ),
    ] {
        spawn(&mut game, kind, 7, [2.5, 64.0, 2.5]);
        game.inventory[0] = Some(ItemStack::new(item, 1));
        game.audio.capture = Some(Vec::new());
        let before = game.world.random.state();
        assert!(game.interact_mob(target(7)).unwrap(), "{kind}");
        let sounds = game.audio.capture.take().unwrap();
        let heard: Vec<_> = sounds.iter().filter(|s| s.event == sound).collect();
        assert_eq!(heard.len(), 1, "{kind}: {sounds:?}");
        assert_eq!(heard[0].pitch, 1.0, "{kind} milk pitch");
        assert_eq!(
            game.world.random.state(),
            before,
            "{kind} milk drew the level random"
        );
    }
}

#[test]
#[ignore = "daily"]
fn shearing_by_hand_posts_the_shear_game_event() {
    let mut resources = None;
    let mut game = game(&mut resources);
    game.inventory[0] = Some(ItemStack::new("minecraft:shears", 1));
    super::TEST_POSTED_EVENTS.with(|events| *events.borrow_mut() = Some(Vec::new()));
    for (kind, id, at) in [
        ("minecraft:sheep", 11, [1.5, 64.0, 2.5]),
        ("minecraft:mooshroom", 12, [2.5, 64.0, 2.5]),
        ("minecraft:snow_golem", 13, [3.5, 64.0, 2.5]),
    ] {
        spawn(&mut game, kind, id, at);
        assert!(game.interact_mob(target(id)).unwrap(), "{kind}");
        assert_eq!(
            take_shear_events(),
            vec![("minecraft:shear", at, Some(Who::Player))],
            "{kind}"
        );
    }
    super::TEST_POSTED_EVENTS.with(|events| *events.borrow_mut() = None);
}

/// A pearl gated on the sheared/thrown entity's own `shear_pts` score:
/// rolls only where the roll binds that entity as `this`.
const GATED_PEARL: &str = r#"{"pools":[{"rolls":1,"entries":[{"type":"minecraft:item","name":"minecraft:ender_pearl","condition":{"type":"minecraft:entity_scores","entity":"this","scores":{"shear_pts":{"min":2}}}}]}]}"#;

/// Stage a datapack overriding `tables` (loot table id → JSON) over the
/// vanilla ones in both engines, as a world open stages it.
fn stage_gated_tables(game: &mut Game<'_>, name: &str, tables: &[(&str, &str)]) {
    let root = std::path::PathBuf::from(
        std::env::var_os("HORIZON_TEST_RESOURCES")
            .expect("set HORIZON_TEST_RESOURCES to prepared resources"),
    );
    let dir = std::env::temp_dir().join(format!(
        "horizon-shear-this-{}-{name}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let pack = dir.join("datapacks/gated");
    std::fs::create_dir_all(&pack).unwrap();
    std::fs::write(pack.join("pack.mcmeta"), r#"{"pack":{"description":"fixture"}}"#).unwrap();
    for (id, json) in tables {
        let (ns, path) = id.split_once(':').unwrap();
        let file = pack.join(format!("data/{ns}/loot_table/{path}.json"));
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, json).unwrap();
    }
    std::fs::write(
        dir.join("datapacks.json"),
        r#"{"enabled":["file/gated"],"disabled":[]}"#,
    )
    .unwrap();
    game.world_root = dir;
    let stack = crate::game::functions::pack_stack(
        &game.world_root,
        &root,
        &horizon_assets::resource_source::ResourceSource::directory(root.clone()),
        &Default::default(),
        false,
        &[],
        &[],
    );
    game.world_tables = game.stage_world_tables(&stack, false, &root).unwrap().0;
    game.load_server_loot();
}

/// Give mob `id` the score `value` on the `shear_pts` objective under its
/// score-holder name (`Entity.getScoreHolder`), the holder an
/// `entity_scores` condition on `this` reads for it.
fn give_shear_score(game: &mut Game<'_>, id: u32, value: i32) {
    // Adding an existing objective reports false; the set below is what
    // the roll reads, and the assertions fail if it did not land.
    let _ = game.run_command("scoreboard objectives add shear_pts dummy");
    let uuid = [0x51, 0, 0, id as i32];
    game.persist.uuids.insert(id, uuid);
    let holder = horizon_client::save::uuid_text(uuid);
    game.score.board.set(&holder, "shear_pts", value);
}

fn dropped_since(game: &Game<'_>, since: usize) -> Vec<String> {
    game.dropped[since..]
        .iter()
        .map(|d| d.stack.item.to_string())
        .collect()
}

#[test]
#[ignore = "daily"]
fn a_sheared_sheep_binds_itself_as_this() {
    let mut resources = None;
    let mut game = game(&mut resources);
    stage_gated_tables(
        &mut game,
        "sheep",
        &[("minecraft:shearing/sheep/white", GATED_PEARL)],
    );
    game.inventory[0] = Some(ItemStack::new("minecraft:shears", 1));
    // No holder or score: the gated pearl cannot drop.
    spawn(&mut game, "minecraft:sheep", 11, [1.5, 64.0, 2.5]);
    game.mobs[0].extra.color = 0;
    let since = game.dropped.len();
    assert!(game.interact_mob(target(11)).unwrap());
    assert!(
        !dropped_since(&game, since)
            .iter()
            .any(|i| i == "minecraft:ender_pearl"),
        "unscored sheep shear dropped the gated pearl"
    );
    // With its holder scored, the same shear rolls the pearl.
    spawn(&mut game, "minecraft:sheep", 12, [1.5, 64.0, 2.5]);
    game.mobs[0].extra.color = 0;
    give_shear_score(&mut game, 12, 2);
    let since = game.dropped.len();
    assert!(game.interact_mob(target(12)).unwrap());
    assert!(
        dropped_since(&game, since)
            .iter()
            .any(|i| i == "minecraft:ender_pearl"),
        "scored sheep shear missed the gated pearl"
    );
    // The dispenser's shear of a scored sheep binds it the same way.
    spawn(&mut game, "minecraft:sheep", 13, [1.5, 64.0, 2.5]);
    game.mobs[0].extra.color = 0;
    give_shear_score(&mut game, 13, 2);
    let since = game.dropped.len();
    let shears = ItemStack::new("minecraft:shears", 1);
    assert!(game.shear_mob(0, &shears), "dispenser sheep shear refused");
    assert!(
        dropped_since(&game, since)
            .iter()
            .any(|i| i == "minecraft:ender_pearl"),
        "dispenser sheep shear missed the gated pearl"
    );
}

#[test]
#[ignore = "daily"]
fn a_sheared_mooshroom_binds_itself_as_this() {
    let mut resources = None;
    let mut game = game(&mut resources);
    stage_gated_tables(
        &mut game,
        "mooshroom",
        &[("minecraft:shearing/mooshroom/red", GATED_PEARL)],
    );
    game.inventory[0] = Some(ItemStack::new("minecraft:shears", 1));
    spawn(&mut game, "minecraft:mooshroom", 12, [2.5, 64.0, 2.5]);
    game.mobs[0].extra.variant = 0;
    let since = game.dropped.len();
    assert!(game.interact_mob(target(12)).unwrap());
    assert!(
        !dropped_since(&game, since)
            .iter()
            .any(|i| i == "minecraft:ender_pearl"),
        "unscored mooshroom shear dropped the gated pearl"
    );
    spawn(&mut game, "minecraft:mooshroom", 13, [2.5, 64.0, 2.5]);
    game.mobs[0].extra.variant = 0;
    give_shear_score(&mut game, 13, 2);
    let since = game.dropped.len();
    assert!(game.interact_mob(target(13)).unwrap());
    assert!(
        dropped_since(&game, since)
            .iter()
            .any(|i| i == "minecraft:ender_pearl"),
        "scored mooshroom shear missed the gated pearl"
    );
}

#[test]
#[ignore = "daily"]
fn a_hero_gift_binds_the_villager_as_this() {
    let mut resources = None;
    let mut game = game(&mut resources);
    stage_gated_tables(&mut game, "gift", &[("test:gift", GATED_PEARL)]);
    spawn(&mut game, "minecraft:villager", 21, [2.5, 64.0, 2.5]);
    let throw_gift = |game: &mut Game<'_>| {
        game.handle_mob_events(vec![horizon_client::mobs::MobEvent::ThrowGift {
            mob: 21,
            table: "test:gift".to_string(),
            from: [2.5, 65.8, 2.5],
            to: [0.5, 64.0, 0.5],
        }])
        .unwrap();
    };
    let since = game.dropped.len();
    throw_gift(&mut game);
    assert!(
        !dropped_since(&game, since)
            .iter()
            .any(|i| i == "minecraft:ender_pearl"),
        "unscored hero gift dropped the gated pearl"
    );
    give_shear_score(&mut game, 21, 2);
    let since = game.dropped.len();
    throw_gift(&mut game);
    assert!(
        dropped_since(&game, since)
            .iter()
            .any(|i| i == "minecraft:ender_pearl"),
        "scored hero gift missed the gated pearl"
    );
}
