use super::{Game, to_loot};

/// A login property as its saved `ResolvableProfile` entry.
fn profile_property_tag(
    p: &horizon_protocol::packets::login::Property,
) -> horizon_core::nbt::Tag {
    let mut fields: Vec<(&str, horizon_core::nbt::Tag)> = vec![
        ("name", horizon_core::nbt::Tag::String(p.name.as_str().into())),
        ("value", horizon_core::nbt::Tag::String(p.value.as_str().into())),
    ];
    if let Some(signature) = &p.signature {
        fields.push((
            "signature",
            horizon_core::nbt::Tag::String(signature.as_str().into()),
        ));
    }
    horizon_core::nbt::Tag::compound(fields)
}

/// A guest's game profile properties (`ServerPlayer.getGameProfile`): the
/// login properties with a mod's overrides over them by name.
fn guest_profile_properties(
    guest: &horizon_client::lan::guest::Guest,
) -> Vec<horizon_protocol::packets::login::Property> {
    let mut properties = guest.properties.clone();
    for property in &guest.profile_overrides {
        match properties.iter_mut().find(|p| p.name == property.name) {
            Some(old) => *old = property.clone(),
            None => properties.push(property.clone()),
        }
    }
    properties
}

/// A player's `ResolvableProfile` in its saved form, as
/// `ResolvableProfile.createResolved` of their game profile saves:
/// `name`, `id`, and — in online mode, when the profile carries any —
/// `properties`. With none (offline mode) the tag is name and id alone.
fn loot_profile_tag(
    name: &str,
    uuid: Option<[i32; 4]>,
    properties: &[horizon_protocol::packets::login::Property],
) -> horizon_core::nbt::Tag {
    let mut fields = vec![("name", horizon_core::nbt::Tag::String(name.into()))];
    if let Some(uuid) = uuid {
        fields.push(("id", horizon_core::nbt::Tag::IntArray(uuid.to_vec())));
    }
    if !properties.is_empty() {
        fields.push((
            "properties",
            horizon_core::nbt::Tag::List(properties.iter().map(profile_property_tag).collect()),
        ));
    }
    horizon_core::nbt::Tag::compound(fields)
}

/// `Entity.saveWithoutId` of a tag a full save made: the save minus `id`.
fn without_id(mut tag: horizon_core::nbt::Tag) -> horizon_core::nbt::Tag {
    if let horizon_core::nbt::Tag::Compound(map) = &mut tag {
        map.remove(&horizon_core::nbt::JavaString::from("id"));
    }
    tag
}

/// `NbtPredicate.getEntityTagToCompare`'s player branch: a non-empty
/// selected item is stored as `SelectedItem` (`ItemStack.CODEC`, the disk
/// template form) over the player's save; an empty hand stores nothing.
fn with_selected_item(
    mut tag: horizon_core::nbt::Tag,
    selected: Option<&crate::items::ItemStack>,
) -> horizon_core::nbt::Tag {
    if let Some(stack) = selected.filter(|s| s.count > 0 && &*s.item != "minecraft:air")
        && let horizon_core::nbt::Tag::Compound(map) = &mut tag
    {
        map.insert(
            "SelectedItem".into(),
            horizon_items::item_data::template_tag(stack, true),
        );
    }
    tag
}

/// A boat vehicle's `Entity.saveWithoutId` (`Boat.to_nbt` over its recorded
/// UUID and loaded compound), for a `copy_custom_data` that reads the
/// vehicle. Without a recorded UUID there is no save to carry.
fn boat_loot_nbt(
    b: &crate::game::boats::Boat,
    uuid: Option<[i32; 4]>,
    raw: Option<&horizon_core::nbt::Tag>,
) -> Option<horizon_core::nbt::Tag> {
    uuid.map(|uuid| without_id(b.to_nbt(uuid, raw)))
}

