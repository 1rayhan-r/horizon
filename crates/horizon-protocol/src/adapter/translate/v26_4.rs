//! 26.4 to 26.4.1: `ServerboundSetGameRulePacket` names a rule by its registry id (it was an identifier) and
//! caps the entries at 256 and a value at 64 characters. Nothing else on the wire changed (the packet
//! reports, registries and every network class were compared).
use crate::{
    Result,
    buf::{Codec, Reader, Writer},
    packets::play::{GameRuleId, SetGameRuleEntry},
};

/// A 26.4.1 set-game-rule body as a 26.4 server reads it: identifiers, not ids.
pub(crate) fn game_rule_down(payload: &[u8]) -> Result<Vec<u8>> {
    let mut r = Reader::new(payload);
    let count = r.varint()?;
    let mut w = Writer::new();
    w.varint(count);
    for _ in 0..count {
        let name = GameRuleId::read(&mut r)?;
        let value = r.string(32767)?;
        crate::buf::Ident::write(&name, &mut w);
        w.string(&value);
    }
    Ok(w.data)
}

/// A 26.4 client's set-game-rule body as 26.4.1 reads it. A rule outside the vanilla registry keeps its
/// identifier behind the escape id; an entry whose value is over the new 64 characters is dropped, as the
/// new server would refuse it.
pub(crate) fn game_rule_up(payload: &[u8]) -> Result<Vec<u8>> {
    let mut r = Reader::new(payload);
    let count = r.varint()?;
    let mut kept = Vec::new();
    for _ in 0..count {
        let name = crate::buf::Ident::read(&mut r)?;
        let value = r.string(32767)?;
        if value.chars().count() <= 64
            && kept.len() < crate::packets::play::MAX_SET_GAME_RULE_ENTRIES
        {
            kept.push(SetGameRuleEntry { name, value });
        }
    }
    let mut w = Writer::new();
    w.varint(kept.len() as i32);
    for entry in &kept {
        GameRuleId::write(&entry.name, &mut w);
        w.string(&entry.value);
    }
    Ok(w.data)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        State,
        adapter::{ServerVersion, session::Session, translate},
        ids,
    };

    const BY_ID: &[u8] = b"\x02\x12\x04true\x3b\x0amymod:rule\x011";
    const BY_NAME: &[u8] = b"\x02\x18minecraft:keep_inventory\x04true\x0amymod:rule\x011";

    #[test]
    fn a_26_4_server_is_sent_the_rule_by_identifier() {
        assert_eq!(game_rule_down(BY_ID).unwrap(), BY_NAME);
        let session = Session::new(ServerVersion::V26_4);
        let (id, body) = translate::serverbound(
            &session,
            State::Play,
            ids::play::serverbound::SET_GAME_RULE,
            BY_ID,
        )
        .unwrap()
        .unwrap();
        assert_eq!(id, ids::play::serverbound::SET_GAME_RULE);
        assert_eq!(body, BY_NAME);
    }

    #[test]
    fn a_26_4_client_rule_by_identifier_reaches_the_new_server_by_id() {
        assert_eq!(game_rule_up(BY_NAME).unwrap(), BY_ID);
        let long = format!("\x01\x18minecraft:keep_inventory\x41{}", "x".repeat(65));
        assert_eq!(game_rule_up(long.as_bytes()).unwrap(), b"\x00");
    }
}
