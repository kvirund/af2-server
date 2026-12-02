//! Bases, locations and the global map.

use std::collections::BTreeMap;

use anyhow::Result;
use chrono::Local;

use super::{Conn, Outcome, Player, Session, active, character, quests};
use crate::afc::{AfcMessage, AfcWriter};
use crate::config::{BaseSettings, Settings};
use crate::messages as msg;

const ANY_LEVEL: i32 = 1000;
const OPTION_RECORD_LEN: usize = 12;
/// Every base lists this location: the base itself.
pub(super) const BASE_LOCATION: i32 = 0;

/// Case 145: the catalogue of bases, read until the payload ends.
pub async fn send_base_list(conn: &Conn) -> Result<()> {
    let mut w = AfcWriter::new();
    for id in conn.world.settings.bases.keys() {
        w.int32(*id).int32(0).int32(0).int32(0).int32(0).boolean(true).int32(0).int32(0);
    }
    conn.send(msg::BASE_LIST, w.finish()).await
}

/// Case 150: one base and its locations.
pub async fn send_base_details(conn: &Conn, base: i32) -> Result<()> {
    let Some(info) = conn.world.settings.bases.get(&base) else {
        anyhow::bail!("settings.json has no base {base}");
    };
    let mut w = AfcWriter::new();
    w.int32(base).boolean(true).int32(0).int32(0).int32(0).boolean(true);
    w.date_time(Local::now().naive_local());
    w.int32(info.locations.len() as i32);
    for location in &info.locations {
        w.int32(base).int32(*location);
        w.int32(0).int32(0).int32(0); // unknown, map x, map y
        w.boolean(true).boolean(true).int32(0).int32(0);
    }
    conn.send(msg::BASE_DETAILS, w.finish()).await
}

/// Case 160 with location 0: puts the client on a base and loads its scene.
///
/// 151 only loads the scene; the base the client thinks it is on it takes from
/// 157 and 160 and from nowhere else. So 151 alone leaves whatever base the
/// client already had — after a login that is the one it kept from before, and
/// the character stood in Убежище while the server had it on Пустошь, with one
/// base's map over the other's scene (ticket #4).
pub(super) async fn load_base(conn: &Conn, base: i32) -> Result<()> {
    let mut w = AfcWriter::new();
    w.int32(base).int32(BASE_LOCATION).int32(0).int32(0);
    conn.send(msg::GO_TO_LOCATION, w.finish()).await
}

/// Puts the client where the character was left: on the base, or standing at
/// one of its locations, the way an arrival from the map does it (158 and then
/// 160). Ticket #4: coming back landed everyone on the base while the map
/// opened on the location they had been fishing at.
pub(super) async fn load_where_left(conn: &Conn, base: i32, location: i32) -> Result<()> {
    if location == BASE_LOCATION {
        return load_base(conn, base).await;
    }
    let mut w = AfcWriter::new();
    w.int32(0);
    conn.send(msg::SPAWN_POINT, w.finish()).await?;
    let mut w = AfcWriter::new();
    w.int32(base).int32(location).int32(0).int32(0);
    conn.send(msg::GO_TO_LOCATION, w.finish()).await
}

fn destination<'a>(conn: &'a Conn, base: i32, location: i32) -> Option<&'a BaseSettings> {
    conn.world.settings.bases.get(&base).filter(|info| info.locations.contains(&location))
}

/// A place the map offers: not the boat's location, which only the boat reaches.
fn on_map(conn: &Conn, base: i32, location: i32) -> Option<&BaseSettings> {
    destination(conn, base, location).filter(|_| !quests::closed_on_map(&conn.world.settings.quests, base, location))
}

fn level_allows(conn: &Conn, info: &BaseSettings, player: &Player) -> bool {
    !conn.world.settings.travel.enforce_levels || player.data.level >= info.min_level
}

