//! Прикормка: the balls a fisherman throws to feed a spot.
//!
//! C→S 1112 (`Fisherman.dropPrikormEvnt` and the two feeder casts): long
//! прикорм item, long кормушка item (0 when the ball is thrown by hand from a
//! float rod), then the landing point as three doubles — the same world space
//! as the bait's own position in 1120. The reply is case 1112 with one float,
//! the balls lying at that spot; the release client only logs it.
//!
//! What a ball does is from the update that brought groundbait in («Добавлена
//! возможность создания и использования прикормки для донных и поплавочных
//! снастей»): one package gives 30 balls of 100 g; with a float rod one throw
//! always costs one ball, with a bottom rod every cast spends from the feeder
//! and a recast inside the first minute costs less; a ball lives from fifteen
//! minutes to half an hour and works three metres around. A guide adds that the
//! spot stays fed while the fisherman is in the game and on that base, and that
//! the effect weakens with time — so these are kept for the session only, each
//! ball fading out on its own. How much a ball helps is invented: the guides say
//! only that the bite falls off and another ball brings it back.
//!
//! The mixes carry `<klevprop>` triples `kind/id/value`: kind 3 is a bait
//! template (the ready «Прикорм „Линь“» names «Кусочки моллюска», which is what
//! a player saw in its tooltip as «+1 кусочки моллюска») and kind 2 a fish
//! species. Kind 1 (ids 1, 4 and 20 on the dry mixes) is some grouping of fish
//! the server does not know, and is passed over.

use anyhow::Result;

use super::{Outcome, Session, active, chat, inventory, travel, vitals};
use crate::afc::{AfcMessage, AfcWriter};
use crate::config::{Catalog, GroundbaitSettings};
use crate::messages as msg;

const SPECIES_PROP: i32 = 2;
const BAIT_PROP: i32 = 3;

/// One ball in the water, fading out where it fell.
#[derive(Debug, Clone, PartialEq)]
pub struct Ball {
    pub base: i32,
    pub location: i32,
    /// Where it fell, in the client's own metres.
    pub x: f64,
    pub z: f64,
    pub thrown_at: i64,
    pub until: i64,
    /// The mix it was made of, for its `klevprop`.
    pub template: i32,
}

/// What the balls at a cast's spot come to.
#[derive(Debug, PartialEq)]
pub struct Fed {
    /// What the bite chance is multiplied by; 1.0 when nothing is fed here.
    pub factor: f64,
    /// Species the mixes name: they come to the spot more readily.
    pub species: Vec<i32>,
    /// Baits the mixes name: that bait bites better here.
    pub baits: Vec<i32>,
}

impl Fed {
    pub fn nothing() -> Self {
        Self { factor: 1.0, species: Vec::new(), baits: Vec::new() }
    }
}

/// The `klevprop` triples of a mix: kind, id, value.
fn klevprop(xml: &str) -> Vec<(i32, i32, i32)> {
    let Some(list) = xml.split_once("<klevprop>").and_then(|(_, rest)| rest.split_once("</klevprop>")) else {
        return Vec::new();
    };
    list.0
        .split(',')
        .filter_map(|triple| {
            let mut parts = triple.split('/').map(|part| part.trim().parse::<i32>().ok());
            Some((parts.next()??, parts.next()??, parts.next()??))
        })
        .collect()
}

/// How much of a ball's work is left: all of it where it falls, none at its end.
fn freshness(ball: &Ball, now: i64) -> f64 {
    let life = (ball.until - ball.thrown_at).max(1) as f64;
    ((ball.until - now) as f64 / life).clamp(0.0, 1.0)
}

/// What is fed at this spot: the balls within the radius, each counting for
/// what is left of it. `species` and `baits` come from their mixes.
pub fn fed_at(
    settings: &GroundbaitSettings,
    catalog: &Catalog,
    balls: &[Ball],
    base: i32,
    location: i32,
    at: (f64, f64),
    now: i64,
) -> Fed {
    let mut fed = Fed::nothing();
    let mut share = 0.0;
    for ball in balls.iter().filter(|ball| ball.base == base && ball.location == location) {
        let (dx, dz) = (ball.x - at.0, ball.z - at.1);
        if dx * dx + dz * dz > settings.radius_meters * settings.radius_meters {
            continue;
        }
        let left = freshness(ball, now);
        if left <= 0.0 {
            continue;
        }
        share += settings.bonus_per_ball * left;
        let xml = catalog.get(ball.template).map(|item| item.xml.as_str()).unwrap_or_default();
        for (kind, id, _) in klevprop(xml) {
            match kind {
                SPECIES_PROP => fed.species.push(id),
                BAIT_PROP => fed.baits.push(id),
                _ => {}
            }
        }
    }
    fed.factor = 1.0 + share.min(settings.max_bonus);
    fed.species.sort_unstable();
    fed.species.dedup();
    fed.baits.sort_unstable();
    fed.baits.dedup();
    fed
}