/// A minecart vehicle's `Entity.saveWithoutId` (`Minecart.to_nbt`), as
/// [`boat_loot_nbt`].
fn cart_loot_nbt(
    c: &crate::game::minecarts::Minecart,
    uuid: Option<[i32; 4]>,
    raw: Option<&horizon_core::nbt::Tag>,
) -> Option<horizon_core::nbt::Tag> {
    uuid.map(|uuid| without_id(c.to_nbt(uuid, raw)))
}

/// A LAN guest's selected hotbar stack, from their hub record.
fn guest_selected(guest: &horizon_client::lan::guest::Guest) -> Option<&crate::items::ItemStack> {
    guest
        .inventory
        .get(guest.selected)
        .and_then(|s| s.as_ref())
}

impl Game<'_> {
    /// `Entity.saveWithoutId` of a live mob (`NbtPredicate.getEntityTagToCompare`):
    /// the copy-operations source a `copy_custom_data` function reads for an
    /// entity parameter. The mob's saved UUID (from this level's records)
    /// and its loaded compound feed `mob_to_nbt` as a save's do; without a
    /// recorded UUID there is no save to carry.
    pub(in crate::game) fn mob_loot_nbt(
        &self,
        m: &crate::mobs::Mob,
    ) -> Option<horizon_core::nbt::Tag> {
        let uuid = *self.persist.uuids.get(&m.id)?;
        let raw = self.persist.raw.get(&m.id);
        let tag = crate::entity_nbt::mob_to_nbt(
            m,
            uuid,
            raw,
            Some(self.pack.assets.registry),
            |id| self.persist.uuids.get(&id).copied(),
        );
        Some(without_id(tag))
    }

    /// The integrated server owner's account properties (`OwnerProfile`)
    /// for the profile a fill-player-head reads, when the sign-in record
    /// names this player: `Minecraft.getGameProfile`'s properties, its
    /// signed `textures` among them. Empty in offline mode, as before.
    fn own_profile_properties(&self, name: &str) -> Vec<horizon_protocol::packets::login::Property> {
        let Some(profile) = self.native_singleplayer_profile() else {
            return Vec::new();
        };
        if profile.name != name {
            return Vec::new();
        }
        profile
            .properties
            .iter()
            .map(|p| horizon_protocol::packets::login::Property {
                name: p.name.clone(),
                value: p.value.clone(),
                signature: p.signature.clone(),
            })
            .collect()
    }

    /// The killing player as a loot entity: their worn and held items, read
    /// from the guest who struck the last blow when a server's player did
    /// (on the server thread that is every player, the window's too), so
    /// Looting on their weapon counts.
    pub(in crate::game) fn killer_loot_entity(
        &mut self,
        guest: Option<u32>,
    ) -> horizon_world::loot::LootEntity {
        // `FillPlayerHeadFunction`'s source is the acting player's profile
        // in its saved form (`ResolvableProfile.createResolved` of
        // `Player.getGameProfile`): name, uuid and, in online mode, the
        // account's properties. The record is resolved from one player
        // record and handed to `own`, never assembled from the host's name
        // and a guest's uuid; with no properties the tag is name and id
        // alone, exactly as offline mode saves it. The entity source a
        // `copy_custom_data` reads (`saveWithoutId`) rides along the same
        // way.
        let own = |g: &Self,
                   profile: Option<(
                       String,
                       Option<[i32; 4]>,
                       Vec<horizon_protocol::packets::login::Property>,
                   )>,
                   nbt: Option<horizon_core::nbt::Tag>| {
            let mut e = horizon_world::loot::LootEntity::new("minecraft:player");
            // `Entity.getScoreHolder`: a player's holder is their name.
            e.score_holder = Some(g.acting_player_name().to_owned());
            e.nbt = nbt;
            if let Some((name, uuid, properties)) = profile {
                e.profile = Some(loot_profile_tag(&name, uuid, &properties));
            }
            e.on_fire = g.player.as_ref().is_some_and(|p| p.fire_ticks > 0);
            e.position = g
                .player
                .as_ref()
                .map(|p| [p.position.x, p.position.y, p.position.z]);
            e.vehicle = g.vehicle_loot_entity(g.riding).map(Box::new);
            let slots = [
                ("mainhand", g.stack_in(g.selected)),
                ("offhand", g.stack_in(crate::game::shield::OFFHAND_SLOT)),
                ("head", g.armor[0].as_ref()),
                ("chest", g.armor[1].as_ref()),
                ("legs", g.armor[2].as_ref()),
                ("feet", g.armor[3].as_ref()),
            ];
            for (slot, stack) in slots {
                if let Some(stack) = stack {
                    e.equipment.push((slot.into(), to_loot(stack)));
                }
            }
            e
        };
        if let Some(conn) = guest {
            if self.lan_acting == Some(conn) {
                // The guest's own turn records their name and uuid together;
                // their login properties and save ride their hub record.
                let record = self.lan.as_ref().and_then(|lan| lan.hub.guest(conn));
                let profile = self.lan_acting_name.clone().map(|name| {
                    (
                        name,
                        self.lan_acting_uuid
                            .map(horizon_client::lan::playerdata::uuid_ints),
                        record.map(guest_profile_properties).unwrap_or_default(),
                    )
                });
                let nbt = record.map(|guest| {
                    with_selected_item(
                        without_id(horizon_client::lan::playerdata::player_tag(guest)),
                        guest_selected(guest),
                    )
                });
                return own(self, profile, nbt);
            }
            if self.lan_acting.is_none()
                && let Some(entity) = self.as_guest(conn, |g| {
                    let name = g.options.player_name();
                    let properties = g.own_profile_properties(&name);
                    let nbt = g.player.is_some().then(|| {
                        with_selected_item(
                            without_id(g.level.player_tag()),
                            g.stack_in(g.selected),
                        )
                    });
                    own(
                        g,
                        Some((name, g.player_uuid_of(None), properties)),
                        nbt,
                    )
                })
            {
                return entity;
            }
            // The guest's game is unavailable: the profile, if any, comes
            // from that guest's hub record alone (equipment still falls
            // back to this game, as before).
            let record = self.lan.as_ref().and_then(|lan| lan.hub.guest(conn));
            let profile = record.map(|guest| {
                (
                    guest.name.clone(),
                    Some(horizon_client::lan::playerdata::uuid_ints(guest.uuid)),
                    guest_profile_properties(guest),
                )
            });
            let nbt = record.map(|guest| {
                with_selected_item(
                    without_id(horizon_client::lan::playerdata::player_tag(guest)),
                    guest_selected(guest),
                )
            });
            return own(self, profile, nbt);
        }
        let name = self.options.player_name();
        let properties = self.own_profile_properties(&name);
        let nbt = self.player.is_some().then(|| {
            with_selected_item(
                without_id(self.level.player_tag()),
                self.stack_in(self.selected),
            )
        });
        own(
            self,
            Some((name, self.player_uuid_of(None), properties)),
            nbt,
        )
    }

    /// The loot facts of a rider's vehicle (`Entity.getVehicle`): a mob, boat,
    /// or minecart, or `None` when unmounted.
    pub(in crate::game) fn vehicle_loot_entity(
        &self,
        mount: Option<u32>,
    ) -> Option<horizon_world::loot::LootEntity> {
        let mut e = resolve_vehicle_loot_entity(
            mount,
            &self.mobs,
            &self.boats,
            &self.carts,
            |id| self.cart_loaded_on_fire(id),
            |m| self.raid_at_mob(m),
        );
        // `Entity.getScoreHolder`: a non-player entity's holder is its UUID text.
        if let (Some(e), Some(id)) = (&mut e, mount) {
            e.score_holder = self
                .persist
                .uuids
                .get(&id)
                .map(|u| horizon_client::save::uuid_text(*u));
            // A mob vehicle's save, for a `copy_custom_data` that reads it.
            if let Some(o) = self.mobs.iter().find(|o| o.id == id) {
                e.nbt = self.mob_loot_nbt(o);
            } else if let Some(b) = self.boats.iter().find(|b| b.id == id) {
                e.nbt = boat_loot_nbt(
                    b,
                    self.persist.uuids.get(&id).copied(),
                    self.persist.raw.get(&id),
                );
            } else if let Some(c) = self.carts.iter().find(|c| c.id == id) {
                e.nbt = cart_loot_nbt(
                    c,
                    self.persist.uuids.get(&id).copied(),
                    self.persist.raw.get(&id),
                );
            }
        }
        e
    }
}