/// Client: int base, int location, int point. 138 walks there; 137 arrives from
/// the global map and pays the fare.
pub async fn go(session: &mut Session, message: &AfcMessage) -> Result<Outcome> {
    let mut r = message.reader();
    let (base, location, point) = (r.int32()?, r.int32()?, r.int32()?);
    let player = active(&mut session.player)?;
    let conn = &session.conn;

    let Some(info) = on_map(conn, base, location) else {
        conn.log(&format!("   travel to base {base} location {location}: unknown destination or only by boat"));
        return Ok(Outcome::Unanswered);
    };
    if !level_allows(conn, info, player) {
        conn.log(&format!("   travel to base {base} needs level {}, have {}", info.min_level, player.data.level));
        return Ok(Outcome::Unanswered);
    }

    let cost = info.travel_cost;
    if message.id == msg::TRAVEL_ARRIVE && cost > 0 && player.data.money >= cost {
        player.data.money -= cost;
        conn.save(player).await?;
        character::send_money(conn, player, -cost).await?;
        conn.log(&format!("   -> 21 travel to base {base} cost {cost}"));
    }

    // 150 for every arrival, the starting base included: it carries the base's
    // locations, which the client needs before it loads one, and it resets the
    // location the client thinks it is at. Skipping it for the starting base
    // left the map showing another base's locations (ticket #4). The base
    // itself the client takes from the 160 below.
    send_base_details(conn, base).await?;

    moved_to(player, base, location);
    player.shown_points = None;
    conn.save(player).await?;

    let mut w = AfcWriter::new();
    w.int32(point);
    conn.send(msg::SPAWN_POINT, w.finish()).await?;

    let mut w = AfcWriter::new();
    w.int32(base).int32(location).int32(0).int32(0);
    conn.send(msg::GO_TO_LOCATION, w.finish()).await?;
    conn.log(&format!("   -> 158, 160 travel to base {base} location {location} point {point}"));
    Ok(Outcome::Answered)
}

/// Moves the character without asking the client first (trip items). Location
/// 0 is the base itself: 150 and 160 as from the map's button; any other goes
/// as an arrival, 158 and 160, at spawn point 0, which the client sends itself.
pub async fn teleport(conn: &Conn, player: &mut Player, base: i32, location: i32) -> Result<()> {
    if location != BASE_LOCATION && destination(conn, base, location).is_none() {
        conn.log(&format!("   trip to base {base} location {location}: unknown destination"));
        return Ok(());
    }
    moved_to(player, base, location);
    player.shown_points = None;
    conn.save(player).await?;
    send_base_details(conn, base).await?;
    if location == BASE_LOCATION {
        load_base(conn, base).await?;
        conn.log(&format!("   -> 150, 160 trip to base {base}"));
        return Ok(());
    }
    let mut w = AfcWriter::new();
    w.int32(0);
    conn.send(msg::SPAWN_POINT, w.finish()).await?;
    let mut w = AfcWriter::new();
    w.int32(base).int32(location).int32(0).int32(0);
    conn.send(msg::GO_TO_LOCATION, w.finish()).await?;
    conn.log(&format!("   -> 150, 158, 160 trip to base {base} location {location}"));
    Ok(())
}

/// Client 139: int base, int location, int point, from a zone on the edge of
/// a location that leads into the next one in the same scene (Мост to Склон).
/// Case 157 back moves the client there without loading the scene again; it
/// shows the location's name and answers 1007.
pub async fn walk_on(session: &mut Session, message: &AfcMessage) -> Result<Outcome> {
    let mut r = message.reader();
    let (base, location) = (r.int32()?, r.int32()?);
    let player = active(&mut session.player)?;
    let conn = &session.conn;
    let Some(info) = destination(conn, base, location) else {
        conn.log(&format!("   walk on to base {base} location {location}: unknown destination"));
        return Ok(Outcome::Unanswered);
    };
    if !level_allows(conn, info, player) {
        conn.log(&format!("   walk on to base {base} needs level {}, have {}", info.min_level, player.data.level));
        return Ok(Outcome::Unanswered);
    }
    moved_to(player, base, location);
    conn.save(player).await?;

    let mut w = AfcWriter::new();
    w.int32(base).int32(location).int32(0).int32(0);
    conn.send(msg::WALKED_ON, w.finish()).await?;
    conn.log(&format!("   -> 157 walked on to base {base} location {location}"));
    Ok(Outcome::Answered)
}

/// Where the character now is, for this session and for the next login: both
/// the base and the location go into the character, so that logging out on
/// Пустоши comes back on Пустоши and logging out at a fishing spot comes back
/// at that spot (ticket #4). Death resets the location to the base itself.
fn moved_to(player: &mut Player, base: i32, location: i32) {
    player.base = base;
    player.location = location;
    player.data.base = base;
    player.data.location = location;
    // The client blanks the panel's radiation and aggressive environment when
    // it loads the new place, so they have to be said again even when they have
    // not changed — two points of the same base read the same, and the panel
    // stayed at zero until the next login (ticket #11).
    player.environment = None;
}