/// Balls a cast spends: one by hand, and from a feeder as many as it holds,
/// fewer when the spot was fed moments ago («если перезаброс кормушки
/// осуществляется в течении первой минуты, расход прикорма уменьшен»).
fn spent(settings: &GroundbaitSettings, by_feeder: bool, since_last: Option<i64>) -> i32 {
    if !by_feeder {
        return 1;
    }
    match since_last {
        Some(seconds) if seconds < settings.recharge_seconds => 1,
        _ => settings.feeder_balls.max(1),
    }
}

/// Client 1112: long прикорм item, long кормушка item, three doubles.
pub async fn thrown(session: &mut Session, message: &AfcMessage) -> Result<Outcome> {
    let mut r = message.reader();
    let (mix_id, feeder_id) = (r.int64()?, r.int64()?);
    let (x, _y, z) = (r.double()?, r.double()?, r.double()?);

    let player = active(&mut session.player)?;
    let conn = &session.conn;
    let settings = &conn.world.settings.groundbait;
    vitals::keep_busy(player);

    let Some(mix) = player.data.items.iter().find(|item| item.id == mix_id).map(|item| item.template) else {
        conn.log(&format!("   1112: character has no item {mix_id}"));
        return Ok(Outcome::Unanswered);
    };
    let kind = conn.world.catalog.get(mix).map_or(0, |item| item.kind);
    if !settings.kinds.contains(&kind) {
        conn.log(&format!("   1112: item {mix} is of kind {kind}, not прикорм"));
        return Ok(Outcome::Unanswered);
    }

    let now = chrono::Utc::now().timestamp();
    let base = travel::current_base(&conn.world.settings, player);
    let location = player.location;
    player.fed.retain(|ball| ball.until > now);
    let since_last = player
        .fed
        .iter()
        .filter(|ball| ball.base == base && ball.location == location)
        .map(|ball| now - ball.thrown_at)
        .min();
    let balls = spent(settings, feeder_id != 0, since_last);
    let minutes = settings.minutes.max(1);
    for _ in 0..balls {
        player.fed.push(Ball { base, location, x, z, thrown_at: now, until: now + minutes * 60, template: mix });
    }
    // The oldest go first if someone feeds all day long.
    let most = settings.most_balls.max(1);
    if player.fed.len() > most {
        player.fed.drain(..player.fed.len() - most);
    }
    inventory::use_up(conn, player, mix_id, balls).await?;

    let here = balls_at(&player.fed, base, location, now);
    let mut w = AfcWriter::new();
    w.single(here as f32);
    conn.send(msg::GROUNDBAIT, w.finish()).await?;
    conn.log(&format!("   -> 1112 fed base {base} location {location}: {balls} ball(s) of {mix}, {here} at this spot"));
    if since_last.is_none() {
        chat::system(conn, "Место прикормлено.").await?;
    }
    Ok(Outcome::Answered)
}