fn resolve_vehicle_loot_entity(
    mount: Option<u32>,
    mobs: &[horizon_client::mobs::Mob],
    boats: &[crate::game::boats::Boat],
    carts: &[crate::game::minecarts::Minecart],
    cart_on_fire: impl Fn(u32) -> bool,
    raid_at_mob: impl Fn(&horizon_client::mobs::Mob) -> bool,
) -> Option<horizon_world::loot::LootEntity> {
    let id = mount?;
    if let Some(o) = mobs.iter().find(|o| o.id == id) {
        let mut e = horizon_client::mobs::drops::loot_entity(o, None);
        if e.captain.is_some() && !e.has_raid {
            e.has_raid = raid_at_mob(o);
        }
        return Some(e);
    }
    if let Some(b) = boats.iter().find(|b| b.id == id) {
        return Some(horizon_world::loot::LootEntity {
            kind: b.entity_type(),
            living: false,
            on_fire: b.fire_ticks > 0,
            position: Some([b.position.x, b.position.y, b.position.z]),
            ..Default::default()
        });
    }
    if let Some(c) = carts.iter().find(|c| c.id == id) {
        return Some(horizon_world::loot::LootEntity {
            kind: c.kind.id().to_owned(),
            living: false,
            on_fire: cart_on_fire(c.id),
            position: Some([c.position.x, c.position.y, c.position.z]),
            ..Default::default()
        });
    }
    None
}