/// The base the character is at; one who has been nowhere starts on the
/// starting base.
pub(super) fn current_base(settings: &Settings, player: &Player) -> i32 {
    base_at(&settings.bases, settings.character.start_base, player.base, player.location)
}

/// The location of that base to come back to, 0 being the base itself: the one
/// the character was left at, as long as the base still lists it.
pub(super) fn current_location(settings: &Settings, base: i32, location: i32) -> i32 {
    let listed = settings.bases.get(&base).is_some_and(|info| info.locations.contains(&location));
    if listed { location } else { BASE_LOCATION }
}

/// The base a character is at: the one their location belongs to, else the one
/// they last went to, else where everyone starts. On a base the location is 0
/// and names no base, so only the character knows which one it is.
fn base_at(bases: &BTreeMap<i32, BaseSettings>, start_base: i32, base: i32, location: i32) -> i32 {
    base_of(bases, location).or((base != 0).then_some(base)).unwrap_or(start_base)
}

/// Which base a fishing location belongs to.
pub(super) fn base_of(bases: &BTreeMap<i32, BaseSettings>, location: i32) -> Option<i32> {
    if location == BASE_LOCATION {
        return None;
    }
    bases.iter().find(|(_, info)| info.locations.contains(&location)).map(|(id, _)| *id)
}

/// Client: int 0, from the map's button for the player's own base. Reply: case
/// 150, which also resets the client's current location, then 160 to stand on
/// the base and load it.
pub async fn return_to_base(session: &mut Session) -> Result<Outcome> {
    let player = active(&mut session.player)?;
    let conn = &session.conn;
    let settings = &conn.world.settings;

    // Standing on a base already, the location is 0 and names no base, so the
    // base the character is at has to come from the character. Reaching for the
    // starting base here sent everyone to Убежище from every other base.
    let base = current_base(settings, player);
    moved_to(player, base, BASE_LOCATION);
    player.shown_points = None;
    conn.save(player).await?;
    send_base_details(conn, base).await?;
    load_base(conn, base).await?;
    conn.log(&format!("   -> 150, 160 back to base {base}"));
    Ok(Outcome::Answered)
}