/// The balls still working at a spot, whatever mix they are.
pub fn balls_at(balls: &[Ball], base: i32, location: i32, now: i64) -> usize {
    balls.iter().filter(|ball| ball.base == base && ball.location == location && ball.until > now).count()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::CatalogItem;
    use crate::game::probe::{self, Probe};
    use crate::storage::{CharacterData, ItemEntry};

    fn settings() -> GroundbaitSettings {
        GroundbaitSettings::default()
    }

    /// Прикорм «Универсальный», as `data/items.json` has it: a stack of ready
    /// balls, one of them a use.
    fn ready_mix() -> CatalogItem {
        let xml = r#"<wpn_add><base><wtype>38</wtype><defDur>1</defDur><weight>100</weight></base></wpn_add>"#;
        CatalogItem {
            id: 1491,
            kind: 38,
            durability: 1.0,
            stacks: true,
            max_count: 30,
            wears: true,
            wear: 1.0,
            xml: xml.to_owned(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn a_thrown_ball_feeds_the_spot_and_leaves_the_stack_shorter() {
        let mut game = Probe::with_catalog(vec![ready_mix()]).await;
        let stack = ItemEntry { id: 7, bag: 7, cell: 0, count: 3, durability: 1.0, template: 1491, param: 0, parts: [0; 4] };
        game.enter(CharacterData { level: 10, base: 1, items: vec![stack], ..Default::default() }).await;
        game.sent();

        // Thrown by hand from a float rod: the feeder item is 0.
        let mut w = AfcWriter::new();
        w.int64(7).int64(0).double(1.0).double(0.5).double(2.0);
        assert_eq!(thrown(&mut game.session, &AfcMessage { op: 1, id: msg::GROUNDBAIT, counter: 0, checksum: 0, payload: w.finish() }).await.unwrap(), Outcome::Answered);

        // The reply says what lies there now.
        let sent = game.sent();
        assert_eq!(probe::singles(&sent, msg::GROUNDBAIT, 1), [1.0]);

        let player = game.session.player.as_ref().expect("in the game");
        // One ball where it fell, and one taken out of the stack.
        assert_eq!(player.fed.len(), 1);
        assert_eq!((player.fed[0].x, player.fed[0].z), (1.0, 2.0));
        assert_eq!((player.fed[0].base, player.fed[0].location), (1, 0));
        assert_eq!(player.data.items[0].count, 2);
    }

    fn ball(x: f64, z: f64, thrown_at: i64, until: i64, template: i32) -> Ball {
        Ball { base: 1, location: 2, x, z, thrown_at, until, template }
    }

    #[test]
    fn the_triples_of_a_mix_name_species_and_baits() {
        // Прикорм «Карп», as the client's own table has it.
        let carp = "<wpn_add><addoptions><klevprop>1/20/1,1/1/1,1/4/1,2/39/2,2/412/2</klevprop></addoptions><base /></wpn_add>";
        assert_eq!(klevprop(carp), vec![(1, 20, 1), (1, 1, 1), (1, 4, 1), (2, 39, 2), (2, 412, 2)]);
        // The ready «Прикорм „Линь“» names a bait: «+1 кусочки моллюска».
        let tench = "<wpn_add><addoptions><klevprop>3/1052/1</klevprop></addoptions><base /></wpn_add>";
        assert_eq!(klevprop(tench), vec![(3, 1052, 1)]);
        assert!(klevprop("<wpn_add><base /></wpn_add>").is_empty());
    }

    #[test]
    fn balls_help_where_they_fell_while_they_last() {
        let set = settings();
        let mix = CatalogItem {
            id: 1459,
            kind: 38,
            xml: "<wpn_add><addoptions><klevprop>3/1052/1,2/54/2</klevprop></addoptions><base /></wpn_add>".to_owned(),
            ..Default::default()
        };
        let catalog = Catalog::new(vec![mix]);
        let now = 1_000_000;
        let life = set.minutes * 60;
        let fresh = ball(0.0, 0.0, now, now + life, 1459);

        // Right on the spot: the whole bonus of one ball, and what it names.
        let fed = fed_at(&set, &catalog, std::slice::from_ref(&fresh), 1, 2, (0.0, 0.0), now);
        assert_eq!(fed.factor, 1.0 + set.bonus_per_ball);
        assert_eq!((fed.baits, fed.species), (vec![1052], vec![54]));

        // Further off than the radius, at another location, or run out: nothing.
        let far = (set.radius_meters + 0.5, 0.0);
        assert_eq!(fed_at(&set, &catalog, std::slice::from_ref(&fresh), 1, 2, far, now), Fed::nothing());
        assert_eq!(fed_at(&set, &catalog, std::slice::from_ref(&fresh), 1, 3, (0.0, 0.0), now), Fed::nothing());
        assert_eq!(fed_at(&set, &catalog, std::slice::from_ref(&fresh), 1, 2, (0.0, 0.0), now + life), Fed::nothing());

        // Half way through its life a ball works half as well, and balls add
        // up only to the cap.
        let half = fed_at(&set, &catalog, std::slice::from_ref(&fresh), 1, 2, (0.0, 0.0), now + life / 2);
        assert!((half.factor - (1.0 + set.bonus_per_ball / 2.0)).abs() < 1e-9);
        let many: Vec<Ball> = (0..30).map(|_| fresh.clone()).collect();
        assert_eq!(fed_at(&set, &catalog, &many, 1, 2, (0.0, 0.0), now).factor, 1.0 + set.max_bonus);
    }

    #[test]
    fn a_hand_throw_costs_one_ball_and_a_feeder_costs_less_on_a_quick_recast() {
        let set = settings();
        assert_eq!(spent(&set, false, None), 1);
        assert_eq!(spent(&set, false, Some(0)), 1);
        assert_eq!(spent(&set, true, None), set.feeder_balls);
        assert_eq!(spent(&set, true, Some(set.recharge_seconds - 1)), 1);
        assert_eq!(spent(&set, true, Some(set.recharge_seconds)), set.feeder_balls);
    }
}