#[cfg(test)]
mod profile_tag_tests {
    use super::{loot_profile_tag, with_selected_item};
    use crate::items::ItemStack;
    use horizon_core::nbt::Tag;
    use horizon_protocol::packets::login::Property;

    /// `NbtPredicate.getEntityTagToCompare`'s player branch: the held
    /// selected stack rides the save as `SelectedItem` in item-codec form;
    /// an empty hand (or no stack) stores nothing.
    #[test]
    fn selected_item_rides_the_player_save_only_when_held() {
        let base = || Tag::compound([("name", Tag::String("Steve".into()))]);
        let held = ItemStack::new("minecraft:iron_sword", 2);
        let tag = with_selected_item(base(), Some(&held));
        assert_eq!(
            tag.get("SelectedItem"),
            Some(&Tag::compound([
                ("id", Tag::String("minecraft:iron_sword".into())),
                ("count", Tag::Int(2)),
            ])),
            "{tag:?}"
        );
        for empty in [
            ItemStack::new("minecraft:air", 1),
            ItemStack::new("minecraft:iron_sword", 0),
        ] {
            let tag = with_selected_item(base(), Some(&empty));
            assert!(tag.get("SelectedItem").is_none(), "empty hand: {tag:?}");
        }
        let tag = with_selected_item(base(), None);
        assert!(tag.get("SelectedItem").is_none(), "{tag:?}");
    }