/// Client: triples of base, location, point. Reply case 134: until the end,
/// int base, int location, int min level, int max level, 3 x double cost (item,
/// count, money). The client then loads the global map.
pub async fn options(session: &mut Session, message: &AfcMessage) -> Result<Outcome> {
    let conn = &session.conn;
    let enforce = conn.world.settings.travel.enforce_levels;
    let mut r = message.reader();
    let mut w = AfcWriter::new();
    let mut count = 0;

    while r.remaining() >= OPTION_RECORD_LEN {
        let (base, location) = (r.int32()?, r.int32()?);
        r.int32()?;
        if let Some(info) = on_map(conn, base, location) {
            w.int32(base).int32(location);
            w.int32(if enforce { info.min_level } else { 0 }).int32(ANY_LEVEL);
            w.double(0.0).double(0.0).double(info.travel_cost as f64);
            count += 1;
        }
    }

    if count == 0 {
        conn.log("   134: no known destination in the request");
        return Ok(Outcome::Unanswered);
    }
    conn.send(msg::TRAVEL_OPTIONS, w.finish()).await?;
    conn.log(&format!("   -> 134 map with {count} destination(s)"));
    Ok(Outcome::Answered)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::game::probe::{self, Probe};
    use crate::storage::CharacterData;

    /// Пустошь, which is not the base everyone starts at.
    const AWAY: i32 = 3;

    /// The map's own button for «на базу»: back to the base the character is
    /// at, not to the one everyone starts at, and the client is told which one
    /// (ticket #4).
    #[tokio::test]
    async fn the_map_button_brings_the_character_back_to_its_own_base() {
        let mut game = Probe::new().await;
        game.enter(CharacterData { level: 10, base: AWAY, ..Default::default() }).await;
        game.sent();

        assert_eq!(game.client(msg::BASE_LIST, Vec::new()).await, Outcome::Answered);
        let sent = game.sent();
        assert_eq!(probe::ids(&sent), vec![msg::BASE_DETAILS, msg::GO_TO_LOCATION]);
        assert_eq!(probe::ints(&sent, msg::GO_TO_LOCATION, 2), [AWAY, BASE_LOCATION]);
    }

    /// A trip item, and the way back from death, both go through `teleport`.
    #[tokio::test]
    async fn a_trip_to_a_base_says_which_base_and_a_trip_to_the_water_names_the_location() {
        let mut game = Probe::new().await;
        game.enter(CharacterData { level: 10, base: AWAY, ..Default::default() }).await;
        game.sent();

        let player = game.session.player.as_mut().expect("in the game");
        let conn = &game.session.conn;
        teleport(conn, player, 1, BASE_LOCATION).await.unwrap();
        let sent = game.sent();
        assert_eq!(probe::ids(&sent), vec![msg::BASE_DETAILS, msg::GO_TO_LOCATION]);
        assert_eq!(probe::ints(&sent, msg::GO_TO_LOCATION, 2), [1, BASE_LOCATION]);

        let player = game.session.player.as_mut().expect("in the game");
        let conn = &game.session.conn;
        teleport(conn, player, 4, 44).await.unwrap();
        let sent = game.sent();
        assert_eq!(probe::ids(&sent), vec![msg::BASE_DETAILS, msg::SPAWN_POINT, msg::GO_TO_LOCATION]);
        assert_eq!(probe::ints(&sent, msg::GO_TO_LOCATION, 2), [4, 44]);
    }

    /// Ticket #11: the panel's radiation and aggressive environment are only
    /// sent when they change, and two points of one base read the same, so a
    /// trip between them left the panel at zero until the next login. The move
    /// itself has to forget what was last shown.
    #[tokio::test]
    async fn a_trip_says_the_environment_again_even_where_it_reads_the_same() {
        use crate::game::vitals;
        use std::time::{Duration, Instant};

        // Two fishing points of Пустошь, which read the same at any hour.
        const ONE: i32 = 31;
        const ANOTHER: i32 = 32;

        let mut game = Probe::new().await;
        game.enter(CharacterData { level: 10, base: AWAY, location: ONE, ..Default::default() }).await;

        // The first tick of a session says it; the second has nothing to say.
        async fn ticked(game: &mut Probe) -> bool {
            game.session.player.as_mut().expect("in the game").last_tick = Instant::now() - Duration::from_secs(600);
            vitals::tick(&mut game.session).await.unwrap();
            probe::ids(&game.sent()).contains(&msg::WEATHER)
        }
        assert!(ticked(&mut game).await, "the panel is told where the character stands");
        assert!(!ticked(&mut game).await, "and not told again for nothing");

        let player = game.session.player.as_mut().expect("in the game");
        let conn = &game.session.conn;
        teleport(conn, player, AWAY, ANOTHER).await.unwrap();
        game.sent();
        assert!(ticked(&mut game).await, "but told again after a trip, same numbers or not");
    }

    fn base(locations: Vec<i32>) -> BaseSettings {
        BaseSettings { name: String::new(), min_level: 1, travel_cost: 0, locations }
    }

    #[test]
    fn a_location_leads_back_to_its_own_base() {
        let bases = BTreeMap::from([(1, base(vec![0, 1, 2])), (2, base(vec![0, 21]))]);
        assert_eq!(base_of(&bases, 21), Some(2));
        assert_eq!(base_of(&bases, BASE_LOCATION), None);
        assert_eq!(base_of(&bases, 99), None);
    }

    #[test]
    fn standing_on_a_base_the_character_says_which_one() {
        let bases = BTreeMap::from([(1, base(vec![0, 1, 2])), (6, base(vec![0, 61, 63]))]);
        // On the water the location names the base, whatever the character says.
        assert_eq!(base_at(&bases, 1, 1, 63), 6);
        // On a base the location is 0, and only the character knows which one.
        assert_eq!(base_at(&bases, 1, 6, BASE_LOCATION), 6);
        assert_eq!(base_at(&bases, 1, 1, BASE_LOCATION), 1);
        // A character who has been nowhere yet starts where everyone starts.
        assert_eq!(base_at(&bases, 1, 0, BASE_LOCATION), 1);
    }
}
