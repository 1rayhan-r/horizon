use super::{MapData, map_read};

#[test]
fn carried_map_is_private_until_commit_and_abort_cannot_rewind_another_region() {
    use super::{Maps, ReservedMap};
    use std::sync::{Arc, atomic::AtomicI32, atomic::Ordering::SeqCst};

    let pool = Arc::new(AtomicI32::new(1));
    let mut maps = Maps {
        last_id: Some(1),
        pool: Some(pool.clone()),
        ..Default::default()
    };
    let mut peer = Maps::default();
    peer.data.share(maps.data.table());
    let reserve = |maps: &mut Maps| {
        let id = pool.fetch_add(1, SeqCst) + 1;
        let previous = maps.last_id.replace(id);
        maps.data
            .stage(id, MapData::fresh(0.0, 0.0, 1, "minecraft:overworld"));
        ReservedMap { id, previous }
    };
    let outer = reserve(&mut maps);
    let inner = reserve(&mut maps);
    assert!(!peer.data.contains_key(2));
    inner.abort(&mut maps);
    outer.abort(&mut maps);
    assert_eq!(maps.last_id, Some(1));
    assert_eq!(pool.load(SeqCst), 1);
    assert!(maps.data.is_empty());
    let kept = reserve(&mut maps);
    kept.commit(&mut maps);
    assert_eq!(peer.data.get(2).unwrap().scale, 1);
    let refused = reserve(&mut maps);
    pool.fetch_add(1, SeqCst);
    refused.abort(&mut maps);
    assert_eq!(pool.load(SeqCst), 4);
    assert!(!maps.data.contains_key(3));
}

#[test]
fn a_painted_picture_reads_back_as_painted() {
    let mut map = MapData::fresh(0.0, 0.0, 0, "minecraft:overworld");
    let colors: Vec<u8> = (0..16384).map(|i| (i * 7 % 256) as u8).collect();
    map.paint(&colors);
    assert_eq!(
        map_read(Some(&map), || None, |m| m.colors.clone()),
        Some(colors)
    );
}

#[test]
fn a_loaded_map_wins_over_its_saved_file() {
    let loaded = MapData::fresh(0.0, 0.0, 0, "minecraft:overworld");
    let saved = MapData::fresh(0.0, 0.0, 2, "minecraft:the_end");
    let scale = |cached: Option<&MapData>| {
        map_read(
            cached,
            || Some(MapData::fresh(0.0, 0.0, 2, "minecraft:the_end")),
            |m| m.scale,
        )
    };
    assert_eq!(scale(Some(&loaded)), Some(0));
    assert_eq!(scale(None), Some(2));
    assert_eq!(saved.dimension, "minecraft:the_end");
}

#[test]
fn a_map_neither_loaded_nor_saved_reads_as_none() {
    assert_eq!(map_read(None, || None, |m| m.locked), None);
}