    /// The captured player-head profile: offline (no properties) it is
    /// name and id alone, exactly as saved before; online the account's
    /// signed `textures` property rides along.
    #[test]
    fn captured_profile_is_exact_offline_and_carries_textures_online() {
        let offline = loot_profile_tag("Steve", Some([1, 2, 3, 4]), &[]);
        assert_eq!(
            offline,
            Tag::compound([
                ("name", Tag::String("Steve".into())),
                ("id", Tag::IntArray(vec![1, 2, 3, 4])),
            ])
        );

        let online = loot_profile_tag(
            "Steve",
            Some([1, 2, 3, 4]),
            &[Property {
                name: "textures".into(),
                value: "skin-value".into(),
                signature: Some("sig".into()),
            }],
        );
        assert_eq!(
            online.get("properties"),
            Some(&Tag::List(vec![Tag::compound([
                ("name", Tag::String("textures".into())),
                ("value", Tag::String("skin-value".into())),
                ("signature", Tag::String("sig".into())),
            ])])),
            "{online:?}"
        );
        assert_eq!(online.get("name"), offline.get("name"));
        assert_eq!(online.get("id"), offline.get("id"));
    }
}

#[cfg(test)]
mod vehicle_loot_tests {
    use super::resolve_vehicle_loot_entity;
    use crate::game::{
        boats::Boat,
        minecarts::{CartKind, Minecart},
    };
    use horizon_client::mobs::{Anim, Brain, Mob, MobType, Part, Species, drops};
    use horizon_core::geometry::Vec3;
    use horizon_world::loot::LootData;
    use std::sync::Arc;

    fn empty_loot_data() -> LootData {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("data/minecraft/loot_table")).unwrap();
        std::fs::write(dir.path().join("items.json"), "{}").unwrap();
        let defaults = horizon_world::item_defaults::read(dir.path()).unwrap();
        LootData::load(
            dir.path(),
            &horizon_world::loot::PackOverlay::NONE,
            &defaults,
        )
        .unwrap()
    }

    fn test_mob_type(id: &str, species: Species, fire_immune: bool) -> Arc<MobType> {
        let mut mob_type = MobType {
            shadow: None,
            id: id.into(),
            species,
            width: 0.6,
            height: 1.95,
            eye_height: 1.74,
            category: "monster".into(),
            max_health: 20.0,
            speed: 0.23,
            flying_speed: 0.02,
            attack_damage: 3.0,
            attack_knockback: 0.0,
            follow_range: 35.0,
            step_height: 0.6,
            armor: 2.0,
            armor_toughness: 0.0,
            knockback_resistance: 0.0,
            jump_strength: 0.42,
            attributes: Default::default(),
            item_stack_limits: Default::default(),
            attribute_bounds: Default::default(),
            gravity: 0.08,
            safe_fall_distance: 3.0,
            fall_damage_multiplier: 1.0,
            water_efficiency: 0.0,
            water_slowdown: 0.8,
            air_speed: 0.02,
            baby_scale: 0.5,
            head_rot_speed: 10.0,
            max_head_x_rot: 40.0,
            max_head_y_rot: 75.0,
            ambient_interval: 80,
            flags: Default::default(),
            model: Arc::new(Part {
                name: "root".into(),
                pose: [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 1.0, 1.0],
                polygons: Vec::new(),
                children: Vec::new(),
            }),
            layers: Default::default(),
            texture: String::new(),
            brain: Brain::Passive,
            anim: Anim::Humanoid { zombie_arms: false },
            sounds: [""; 3],
            sound_overrides: Default::default(),
            food: Default::default(),
            tempt: Default::default(),
            passenger_attachments: Vec::new(),
        };
        mob_type.flags.fire_immune = fire_immune;
        Arc::new(mob_type)
    }

    #[test]
    fn boat_and_chest_raft_vehicles_match_loot_predicates() {
        let mut rider = Mob::new(
            1,
            test_mob_type("minecraft:zombie", Species::Zombie, false),
            Vec3::new(1.0, 64.0, 2.0),
            0.0,
        );
        rider.extra.mount = Some(10);

        let mut boat = Boat::new(10, "oak".into(), Vec3::new(1.0, 64.0, 2.0), 0.0);
        boat.fire_ticks = 40;
        let raft = Boat::new(11, "bamboo".into(), Vec3::new(3.0, 64.0, 4.0), 0.0).with_chest();
        let boats = [boat, raft];

        let vehicle =
            resolve_vehicle_loot_entity(rider.extra.mount, &[], &boats, &[], |_| false, |_| false)
                .expect("boat vehicle should resolve");
        assert_eq!(vehicle.kind, "minecraft:oak_boat");
        assert!(!vehicle.living);
        assert!(vehicle.on_fire);

        let entity = drops::loot_entity(&rider, Some(vehicle));
        let data = empty_loot_data();
        assert!(data.entity_matches(
            &serde_json::json!({
                "minecraft:vehicle": {
                    "minecraft:entity_type": "minecraft:oak_boat",
                    "minecraft:flags": { "is_on_fire": true }
                }
            }),
            Some(&entity),
        ));
        assert!(!data.entity_matches(
            &serde_json::json!({
                "minecraft:vehicle": {
                    "minecraft:entity_type": "minecraft:minecart"
                }
            }),
            Some(&entity),
        ));

        let raft_vehicle =
            resolve_vehicle_loot_entity(Some(11), &[], &boats, &[], |_| false, |_| false)
                .expect("chest raft vehicle should resolve");
        assert_eq!(raft_vehicle.kind, "minecraft:bamboo_chest_raft");
        assert!(!raft_vehicle.living);
        assert!(!raft_vehicle.on_fire);
    }

    #[test]
    fn minecart_vehicle_matches_loot_predicates() {
        let mut rider = Mob::new(
            1,
            test_mob_type("minecraft:zombie", Species::Zombie, false),
            Vec3::new(5.0, 64.0, -3.0),
            0.0,
        );
        rider.extra.mount = Some(20);

        let carts = [
            Minecart::new(20, CartKind::Rideable, Vec3::new(5.0, 64.0, -3.0)),
            Minecart::new(21, CartKind::Chest, Vec3::new(6.0, 64.0, -3.0)),
        ];

        let vehicle = resolve_vehicle_loot_entity(
            rider.extra.mount,
            &[],
            &[],
            &carts,
            |id| id == 20,
            |_| false,
        )
        .expect("minecart vehicle should resolve");
        assert_eq!(vehicle.kind, "minecraft:minecart");
        assert!(!vehicle.living);
        assert!(vehicle.on_fire);

        let entity = drops::loot_entity(&rider, Some(vehicle));
        let data = empty_loot_data();
        assert!(data.entity_matches(
            &serde_json::json!({
                "minecraft:vehicle": {
                    "minecraft:entity_type": "minecraft:minecart",
                    "minecraft:flags": { "is_on_fire": true }
                }
            }),
            Some(&entity),
        ));

        let chest_cart =
            resolve_vehicle_loot_entity(Some(21), &[], &[], &carts, |id| id == 20, |_| false)
                .expect("chest minecart should resolve");
        assert_eq!(chest_cart.kind, "minecraft:chest_minecart");
        assert!(!chest_cart.living);
        assert!(!chest_cart.on_fire);
    }

    #[test]
    fn mob_mount_and_unmounted_cases_resolve_consistently() {
        let mut mount = Mob::new(
            30,
            test_mob_type("minecraft:chicken", Species::Chicken, false),
            Vec3::new(0.0, 64.0, 0.0),
            0.0,
        );
        mount.fire_ticks = 20;
        let mobs = [mount];

        let vehicle = resolve_vehicle_loot_entity(Some(30), &mobs, &[], &[], |_| false, |_| false)
            .expect("mob mount should resolve");
        assert_eq!(vehicle.kind, "minecraft:chicken");
        assert!(vehicle.living);
        assert!(vehicle.on_fire);

        assert!(resolve_vehicle_loot_entity(None, &mobs, &[], &[], |_| false, |_| false).is_none());
    }

    /// Boat and cart vehicles carry their saves (`to_nbt` minus `id`) as
    /// the vehicle a `copy_custom_data` copies from: a loaded field on the
    /// boat/cart rides its raw compound into the copy.
    #[test]
    fn boat_and_cart_vehicles_carry_their_saves() {
        use super::{boat_loot_nbt, cart_loot_nbt};
        use horizon_core::random::LegacyRandom;

        let dir = tempfile::tempdir().unwrap();
        let tables = dir.path().join("data/minecraft/loot_table/test");
        std::fs::create_dir_all(&tables).unwrap();
        std::fs::write(dir.path().join("items.json"), "{}").unwrap();
        std::fs::write(
            tables.join("vehicle_copy.json"),
            r#"{"pools":[{"rolls":1,"entries":[{"type":"minecraft:item","name":"minecraft:stick",
                "modifier":{"type":"minecraft:copy_custom_data",
                 "source":{"type":"minecraft:context","target":"vehicle"},
                 "ops":[{"source":"marker","target":"copied","op":"replace"}]}}]}]}"#,
        )
        .unwrap();
        let defaults = horizon_world::item_defaults::read(dir.path()).unwrap();
        let data = LootData::load(
            dir.path(),
            &horizon_world::loot::PackOverlay::NONE,
            &defaults,
        )
        .unwrap();

        let (raw, _) = horizon_core::nbt::parse_snbt("{marker:{x:1}}").unwrap();
        let copies = |vehicle: horizon_world::loot::LootEntity| {
            let rider = Mob::new(
                1,
                test_mob_type("minecraft:zombie", Species::Zombie, false),
                Vec3::new(1.0, 64.0, 2.0),
                0.0,
            );
            let entity = drops::loot_entity(&rider, Some(vehicle));
            let params = horizon_world::loot::EntityLootParams {
                this: entity,
                ..Default::default()
            };
            let items =
                data.roll_entity("minecraft:test/vehicle_copy", &mut LegacyRandom::new(1), &params);
            let tag = items[0]
                .components
                .iter()
                .rev()
                .find(|(k, _)| k == "minecraft:custom_data")
                .and_then(|(_, v)| v.clone())
                .expect("custom_data copied from the vehicle");
            horizon_core::json_nbt::tag_to_json(&tag).unwrap()
        };

        let boat = Boat::new(10, "oak".into(), Vec3::new(1.0, 64.0, 2.0), 0.0);
        let nbt = boat_loot_nbt(&boat, Some([1, 2, 3, 4]), Some(&raw)).expect("boat save");
        assert!(nbt.get("id").is_none(), "saveWithoutId: {nbt:?}");
        assert_eq!(copies(horizon_world::loot::LootEntity {
            kind: boat.entity_type(),
            living: false,
            nbt: Some(nbt),
            ..Default::default()
        }), serde_json::json!({"copied": {"x": 1}}));
        assert!(
            boat_loot_nbt(&boat, None, Some(&raw)).is_none(),
            "no recorded UUID, no save"
        );

        let cart = Minecart::new(20, CartKind::Rideable, Vec3::new(5.0, 64.0, -3.0));
        let nbt = cart_loot_nbt(&cart, Some([5, 6, 7, 8]), Some(&raw)).expect("cart save");
        assert!(nbt.get("id").is_none(), "saveWithoutId: {nbt:?}");
        assert_eq!(copies(horizon_world::loot::LootEntity {
            kind: cart.kind.id().to_owned(),
            living: false,
            nbt: Some(nbt),
            ..Default::default()
        }), serde_json::json!({"copied": {"x": 1}}));
        assert!(
            cart_loot_nbt(&cart, None, Some(&raw)).is_none(),
            "no recorded UUID, no save"
        );
    }
}
