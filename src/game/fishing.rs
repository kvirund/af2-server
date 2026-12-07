//! The server side of fishing. The client asks for a bite every five seconds
//! while the bait is in the water (1120), fights the fish itself, and reports a
//! landed fish by rod index (1130).
//!
//! `config/fish.json` is rebuilt from archived player guides. Bite chance, the
//! mix of size classes and the fight parameters are recorded nowhere and are set
//! in `config/settings.json`.

use anyhow::Result;
use chrono::{Local, Timelike};
use rand::random;

use std::collections::BTreeMap;

use super::{Bite, LastCast, Outcome, Session, active, board, cards, character, chat, deeds, effects, groundbait, improve, klevprop, quests, rating, tournaments, keepnet, inventory, loot, reputation, travel, vip, vitals, perks};
use crate::afc::{AfcMessage, AfcWriter};
use crate::config::{FishTable, FishingSettings, ProgressionSettings, Settings, Species, TraitSettings};
use crate::storage::CharacterData;
use crate::world::World;
use crate::messages as msg;
use crate::storage::{CaughtFish, ItemEntry, Record};

/// Уникальная: the client's fourth weight class, above the trophy one, and the
/// only one that goes over the heaviest ordinary fish of a species. The name
/// comes from the client itself, which calls a fish of class 3 «Уникальная»
/// (`fwgt_uniq`), and the guides say luck lifts the chance of a trophy and of a
/// unique alike («незначительно влияет на шанс поимки трофейной и уникальной рыбы»).
pub const UNIQUE_CLASS: i32 = 3;
pub const TROPHY_CLASS: i32 = 2;
pub const LARGE_CLASS: i32 = 1;

/// The bite request opens with the rod and two three-double vectors. The first
/// of them is the bait's own place in the water, in the client's metres, and
/// the depth follows both; the second the server has no use for.
const SECOND_VECTOR: usize = 24;
/// Smallest fish, in grams, for each bait size class: the second number of the
/// item's `basePar`, rounded. Straight out of the client, which keeps the table
/// in a switch of its own and reaches it with that very number — class 0 holds
/// 0..500, 1 holds 500..3000, 2 holds 3000..7000, 3 holds 7000..20000 and 4
/// holds 20000..200000. Read from `Fisherman.klevAction` in Assembly-CSharp.
///
/// Only a live bait carries a real class here; a lure's second number is its
/// own size (8, 15, 25...) and an imitation's is a tag (49, 1010), none of
/// which the switch has a case for. Falling back to no floor at all is not a
/// guess of ours: the client builds its answer as `(0, 10000, 0)` before the
/// switch and returns it untouched for a number it does not know, and the
/// floor it then tests against is that first field.
const BAIT_MIN_GRAMS: [f64; 5] = [0.0, 500.0, 3000.0, 7000.0, 20000.0];
/// How often a fish lighter than the bait's size comes off, against how many
/// times lighter it is: one half the bait's size comes off a fifth of the time.
/// The client's own number, from the same place as the table above:
/// `(min - grams) * (1 + shy / 100) / (grams + 0.1) * 20` as a percentage, where
/// shy is the float we send as 0. So anything under about 85 g on a class 1 bait
/// comes off every time, and the chance fades out towards the class's floor.
///
/// A fish that comes off is a fish you never get to strike: the client answers
/// the roll by dipping the float instead of calling `klevActivate`, and it is
/// `klevActivate` that spawns `FishOnRod`. The one rod it spares is the
/// spinning one, which takes the fish whatever the roll says — no matter here,
/// since a spinning rod only ever carries a lure and a lure has no floor.
const DROP_PERCENT: f64 = 20.0;
/// Cells of a rod's bag holding the rod, reel and line.
const TACKLE_CELLS: [i32; 3] = [1, 2, 3];
/// The rod's own cell, the first of them.
const ROD_CELL: i32 = TACKLE_CELLS[0];
pub const NIGHT_START_HOUR: f64 = 21.5;
pub const NIGHT_END_HOUR: f64 = 4.5;
/// The client asks for a bite this often while the bait is in the water.
pub const BITE_REQUEST_SECONDS: f64 = 5.0;

/// The hour of the game's day, from the server's local clock.
pub fn game_hour(settings: &FishingSettings) -> f64 {
    let now = Local::now().time();
    let hours = f64::from(now.num_seconds_from_midnight()) / 3600.0;
    (hours * settings.game_hours_per_real_hour) % 24.0
}

pub fn is_night(settings: &FishingSettings) -> bool {
    let game_hour = game_hour(settings);
    game_hour >= NIGHT_START_HOUR || game_hour < NIGHT_END_HOUR
}

/// Everything a bite depends on besides the character.
pub struct Cast {
    pub base: i32,
    pub location: i32,
    /// The bait's template.
    pub bait: Option<i32>,
    /// What the rod's tackle holds, in grams.
    pub max_grams: f64,
    pub depth: f64,
    pub bottom: f64,
    pub night: bool,
    /// What the groundbait where the bait lies comes to.
    pub fed: groundbait::Fed,
    /// What the tackle itself pulls in: hook, float, line, sinker or feeder,
    /// and the lure (`klevprop`).
    pub tackle: klevprop::Pull,
}

/// What one bite request can bring: the chance, and the species with their weights.
pub struct Odds<'a> {
    pub chance: f64,
    pub options: Vec<(&'a Species, f64)>,
    pub total: f64,
    /// The bait's size: lighter fish come off it (`drop_chance`).
    pub min_grams: f64,
    /// The trophy share's multiplier: luck and the base's reputation.
    pub luck: f64,
}

/// The same numbers for the bite request and the web advisor.
pub fn odds<'a>(world: &'a World, character: &CharacterData, cast: &Cast) -> Odds<'a> {
    let all = &world.settings;
    let settings = &all.fishing;
    let bait_item = cast.bait.and_then(|template| world.catalog.get(template));
    let min_grams = bait_item.map_or(0.0, |item| bait_min_grams(&item.xml));
    let conditions =
        Conditions { bait: cast.bait, max_grams: cast.max_grams, depth: cast.depth, bottom: cast.bottom, night: cast.night };
    let mut options = candidates(&world.fish, settings, cast.location, &conditions);
    let per_point = settings.klev_prop_percent;
    for (species, weight) in &mut options {
        *weight *= cards::bite_factor(&all.mastery, &character.catches, species.id);
        // What the tackle and the groundbait name: the hook's own fish, the
        // mix's fish, and whatever a heavy sinker scares off.
        let points = cast.tackle.points_for(species) + cast.fed.pull.points_for(species);
        *weight *= klevprop::factor(points, per_point);
    }
    let total: f64 = options.iter().map(|(_, weight)| weight).sum();
    let chance = settings.bite_chance * (total / settings.full_bite_weight).min(1.0);
    let chance = attracted(settings, chance, bait_item.map_or(1.0, |item| attractiveness(&item.xml)));
    let levels = perks::levels(all, &world.catalog, character);
    let chance = chance * lure_bonus(all, &levels, bait_item.map(|item| item.xml.as_str()));
    // Прикормка: what lies at the spot, and what it and the tackle say about
    // the bait on the hook.
    let for_bait = cast.tackle.points_for_bait(cast.bait) + cast.fed.pull.points_for_bait(cast.bait);
    let chance = (chance * cast.fed.factor * klevprop::factor(for_bait, per_point)).min(1.0);
    let luck_percent = all.reputation.per_level.luck_percent;
    let luck = perks::effects_for(all, &world.catalog, character).trophy
        * reputation::base_bonus_at(all, character, cast.base, luck_percent);
    Odds { chance: if options.is_empty() { 0.0 } else { chance }, options, total, min_grams, luck }
}

struct Conditions {
    bait: Option<i32>,
    /// What the tackle holds; infinite without a limit.
    max_grams: f64,
    depth: f64,
    bottom: f64,
    night: bool,
}

fn candidates<'a>(
    table: &'a FishTable,
    settings: &FishingSettings,
    location: i32,
    conditions: &Conditions,
) -> Vec<(&'a Species, f64)> {
    let ids = table.by_location.get(&location).map_or(&[][..], Vec::as_slice);
    ids.iter()
        .filter_map(|id| table.get(*id))
        .filter_map(|species| {
            if let Some(bait) = conditions.bait
                && !species.baits.is_empty()
                && !species.baits.contains(&bait)
            {
                return None;
            }
            if f64::from(species.small_grams) > conditions.max_grams {
                return None;
            }
            if conditions.depth < f64::from(species.min_depth_cm) {
                return None;
            }
            if species.max_depth_cm > 0 && conditions.depth > f64::from(species.max_depth_cm) {
                return None;
            }

            let mut weight = species.share;
            if species.near_bottom {
                let close = conditions.bottom - conditions.depth <= settings.near_bottom_cm;
                weight *= if close { settings.near_bottom_bonus } else { settings.away_from_bottom_factor };
            }
            if species.likes_depth {
                let deep = conditions.bottom >= settings.trophy_depth_cm;
                weight *= if deep { settings.deep_water_bonus } else { settings.shallow_water_factor };
            }
            if conditions.night {
                weight *= species.night_factor;
            }
            (weight > 0.0).then_some((species, weight))
        })
        .collect()
}

fn pick<'a>(candidates: &[(&'a Species, f64)], total: f64, mut roll: f64) -> &'a Species {
    roll *= total;
    for (species, weight) in candidates {
        roll -= weight;
        if roll < 0.0 {
            return species;
        }
    }
    candidates[candidates.len() - 1].0
}

fn lerp(from: f64, to: f64, t: f64) -> i32 {
    (from + (to - from) * t).round() as i32
}

/// The first number of an item's `basePar`: the test of a rod, reel or line, in kg.
fn test_kg(xml: &str) -> Option<f64> {
    xml.split_once("<basePar>")?.1.split(['/', '<']).next()?.trim().parse().ok()
}

pub(super) fn base_par(xml: &str, index: usize) -> f32 {
    let Some(text) = improve::field(xml, "basePar") else { return 0.0 };
    text.split('/').nth(index).map_or(0.0, |value| value.trim().replace(',', ".").parse().unwrap_or(0.0))
}

/// What a cast off this rod costs in stamina, as the client works it out and
/// writes it in the rod's own description: «Расход энергии на заброс». The
/// rod's test and its length against its weight, more the higher its class —
/// `(тест × 0,3 + длина × 0,2) × вес / 2000`, times 1, 2,5 or 3,8 for class
/// А, Б and В. The client will not let a cast go that costs more stamina than
/// the character has, so what it shows is what the server takes. The starting
/// «Ореховое удилище» works out to 0 and takes nothing, a «Рельс-III» to 72.
pub fn cast_energy(xml: &str) -> f32 {
    let by_class = match improve::number(xml, "category") as i32 {
        2 => 2.5,
        3 => 3.8,
        _ => 1.0,
    };
    let strain = base_par(xml, 0) * 0.3 + base_par(xml, 1) * 0.2;
    (strain * (improve::number(xml, "weight") as f32 / 2000.0) * by_class).round()
}

/// The cell of the rod's groundbait: what lies in it counts only once a ball
/// of it is in the water, through `groundbait`.
const GROUNDBAIT_CELL: i32 = 5;

/// What the tackle in one rod's bag pulls in: hook, float, line, sinker or
/// feeder, and the lure in the bait cell, each by its own `klevprop`.
pub fn tackle_pull(world: &World, items: &[ItemEntry], bag: i32) -> klevprop::Pull {
    let mut pull = klevprop::Pull::default();
    for item in items.iter().filter(|item| item.bag == bag && item.cell != GROUNDBAIT_CELL) {
        if let Some(template) = world.catalog.get(item.template) {
            pull.add(&template.xml);
        }
    }
    pull
}

/// The heaviest fish the rod's tackle holds: the weakest of its rod, reel and
/// line tests times the factor. The bait tells which rod's bag to look in.
/// `test_of` reads a piece's test from its own description.
fn tackle_limit(test_of: &dyn Fn(&ItemEntry) -> Option<f64>, items: &[ItemEntry], bait_item: i64, factor: f64) -> f64 {
    let Some(bag) = items.iter().find(|item| item.id == bait_item).map(|item| item.bag) else {
        return f64::INFINITY;
    };
    tackle_limit_in(test_of, items, bag, factor)
}

/// How often the chat says again that match tackle needs «Матч».
const MATCH_WARNING_SECONDS: u64 = 60;

/// Whether the rod the bait is on is a match rod. The skill «Матч» says of
/// itself that it «позволяет использовать матчевые удочки» — rods, so only the
/// rod cell is looked at. Catching nothing because of a match reel on an
/// ordinary rod was our own reading, and a wider one than the skill claims.
fn needs_match(settings: &FishingSettings, items: &[ItemEntry], bait_item: i64) -> bool {
    let Some(bag) = items.iter().find(|item| item.id == bait_item).map(|item| item.bag) else {
        return false;
    };
    let rod = items.iter().find(|item| item.bag == bag && item.cell == ROD_CELL);
    settings.match_perk > 0 && rod.is_some_and(|rod| settings.match_items.contains(&rod.template))
}

/// A piece's test, from its description as the client sees it.
pub(super) fn test_of(world: &World, item: &ItemEntry) -> Option<f64> {
    test_kg(&inventory::item_xml(world, item))
}

/// The same for a piece nobody owns yet, straight from the catalogue.
pub(super) fn test_of_template(item: &crate::config::CatalogItem) -> Option<f64> {
    test_kg(&item.xml).filter(|test| *test > 0.0)
}

/// The same for the rod in this bag.
pub(super) fn tackle_limit_in(test_of: &dyn Fn(&ItemEntry) -> Option<f64>, items: &[ItemEntry], bag: i32, factor: f64) -> f64 {
    if factor <= 0.0 {
        return f64::INFINITY;
    }
    let mut weakest = f64::INFINITY;
    for cell in TACKLE_CELLS {
        let strongest = items
            .iter()
            .filter(|item| item.bag == bag && item.cell == cell)
            .filter_map(test_of)
            .filter(|test| *test > 0.0)
            .fold(None, |best: Option<f64>, test| Some(best.map_or(test, |best| best.max(test))));
        if let Some(test) = strongest {
            weakest = weakest.min(test);
        }
    }
    weakest * factor * 1000.0
}

pub(super) fn size_class(species: &Species, grams: i32) -> i32 {
    if grams >= species.trophy_grams {
        TROPHY_CLASS
    } else if grams >= species.large_grams {
        LARGE_CLASS
    } else {
        0
    }
}

/// A fish too heavy for the tackle comes up again within what the tackle holds.
pub(super) fn fit_to_tackle(species: &Species, rolled: (i32, i32), max_grams: f64, point: f64) -> (i32, i32) {
    if f64::from(rolled.0) <= max_grams {
        return rolled;
    }
    let lightest = f64::from(species.small_grams).min(max_grams);
    let grams = lerp(lightest, max_grams, point);
    (grams, size_class(species, grams))
}

pub(super) fn bait_min_grams(xml: &str) -> f64 {
    let class = xml
        .split_once("<basePar>")
        .and_then(|(_, rest)| rest.split('/').nth(1))
        .and_then(|class| class.parse::<usize>().ok());
    class.and_then(|class| BAIT_MIN_GRAMS.get(class).copied()).unwrap_or(0.0)
}

/// A bait the species' usual fish come off of this often or more is no use for
/// that species: the client lets the fish go and the float barely moves.
pub const MOST_DROPPED: f64 = 0.5;

/// Whether a task may name this bait for this species: its usual fish have to
/// stay on it, because a task asks for ordinary fish and plenty of them.
pub fn bait_fits(xml: &str, species: &Species) -> bool {
    let usual = f64::from(species.small_grams + species.large_grams) / 2.0;
    drop_chance(bait_min_grams(xml), usual) < MOST_DROPPED
}

/// From which size class of this species a bait holds the fish: 0 ordinary and
/// up, 1 large and up, 2 trophies only, 3 none of them, which means the species
/// cannot be caught on it at all. Уклейка tops out at 218 g against хлеб's 500,
/// so хлеб gives 3 and is no bait of hers; голавль runs 132..924 ordinary,
/// 924..3357 large and 3357..5036 trophy against жук's 3000 g, so жук gives 2.
///
/// One number is enough because the rule only ever lets fish go for being too
/// light: once a class stays on, every heavier class stays on too.
pub fn bait_from_class(settings: &FishingSettings, xml: &str, species: &Species) -> i32 {
    let min_grams = bait_min_grams(xml);
    let top = f64::from(species.trophy_grams) * settings.top_weight_factor;
    let bands = [
        (f64::from(species.small_grams), f64::from(species.large_grams)),
        (f64::from(species.large_grams), f64::from(species.trophy_grams)),
        (f64::from(species.trophy_grams), top),
    ];
    for (class, (from, to)) in bands.iter().enumerate() {
        // The middle of the band stands for the class: at its lightest every
        // bait would look worse than it plays out.
        let typical = (from + to.max(*from)) / 2.0;
        if drop_chance(min_grams, typical) < MOST_DROPPED {
            return class as i32;
        }
    }
    3
}

/// Whether the species can be caught on this bait at all.
pub fn bait_possible(settings: &FishingSettings, xml: &str, species: &Species) -> bool {
    bait_from_class(settings, xml, species) < 3
}

/// How often a fish of this weight comes off a bait of that size: the client
/// dips the float once, and there is no bite to set the hook on.
pub(super) fn drop_chance(min_grams: f64, grams: f64) -> f64 {
    if grams >= min_grams {
        return 0.0;
    }
    ((min_grams - grams) / (grams + 0.1) * DROP_PERCENT / 100.0).clamp(0.0, 1.0)
}

/// The bait's attractiveness, the first number of its `basePar`, as a share of
/// the normal 100.
fn attractiveness(xml: &str) -> f64 {
    xml.split_once("<basePar>")
        .and_then(|(_, rest)| rest.split(['/', '<']).next())
        .and_then(|value| value.trim().parse::<f64>().ok())
        .map_or(1.0, |value| value / 100.0)
}

/// The bite chance with the bait's attractiveness applied.
fn attracted(settings: &FishingSettings, chance: f64, attractiveness: f64) -> f64 {
    (chance * (1.0 + settings.bait_attraction * (attractiveness - 1.0))).clamp(0.0, 1.0)
}

/// The `subType` of an item's description.
fn subtype(xml: &str) -> Option<i32> {
    xml.split_once("<subType>")?.1.split('<').next()?.trim().parse().ok()
}

/// «Джиги», «Воблеры» and «Блёсны»: each point of the skill for the lure on
/// the rod adds `lureBitePercent` of the chance.
fn lure_bonus(settings: &Settings, levels: &BTreeMap<i32, i32>, bait_xml: Option<&str>) -> f64 {
    let Some(perk) = bait_xml.and_then(subtype).and_then(|kind| settings.skills.lure_skills.get(&kind)) else {
        return 1.0;
    };
    let per_level = settings.skill_tree.get(*perk).map_or(0.0, |node| node.effect[0]);
    let level = levels.get(perk).copied().unwrap_or(0);
    1.0 + per_level * f64::from(level) * settings.skills.lure_bite_percent / 100.0
}

/// Returns grams and size class for two rolls in `0..1`.
pub(super) fn roll_weight(settings: &FishingSettings, species: &Species, depth: f64, luck: f64, roll: f64, point: f64) -> (i32, i32) {
    let trophy_share = luck
        * if depth > settings.trophy_depth_cm {
            settings.trophy_share * settings.deep_trophy_multiplier
        } else {
            settings.trophy_share
        };
    let trophy = f64::from(species.trophy_grams);
    let large = f64::from(species.large_grams);
    let small = f64::from(species.small_grams);

    // The unique share is counted inside the trophy one: a unique is the top of
    // the trophy roll, not a class of its own that trophies have to make room for.
    let unique_share = trophy_share * settings.unique_share;
    let top = trophy * settings.top_weight_factor;
    if roll < unique_share {
        (lerp(top, trophy * settings.unique_weight_factor, point * point), UNIQUE_CLASS)
    } else if roll < trophy_share {
        (lerp(trophy, top, point * point), TROPHY_CLASS)
    } else if roll < trophy_share + settings.large_share {
        (lerp(large, trophy - 1.0, point), LARGE_CLASS)
    } else {
        (lerp(small, large - 1.0, point), 0)
    }
}

/// Which hook takes the fish. A bottom rig carries up to three baits, and 1120
/// sends all three, so each one fishes on its own: a bite request rolls them in
/// turn, from a random hook so none is favoured, and the first to take it wins.
/// A slot the client leaves at 0, and a bait no fish of the place wants, catch
/// nothing. Also returns the best chance of the hooks, which is what the client
/// shows when nothing bit.
fn hooked<'a>(
    world: &'a World,
    character: &CharacterData,
    casts: &[(i64, Cast)],
    start: usize,
    mut roll: impl FnMut() -> f64,
) -> (Option<(i64, Odds<'a>)>, f64) {
    let mut best = 0.0;
    for step in 0..casts.len() {
        let (id, cast) = &casts[(start + step) % casts.len()];
        let chances = odds(world, character, cast);
        best = f64::max(best, chances.chance);
        if !chances.options.is_empty() && roll() < chances.chance {
            return (Some((*id, chances)), best);
        }
    }
    (None, best)
}

/// Client: int rod, 2 x vec3 (doubles), float depth, float bottom, 3 x long bait
/// item id, 7 x bool, float distance.
///
/// Reply case 1120: bool bite. false is followed by float chance; true by the
/// fields of `Fisherman.klevAction`.
/// The header the client puts in front of both 1005 and 1006, telling what the
/// character is doing: after the character and the kind come the place, the way
/// they face, whether they are walking, where they are walking to, whether they
/// are **running**, how fast, and whether they are **sitting on a chair**. The
/// server has no use for the places; the body is what the stamina scale runs
/// on. 1006 only goes out when something happens, so the running and sitting
/// flags are read off 1005 as well, which the client sends every few seconds
/// whatever the character is up to (ticket #17). Nothing is sent back.
pub async fn stance(session: &mut Session, message: &AfcMessage) -> Result<Outcome> {
    const VECTOR: usize = 24;
    let mut r = message.reader();
    r.int64()?;
    r.byte()?;
    r.skip(VECTOR * 2)?;
    r.boolean()?;
    r.skip(VECTOR)?;
    let running = r.boolean()?;
    r.single()?;
    let sitting = r.boolean()?;

    let player = active(&mut session.player)?;
    player.running = running;
    player.sitting = sitting;
    Ok(Outcome::Unanswered)
}

/// Case 1110: the bait is in the water. The message itself says nothing but
/// that, so the cast is marked here and paid for at the first 1120 after it,
/// which names the rod it went off.
pub async fn cast(session: &mut Session) -> Result<Outcome> {
    active(&mut session.player)?.casting = true;
    Ok(Outcome::Unanswered)
}

pub async fn bite(session: &mut Session, message: &AfcMessage) -> Result<Outcome> {
    let mut r = message.reader();
    let rod = r.int32()?;
    let at = (r.double()?, {
        r.double()?;
        r.double()?
    });
    r.skip(SECOND_VECTOR)?;
    let depth = f64::from(r.single()?);
    let bottom = f64::from(r.single()?);
    let slots = [r.int64()?, r.int64()?, r.int64()?];

    let player = active(&mut session.player)?;
    let conn = &session.conn;
    let world = &conn.world;
    let settings = &world.settings.fishing;

    // Every bait hanging on the rig, as the client sent them.
    let mut rig: Vec<(i64, i32)> = Vec::new();
    for id in slots {
        if id == 0 || rig.iter().any(|(seen, _)| *seen == id) {
            continue;
        }
        if let Some(item) = player.data.items.iter().find(|item| item.id == id) {
            rig.push((id, item.template));
        }
    }
    let Some(&(first, first_bait)) = rig.first() else {
        // The client keeps the last piece on the rod after the server used it up.
        conn.log(&format!("   no bait: items {slots:?} are gone"));
        let mut w = AfcWriter::new();
        w.boolean(false).single(0.0);
        conn.send(msg::BITE, w.finish()).await?;
        return Ok(Outcome::Answered);
    };
    if needs_match(settings, &player.data.items, first) && perks::level_of(conn, player, settings.match_perk) == 0 {
        if player.match_warned.is_none_or(|at| at.elapsed().as_secs() >= MATCH_WARNING_SECONDS) {
            player.match_warned = Some(std::time::Instant::now());
            chat::system(conn, "Для матчевых снастей нужен навык «Матч».").await?;
        }
        let mut w = AfcWriter::new();
        w.boolean(false).single(0.0);
        conn.send(msg::BITE, w.finish()).await?;
        return Ok(Outcome::Answered);
    }
    let max_grams = tackle_limit(&|item| test_of(world, item), &player.data.items, first, settings.tackle_weight_factor);
    let base = travel::current_base(&world.settings, player);
    let now = chrono::Utc::now().timestamp();
    player.fed.retain(|ball| ball.until > now);
    let fed = groundbait::fed_at(
        &world.settings.groundbait,
        &world.catalog,
        &player.fed,
        base,
        player.location,
        at,
        now,
    );
    // One rod, one bag: the hooks differ in nothing but the bait on them.
    let bag = player.data.items.iter().find(|item| item.id == first).map_or(0, |item| item.bag);
    // The cast this bait went out on, paid for now that the rod is known.
    if std::mem::take(&mut player.casting) {
        let rod = player.data.items.iter().find(|item| item.bag == bag && item.cell == ROD_CELL);
        let energy = rod.map_or(0.0, |rod| cast_energy(&inventory::item_xml(world, rod)));
        if energy > 0.0 {
            vitals::tire(player, energy);
            conn.log(&format!("   cast off the rod in bag {bag} took {energy} stamina"));
        }
    }
    let tackle = tackle_pull(world, &player.data.items, bag);
    let night = is_night(settings);
    let casts: Vec<(i64, Cast)> = rig
        .iter()
        .map(|&(id, bait)| {
            let cast = Cast {
                base,
                location: player.location,
                bait: Some(bait),
                max_grams,
                depth,
                bottom,
                night,
                fed: fed.clone(),
                tackle: tackle.clone(),
            };
            (id, cast)
        })
        .collect();
    let start = (random::<f64>() * casts.len() as f64) as usize % casts.len();
    let (taken, best) = hooked(world, &player.data, &casts, start, random::<f64>);
    let bait = taken.as_ref().and_then(|(id, _)| rig.iter().find(|(one, _)| one == id)).map_or(first_bait, |(_, b)| *b);
    player.casts.insert(player.location, LastCast { depth, bottom, bait, at: now });

    let mut w = AfcWriter::new();
    let Some((bait_id, Odds { options, total, luck, .. })) = taken else {
        w.boolean(false).single((best * 100.0) as f32);
        conn.send(msg::BITE, w.finish()).await?;
        return Ok(Outcome::Answered);
    };

    let species = pick(&options, total, random());
    let rolled = roll_weight(settings, species, depth, luck, random(), random());
    let (grams, size_class) = fit_to_tackle(species, rolled, max_grams, random());
    // A fish too small for the bait is the client's business: it rolls the same
    // formula on the bite we send here, dips the float and keeps the signal
    // quiet. Rolling it here too halved the chances of everything in between —
    // a 142 g fish reached the signal a quarter of the time instead of half.
    player.bites_by_rod.insert(rod, Bite { species: species.id, grams, size_class, bait, bait_item: bait_id, luck });

    let small = f64::from(species.small_grams);
    let top = f64::from(species.trophy_grams) * settings.top_weight_factor;
    let size = ((f64::from(grams) - small) / (top - small)).clamp(0.0, 1.0);
    let weight = f64::from(grams);
    let hardiness = if species.hardy { settings.hardy_stamina_factor } else { 1.0 };
    let speed = (weight / settings.grams_per_speed).clamp(settings.min_speed, settings.max_speed);
    let stamina = (weight / settings.grams_per_stamina).clamp(settings.min_stamina, settings.max_stamina);

    w.boolean(true);
    w.int32(0); // read and discarded
    w.int32(grams);
    w.string(&settings.bite_behaviour);
    w.single(0.0); // shy-bite modifier
    w.single(speed as f32);
    w.single((stamina * hardiness) as f32);
    // How hard the fish pulls on top of 80% of its weight, times 0.85..1.15:
    // (power + 5) / 200 of its weight at most. 1 keeps fish no stronger than so far.
    w.single(1.0);
    // Chance per second, in percent, that the fish comes off on its own early in the fight.
    w.single(1.0);
    w.int32(species.id);
    w.single(size as f32); // between the model's smallest and largest
    w.int64(bait_id);
    conn.send(msg::BITE, w.finish()).await?;

    conn.log(&format!(
        "   -> 1120 BITE rod {rod} loc {} depth {depth:.0}/{bottom:.0} cm: {} {grams} g, class {size_class}",
        player.location, species.name
    ));
    Ok(Outcome::Answered)
}

/// The individual traits a fish comes up with, each rolled on its own. An empty
/// species list means every species, and `luck` multiplies the chance of the
/// ones marked for it, the way it does the trophy share.
fn traits_for(
    traits: &[TraitSettings],
    species: i32,
    grams: i32,
    size_class: i32,
    luck: f64,
    roll: &mut impl FnMut() -> f64,
) -> Vec<i32> {
    traits
        .iter()
        .filter(|one| {
            let of_species = one.species.is_empty() || one.species.contains(&species);
            let chance = one.percent * if one.luck { luck } else { 1.0 };
            of_species && grams >= one.min_grams && size_class >= one.min_class && roll() * 100.0 < chance
        })
        .map(|one| one.trait_id)
        .collect()
}

pub fn experience_for(progression: &ProgressionSettings, grams: i32, size_class: i32, education: f64) -> i32 {
    let size = if size_class >= TROPHY_CLASS {
        progression.trophy_experience_factor
    } else if size_class == LARGE_CLASS {
        progression.large_experience_factor
    } else {
        1.0
    };
    let base = progression.experience_per_fish + progression.experience_per_kg * f64::from(grams) / 1000.0;
    ((base * size * education).round() as i32).max(1)
}

/// Client: int rod. Reply case 1130: int rod, the fish record, int shown
/// experience, int, float. The client puts the fish in its keepnet at once.
pub async fn landed(session: &mut Session, message: &AfcMessage) -> Result<Outcome> {
    let rod = message.reader().int32()?;
    let player = active(&mut session.player)?;
    let conn = &session.conn;
    let progression = &conn.world.settings.progression;

    let Some(bite) = player.bites_by_rod.remove(&rod) else {
        conn.log(&format!("   fish landed on rod {rod} with no bite on record"));
        return Ok(Outcome::Unanswered);
    };

    let per_level = &conn.world.settings.reputation.per_level;
    let education = perks::effects(conn, player).experience * effects::education(&player.data) * reputation::base_bonus(&conn.world.settings, player, per_level.experience_percent);
    let fish = CaughtFish {
        id: conn.world.store.next_id().await?,
        species: bite.species,
        grams: bite.grams,
        size_class: bite.size_class,
        bait: bite.bait,
        list: keepnet::IN_USE_LIST,
        experience: experience_for(progression, bite.grams, bite.size_class, education),
        traits: traits_for(&conn.world.settings.fishing.traits, bite.species, bite.grams, bite.size_class, bite.luck, &mut random),
    };
    // The record of a species is the heaviest the character has ever caught of
    // it, whether it went into the keepnet or back into the water, so it is
    // written here and not on keeping (ticket #5: a species whose fish were all
    // let go kept no record, and every catch of it was a first catch again).
    let is_record = fish.grams > player.data.records.get(&fish.species).map_or(0, |record| record.grams);
    let record = if is_record { progression.record_experience_factor } else { 1 };
    let shown = (f64::from(fish.experience * record) * vip::multiplier(&player.data, conn.world.settings.vip.experience_percent)).round() as i32;

    let mut w = AfcWriter::new();
    w.int32(rod);
    keepnet::write_fish(&mut w, &fish, &conn.world.settings.fishing.mutant_species);
    w.int32(shown).int32(0).single(0.0);
    conn.send(msg::FISH_LANDED, w.finish()).await?;

    conn.log(&format!("   -> 1130 landed species {} {} g as fish {}, worth {shown} exp", fish.species, fish.grams, fish.id));
    if is_record {
        player.records_landed.insert(fish.id);
        player.data.records.insert(fish.species, Record { grams: fish.grams, location: player.location, bait: fish.bait });
        let mut w = AfcWriter::new();
        w.int32(fish.species).int32(fish.grams).int32(0);
        conn.send(msg::PERSONAL_RECORD, w.finish()).await?;
        conn.save(player).await?;
    }
    // Landing costs no stamina: the cast is what the rod charges for.
    vitals::reward_catch(&conn.world.settings.vitals, player, fish.grams);
    let catches = player.data.catches.entry(fish.species).or_default();
    catches.count += 1;
    catches.grams += i64::from(fish.grams);
    rating::landed(&mut player.data, &fish);
    let grams = fish.grams;
    let rod_kind = reputation::rod_kind(&conn.world.catalog, &player.data.items, bite.bait_item);
    if let Some(kind) = rod_kind {
        player.rod_kinds.insert(fish.id, kind);
    }
    deeds::landed(conn, player, &fish, rod_kind).await?;
    tournaments::landed(conn, player, &fish).await?;
    player.landed.insert(fish.id, fish);
    reputation::fish_landed(conn, player, bite.bait_item, grams).await?;
    inventory::use_up(conn, player, bite.bait_item, conn.world.settings.fishing.bait_per_catch).await?;
    loot::after_catch(conn, player, bite.species).await?;
    Ok(Outcome::Answered)
}

/// Client: long fish id, keeping it. Reply case 1135: int experience.
pub async fn kept(session: &mut Session, message: &AfcMessage) -> Result<Outcome> {
    let id = message.reader().int64()?;
    let player = active(&mut session.player)?;
    let conn = &session.conn;

    let rod_kind = player.rod_kinds.remove(&id);
    let Some(fish) = player.landed.remove(&id) else {
        conn.log(&format!("   kept unknown fish {id}"));
        return Ok(Outcome::Unanswered);
    };

    // Whether it was a record was settled when it came out of the water.
    let is_record = player.records_landed.remove(&id);

    let settings = &conn.world.settings;
    let record = if is_record { settings.progression.record_experience_factor } else { 1 };
    let multiplier = f64::from(record) * vip::multiplier(&player.data, settings.vip.experience_percent);
    let experience = fish.experience;
    // "Без квеста" in the catch window sends 1136. The board takes the fish it
    // counts, so a record fish goes to none of its tasks (update 139); an NPC's
    // quest leaves the fish in the keepnet and counts it like any other.
    let for_tasks = (message.id == msg::FISH_KEPT).then(|| fish.clone());
    player.data.fish.push(fish);

    let mut w = AfcWriter::new();
    w.int32((f64::from(experience) * multiplier).round() as i32);
    conn.send(msg::FISH_KEPT, w.finish()).await?;

    character::award_experience(conn, player, experience, multiplier).await?;
    conn.log(&format!("   -> 1135 kept fish {id}, record: {is_record}"));
    if let Some(fish) = for_tasks {
        if !is_record {
            board::fish_kept(conn, player, &fish).await?;
        }
        quests::fish_kept(conn, player, &fish, rod_kind).await?;
    }
    Ok(Outcome::Answered)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Catalog, CatalogItem};
    use crate::afc::AfcReader;
    use crate::game::probe::{self, Probe};

    fn item(id: i32, kind: i32, klevprop: &str) -> CatalogItem {
        let xml = format!(
            "<wpn_add><addoptions><klevprop>{klevprop}</klevprop></addoptions><base><wtype>{kind}</wtype><basePar>100/1/0</basePar></base></wpn_add>"
        );
        CatalogItem { id, kind, xml, ..Default::default() }
    }

    /// Ticket #17: the client writes what a cast costs in the rod's own
    /// description and refuses a cast the character cannot pay for, so these
    /// are its numbers for real rods, worked out the way it works them out.
    #[test]
    fn a_cast_costs_what_the_rod_says_it_costs() {
        let rod = |test: &str, length: &str, weight: &str, class: &str| {
            format!(
                "<wpn_add><base><basePar>{test}/{length}/120</basePar><weight>{weight}</weight><category>{class}</category></base></wpn_add>"
            )
        };
        // «Ореховое удилище», the one every character starts with: nothing.
        assert_eq!(cast_energy(&rod("1", "2.5", "250", "1")), 0.0);
        // «Бамбук-9», «Наградная III», «Карповая-I», «Рельс-III».
        assert_eq!(cast_energy(&rod("9", "4", "1520", "1")), 3.0);
        assert_eq!(cast_energy(&rod("7", "6", "2900", "1")), 5.0);
        assert_eq!(cast_energy(&rod("20", "4.5", "2900", "2")), 25.0);
        assert_eq!(cast_energy(&rod("40", "4", "4500", "2")), 72.0);
        // A piece that is no rod at all costs nothing.
        assert_eq!(cast_energy("<wpn_add><base><wtype>21</wtype></base></wpn_add>"), 0.0);
    }

    /// Ticket #17: the cast is what takes the stamina, and it takes it once.
    #[tokio::test]
    async fn the_cast_takes_the_stamina_and_landing_takes_none() {
        // «Карповая-I», which the client writes 25 on, and a bait.
        let rod = CatalogItem {
            id: 1338,
            kind: 1,
            xml: "<wpn_add><base><basePar>20/4.5/300</basePar><weight>2900</weight><category>2</category></base></wpn_add>"
                .into(),
            ..Default::default()
        };
        let mut game = Probe::with_catalog(vec![rod, item(1020, 10, "0/0/0")]).await;
        let piece = |id: i64, cell: i32, template: i32| crate::storage::ItemEntry {
            id,
            bag: 100,
            cell,
            count: 1,
            durability: 100.0,
            template,
            ..Default::default()
        };
        let items = vec![piece(1, ROD_CELL, 1338), piece(2, 4, 1020)];
        game.enter(CharacterData { level: 10, base: 1, items, ..Default::default() }).await;

        let stamina = |game: &Probe| {
            game.session.player.as_ref().expect("in the game").data.vitals.as_ref().expect("scales").values[1]
        };
        let full = stamina(&game);
        assert!(full > 25.0);

        // A bite poll on its own, with no cast behind it, costs nothing.
        let poll = || {
            let mut w = AfcWriter::new();
            w.int32(1);
            for _ in 0..6 {
                w.double(0.0);
            }
            w.single(1.0).single(2.0).int64(2).int64(0).int64(0);
            w.finish()
        };
        game.client(msg::BITE, poll()).await;
        assert_eq!(stamina(&game), full);

        // The bait goes in the water, and the first poll after it pays.
        game.client(msg::BAIT_IN_WATER, Vec::new()).await;
        game.client(msg::BITE, poll()).await;
        assert_eq!(stamina(&game), full - 25.0);
        // The polls that follow are the same cast and cost nothing more.
        game.client(msg::BITE, poll()).await;
        assert_eq!(stamina(&game), full - 25.0);
    }

    /// Ticket #17: this header is how the server hears that the character is
    /// running or has sat down on a chair, and the stamina scale runs on both.
    /// 1006 carries it when something happens; 1005 every few seconds, which is
    /// what makes sitting down on a chair reach the server at all.
    #[tokio::test]
    async fn the_client_says_whether_the_character_runs_or_sits() {
        let mut game = Probe::new().await;
        game.enter(CharacterData { level: 10, base: 1, ..Default::default() }).await;
        let action = |walking: bool, running: bool, sitting: bool| {
            let mut w = AfcWriter::new();
            w.int64(1).boolean(true);
            for _ in 0..6 {
                w.double(0.0);
            }
            w.boolean(walking);
            for _ in 0..3 {
                w.double(0.0);
            }
            w.boolean(running).single(3.0).boolean(sitting);
            w.int32(0).int32(103);
            w.finish()
        };
        let doing = |game: &Probe| {
            let player = game.session.player.as_ref().expect("in the game");
            (player.running, player.sitting)
        };

        game.client(msg::PLAYER_ACTION, action(true, true, false)).await;
        assert_eq!(doing(&game), (true, false));
        game.client(msg::PLAYER_ACTION, action(false, false, true)).await;
        assert_eq!(doing(&game), (false, true));
        game.client(msg::PLAYER_ACTION, action(false, false, false)).await;
        assert_eq!(doing(&game), (false, false));

        // The same header in front of the regular 1005, where sitting down on a
        // chair is the only thing that ever reaches the server.
        game.client(msg::USER_STATE, action(false, false, true)).await;
        assert_eq!(doing(&game), (false, true));
        game.client(msg::USER_STATE, action(false, true, false)).await;
        assert_eq!(doing(&game), (true, false));
    }

    /// A bottom rig hangs up to three baits, and the fish takes whichever it
    /// wants: issue #5, where only the first slot ever caught anything.
    #[tokio::test]
    async fn every_bait_on_the_rig_fishes_on_its_own() {
        // Плотва takes тесто and пиявка; nobody here takes горошек.
        let pea = item(1016, 10, "0/0/0");
        let dough = item(1020, 10, "0/0/0");
        let leech = item(1030, 10, "0/0/0");
        let roach = Species { id: 39, name: "Плотва".into(), baits: vec![1020, 1030], share: 1.0, ..species() };
        let game = Probe::with_world(vec![pea, dough, leech], FishTable::for_tests(vec![roach], 1)).await;
        let world = &game.session.conn.world;

        let character = CharacterData::default();
        let cast = |bait: i32| Cast {
            base: 1,
            location: 1,
            bait: Some(bait),
            max_grams: f64::INFINITY,
            depth: 100.0,
            bottom: 200.0,
            night: false,
            fed: groundbait::Fed::nothing(),
            tackle: klevprop::Pull::default(),
        };
        // The pea in the first slot, the dough in the second, the leech in the third.
        let rig = vec![(7, cast(1016)), (8, cast(1020)), (9, cast(1030))];

        // Whatever hook the roll starts at, the pea alone brings nothing.
        for start in 0..rig.len() {
            let (taken, best) = hooked(world, &character, &rig, start, || 0.0);
            let took = taken.expect("something bit").0;
            assert!(took == 8 || took == 9, "the pea caught a roach from slot {start}");
            assert_eq!(best, odds(world, &character, &rig[1].1).chance);
        }
        // A roll above the chance: nothing bites, and the client is told the
        // best of the hooks, not the bare pea's nothing.
        let (none, best) = hooked(world, &character, &rig, 0, || 1.0);
        assert!(none.is_none());
        assert!(best > 0.0);
        // One bait on the rig and nothing it can catch: no bite and no chance.
        let (none, best) = hooked(world, &character, &rig[..1], 0, || 0.0);
        assert!(none.is_none() && best == 0.0);
    }

    /// Issue #5 again: a catch on the second or third hook was said to count as
    /// a first catch, worth three times the experience. The x3 is the personal
    /// record, and a record is of a species, whatever hook it came from: the
    /// same fish is worth three times as much only while the species has
    /// nothing bigger behind it.
    #[tokio::test]
    async fn three_times_the_experience_is_the_record_of_a_species_and_nothing_else() {
        // The same 200 g roach, once with a bigger one on record and once with
        // a smaller one, caught on the third hook both times.
        let plain = kept_experience(400).await;
        let first = kept_experience(100).await;
        assert!(plain > 0);
        assert_eq!(first, plain * 3);
        // A second one of the same weight is no record either.
        assert_eq!(kept_experience(200).await, plain);
    }

    /// A fish let go still counts: that is the whole of ticket #5's follow-up.
    #[tokio::test]
    async fn a_fish_put_back_in_the_water_keeps_its_record() {
        let roach = Species {
            id: 39,
            name: "Плотва".into(),
            small_grams: 50,
            large_grams: 500,
            trophy_grams: 1000,
            share: 1.0,
            ..species()
        };
        let mut game = Probe::with_world(Vec::new(), FishTable::for_tests(vec![roach], 1)).await;
        let mut character = CharacterData { level: 10, base: 1, ..Default::default() };
        character.records.insert(39, Record { grams: 100, location: 1, bait: 1010 });
        game.enter(character).await;
        game.sent();

        let player = game.session.player.as_mut().expect("in the game");
        player.bites_by_rod.insert(0, Bite { species: 39, grams: 300, size_class: 0, bait: 1010, bait_item: 0, luck: 1.0 });
        let mut w = AfcWriter::new();
        w.int32(0);
        game.client(msg::FISH_LANDED, w.finish()).await;

        // Out of the water and never put in the keepnet: the record is the
        // character's all the same, and the client was told (106).
        let sent = game.sent();
        assert_eq!(probe::ints(&sent, msg::PERSONAL_RECORD, 2), [39, 300]);
        let player = game.session.player.as_ref().expect("in the game");
        let record = player.data.records.get(&39).expect("a record for the roach");
        assert_eq!(record.grams, 300);
        assert!(player.data.fish.is_empty(), "the fish was never kept");
    }

    /// Lands a 200 g roach on a character whose record for роach is `record`
    /// grams, keeps it, and gives back the experience 1135 awarded.
    async fn kept_experience(record: i32) -> i32 {
        let roach = Species {
            id: 39,
            name: "Плотва".into(),
            small_grams: 50,
            large_grams: 500,
            trophy_grams: 1000,
            share: 1.0,
            ..species()
        };
        let species = roach.id;
        let mut game = Probe::with_world(Vec::new(), FishTable::for_tests(vec![roach], 1)).await;
        let mut character = CharacterData { level: 10, base: 1, ..Default::default() };
        character.records.insert(species, Record { grams: record, location: 1, bait: 1010 });
        game.enter(character).await;
        game.sent();

        let player = game.session.player.as_mut().expect("in the game");
        player.location = 1;
        // What the third hook left on the rod, as `bite` records it.
        player.bites_by_rod.insert(0, Bite { species, grams: 200, size_class: 0, bait: 1010, bait_item: 0, luck: 1.0 });

        let mut w = AfcWriter::new();
        w.int32(0);
        assert_eq!(game.client(msg::FISH_LANDED, w.finish()).await, Outcome::Answered);
        let sent = game.sent();
        let landed = probe::last(&sent, msg::FISH_LANDED);
        let mut r = AfcReader::new(&landed);
        r.int32().expect("the rod");
        let fish = r.int64().expect("the fish id");

        let mut w = AfcWriter::new();
        w.int64(fish);
        assert_eq!(game.client(msg::FISH_KEPT, w.finish()).await, Outcome::Answered);
        let sent = game.sent();
        probe::ints(&sent, msg::FISH_KEPT, 1)[0]
    }

    /// The hook and the mix in the water each name their fish, and the species'
    /// share answers for it (`klevprop`).
    #[tokio::test]
    async fn what_the_tackle_names_changes_the_bite() {
        // «Гладь-20-0» names Мелкая +1, Верховодная +2, Стайная +1; «Тройник»
        // names Мирная -2. The worm has no klevprop of its own.
        let hook = item(1467, 6, "1/15/1,1/25/2,1/30/1");
        let treble = item(1286, 6, "1/1/-2");
        let worm = item(1010, 10, "0/0/0");
        // A share well under `fullBiteWeight`, so the chance is not at its cap
        // and the pull can be seen in it.
        let bleak =
            Species { types: vec![1, 15, 25, 30], id: 90, name: "Уклейка".into(), baits: vec![1010], share: 1.0, ..species() };
        let game = Probe::with_world(vec![hook, treble, worm], FishTable::for_tests(vec![bleak], 1)).await;
        let world = &game.session.conn.world;

        let piece = |id: i64, cell: i32, template: i32| ItemEntry {
            id,
            bag: 100,
            cell,
            count: 1,
            durability: 1.0,
            template,
            param: 0,
            parts: [0; 4], ..Default::default() };
        let character = CharacterData { items: vec![piece(1, 20, 1010)], ..Default::default() };
        let cast = |tackle: klevprop::Pull| Cast {
            base: 1,
            location: 1,
            bait: Some(1010),
            max_grams: f64::INFINITY,
            depth: 100.0,
            bottom: 200.0,
            night: false,
            fed: groundbait::Fed::nothing(),
            tackle,
        };

        let bare = odds(world, &character, &cast(klevprop::Pull::default()));
        let with_hook = odds(world, &character, &cast(klevprop::Pull::of(&world.catalog.get(1467).unwrap().xml)));
        let with_treble = odds(world, &character, &cast(klevprop::Pull::of(&world.catalog.get(1286).unwrap().xml)));
        // Мелкая, Верховодная and Стайная together are four points for a bleak.
        let percent = world.settings.fishing.klev_prop_percent;
        assert_eq!(with_hook.total, bare.total * klevprop::factor(4, percent));
        // The treble hook scares the same fish off: Мирная -2.
        assert_eq!(with_treble.total, bare.total * klevprop::factor(-2, percent));
        assert!(with_hook.chance > bare.chance && with_treble.chance < bare.chance);
    }

    /// The rod's bag is read whole, bar the groundbait cell.
    #[tokio::test]
    async fn the_pull_of_a_bag_leaves_out_the_groundbait() {
        let hook = item(1467, 6, "1/15/1");
        let mix = item(1491, 38, "3/1010/3");
        let game = Probe::with_catalog(vec![hook, mix]).await;
        let world = &game.session.conn.world;
        let piece = |cell, template| ItemEntry { id: i64::from(cell), bag: 100, cell, count: 1, durability: 1.0, template, param: 0, parts: [0; 4], ..Default::default() };
        let items = vec![piece(10, 1467), piece(GROUNDBAIT_CELL, 1491)];
        let pull = tackle_pull(world, &items, 100);
        assert_eq!(pull, klevprop::Pull::of(&world.catalog.get(1467).unwrap().xml));
        // Another bag's tackle is another rod's business.
        assert!(tackle_pull(world, &items, 101).is_empty());
    }

    #[test]
    fn a_lure_says_its_kind_in_the_sub_type() {
        assert_eq!(subtype("<base><wtype>12</wtype><subType>6</subType></base>"), Some(6));
        assert_eq!(subtype("<base><wtype>10</wtype></base>"), None);
    }


    fn settings() -> FishingSettings {
        FishingSettings {
            klev_prop_percent: 25.0,
            mutant_species: vec![],
            bite_chance: 1.0,
            bite_behaviour: String::new(),
            bait_per_catch: 1,
            full_bite_weight: 8.0,
            bait_attraction: 1.0,
            large_share: 0.3,
            trophy_share: 0.1,
            trophy_depth_cm: 300.0,
            deep_trophy_multiplier: 2.0,
            top_weight_factor: 1.5,
            near_bottom_cm: 40.0,
            near_bottom_bonus: 2.5,
            away_from_bottom_factor: 0.35,
            deep_water_bonus: 2.0,
            shallow_water_factor: 0.5,
            game_hours_per_real_hour: 12.0,
            grams_per_speed: 500.0,
            min_speed: 1.0,
            max_speed: 4.0,
            grams_per_stamina: 40.0,
            min_stamina: 8.0,
            max_stamina: 60.0,
            hardy_stamina_factor: 1.4,
            tackle_weight_factor: 1.5,
            unique_share: 0.1,
            unique_weight_factor: 2.5,
            match_perk: 195,
            match_items: vec![1376],
            traits: vec![],
        }
    }

    fn one_trait(trait_id: i32, species: Vec<i32>, min_grams: i32, min_class: i32, percent: f64, luck: bool) -> TraitSettings {
        TraitSettings { trait_id, species, min_grams, min_class, percent, luck }
    }

    #[test]
    fn caviar_comes_only_in_big_fish_of_its_species() {
        let caviar = [one_trait(108, vec![95], 3000, 0, 50.0, false)];
        assert_eq!(traits_for(&caviar, 95, 3500, 0, 1.0, &mut || 0.2), vec![108]);
        assert!(traits_for(&caviar, 95, 3500, 0, 1.0, &mut || 0.7).is_empty());
        assert!(traits_for(&caviar, 95, 2900, 0, 1.0, &mut || 0.0).is_empty());
        assert!(traits_for(&caviar, 7, 9000, 0, 1.0, &mut || 0.0).is_empty());
    }

    #[test]
    fn a_unique_trait_goes_on_any_species_and_luck_lifts_its_chance() {
        // «Синяя чешуйка»: no species of its own, no weight of its own, and
        // luck multiplies the chance the way it does the trophy share.
        let scale = [one_trait(101, Vec::new(), 0, 0, 2.0, true)];
        assert_eq!(traits_for(&scale, 7, 100, 0, 1.0, &mut || 0.015), vec![101]);
        assert!(traits_for(&scale, 7, 100, 0, 1.0, &mut || 0.025).is_empty());
        assert_eq!(traits_for(&scale, 7, 100, 0, 2.0, &mut || 0.035), vec![101]);
    }

    #[test]
    fn big_fish_asks_for_a_trophy() {
        // «Большая рыба» is the trait of the heavy end of a species, so an
        // ordinary fish never carries it however the roll falls.
        let big = [one_trait(100, Vec::new(), 0, TROPHY_CLASS, 100.0, false)];
        assert!(traits_for(&big, 7, 9000, LARGE_CLASS, 1.0, &mut || 0.0).is_empty());
        assert_eq!(traits_for(&big, 7, 9000, TROPHY_CLASS, 1.0, &mut || 0.0), vec![100]);
        assert_eq!(traits_for(&big, 7, 9000, UNIQUE_CLASS, 1.0, &mut || 0.0), vec![100]);
    }

    fn species() -> Species {
        Species {
            types: Vec::new(),
            id: 1,
            name: "Карп".into(),
            small_grams: 100,
            large_grams: 1000,
            trophy_grams: 5000,
            min_depth_cm: 0,
            max_depth_cm: 300,
            near_bottom: false,
            likes_depth: false,
            night_factor: 1.0,
            hardy: false,
            share: 2.0,
            baits: vec![1010],
        }
    }

    #[test]
    fn luck_widens_the_trophy_share() {
        let (settings, species) = (settings(), species());
        assert_eq!(roll_weight(&settings, &species, 50.0, 1.0, 0.15, 0.0).1, LARGE_CLASS);
        assert_eq!(roll_weight(&settings, &species, 50.0, 2.0, 0.15, 0.0).1, TROPHY_CLASS);
    }

    #[test]
    fn rolls_land_in_their_size_class() {
        let (settings, species) = (settings(), species());
        assert_eq!(roll_weight(&settings, &species, 50.0, 1.0, 0.05, 0.0), (5000, TROPHY_CLASS));
        assert_eq!(roll_weight(&settings, &species, 50.0, 1.0, 0.2, 0.0), (1000, LARGE_CLASS));
        assert_eq!(roll_weight(&settings, &species, 50.0, 1.0, 0.9, 0.0), (100, 0));
    }

    #[test]
    fn a_unique_is_the_only_fish_above_the_species_ceiling() {
        // Ticket #9: nothing ever came up heavier than the ordinary ceiling
        // (trophy x topWeightFactor). The unique class is what goes above it,
        // from there to trophy x uniqueWeightFactor, and it is the top of the
        // trophy roll, so trophies keep their share.
        let (settings, species) = (settings(), species());
        let ceiling = (f64::from(species.trophy_grams) * settings.top_weight_factor) as i32;
        assert_eq!(roll_weight(&settings, &species, 50.0, 1.0, 0.005, 0.0), (ceiling, UNIQUE_CLASS));
        assert_eq!(roll_weight(&settings, &species, 50.0, 1.0, 0.005, 1.0), (12500, UNIQUE_CLASS));
        // Every other roll stays at or below the ceiling.
        for roll in [0.05, 0.2, 0.9] {
            let (grams, class) = roll_weight(&settings, &species, 50.0, 1.0, roll, 1.0);
            assert!(grams <= ceiling && class < UNIQUE_CLASS, "{roll}: {grams} g, class {class}");
        }
    }

    #[test]
    fn luck_lifts_the_unique_share_with_the_trophy_one() {
        let (settings, species) = (settings(), species());
        assert_eq!(roll_weight(&settings, &species, 50.0, 1.0, 0.015, 0.0).1, TROPHY_CLASS);
        assert_eq!(roll_weight(&settings, &species, 50.0, 2.0, 0.015, 0.0).1, UNIQUE_CLASS);
    }

    #[test]
    fn deep_water_doubles_trophies() {
        let (settings, species) = (settings(), species());
        assert_eq!(roll_weight(&settings, &species, 400.0, 1.0, 0.15, 0.0).1, TROPHY_CLASS);
    }

    #[test]
    fn pick_follows_the_weights() {
        let (a, mut b) = (species(), species());
        b.id = 2;
        let options = vec![(&a, 1.0), (&b, 3.0)];
        assert_eq!(pick(&options, 4.0, 0.1).id, 1);
        assert_eq!(pick(&options, 4.0, 0.9).id, 2);
    }

    #[test]
    fn only_a_match_rod_asks_for_the_skill() {
        let mut settings = settings();
        settings.match_perk = 195;
        settings.match_items = vec![1376, 1384];
        let piece = |id: i64, cell: i32, template: i32| ItemEntry { id, bag: 100, cell, count: 1, durability: 1.0, template, param: 0, parts: [0; 4], ..Default::default() };
        let bait = piece(50, 20, 1089);
        // Бамбук-4 with a match reel: the skill is about rods, not reels.
        let ordinary = vec![piece(1, 1, 1061), piece(2, 2, 1384), bait.clone()];
        assert!(!needs_match(&settings, &ordinary, 50));
        // Матч-Премиум itself does ask for it.
        let match_rod = vec![piece(1, 1, 1376), piece(2, 2, 1384), bait.clone()];
        assert!(needs_match(&settings, &match_rod, 50));
        // A bait on no rod at all asks for nothing.
        assert!(!needs_match(&settings, &match_rod, 99));
        // The rule is off when no perk is named.
        settings.match_perk = 0;
        assert!(!needs_match(&settings, &match_rod, 50));
    }

    #[test]
    fn bait_size_class_comes_from_the_item() {
        assert_eq!(bait_min_grams("<base><basePar>150/1/0</basePar></base>"), 500.0);
        assert_eq!(bait_min_grams("<base><basePar>120/2/0</basePar></base>"), 3000.0);
        assert_eq!(bait_min_grams("<base><basePar>150/3/0</basePar></base>"), 7000.0);
        assert_eq!(bait_min_grams("<base><basePar>110/0/0</basePar></base>"), 0.0);
        assert_eq!(bait_min_grams("<base><basePar>105/1010/0</basePar></base>"), 0.0);
        assert_eq!(bait_min_grams("<base></base>"), 0.0);
    }

    #[test]
    fn a_bait_too_big_lets_the_fish_go() {
        assert_eq!(drop_chance(0.0, 100.0), 0.0);
        assert_eq!(drop_chance(500.0, 500.0), 0.0);
        assert!((drop_chance(1000.0, 500.0) - 0.2).abs() < 1e-3);
        assert_eq!(drop_chance(20000.0, 30.0), 1.0);
    }

    #[test]
    fn wrong_bait_gets_no_bite() {
        let table = FishTable::for_tests(vec![species()], 4);
        let conditions = Conditions { bait: Some(7), max_grams: f64::INFINITY, depth: 50.0, bottom: 100.0, night: false };
        assert!(candidates(&table, &settings(), 4, &conditions).is_empty());
        let conditions = Conditions { bait: Some(1010), max_grams: f64::INFINITY, depth: 50.0, bottom: 100.0, night: false };
        assert_eq!(candidates(&table, &settings(), 4, &conditions).len(), 1);
    }

    fn gear(id: i32, test: &str) -> crate::config::CatalogItem {
        crate::config::CatalogItem {
            id,
            kind: 1,
            cost: 0,
            durability: 1.0,
            stacks: false,
            shop_count: 1,
            max_count: 1,
            premium_cost: 0, xml: format!("<basePar>{test}</basePar>"), refine: String::new(), name: String::new(), cost_item: [0, 0], ..Default::default()
        }
    }

    fn held(id: i64, bag: i32, cell: i32, template: i32) -> ItemEntry {
        ItemEntry { id, bag, cell, count: 1, durability: 1.0, template, param: 0, parts: [0; 4], ..Default::default() }
    }

    #[test]
    fn the_weakest_part_of_the_tackle_limits_the_fish() {
        let catalog = Catalog::new(vec![gear(1, "1.5/2.2/150"), gear(2, "1/0/1"), gear(3, "2/0.15/30"), gear(4, "100/1/0"), gear(5, "6/0/5")]);
        let test = |item: &ItemEntry| catalog.get(item.template).and_then(|found| test_kg(&found.xml));
        let mut items = vec![held(10, 100, 1, 1), held(11, 100, 2, 2), held(12, 100, 3, 3), held(13, 100, 20, 4)];
        assert_eq!(tackle_limit(&test, &items, 13, 1.5), 1500.0);
        assert_eq!(tackle_limit(&test, &items, 13, 0.0), f64::INFINITY);
        assert_eq!(tackle_limit(&test, &items, 99, 1.5), f64::INFINITY);
        items[1].template = 5;
        assert_eq!(tackle_limit(&test, &items, 13, 1.5), 2250.0);
    }

    #[test]
    fn a_fish_too_heavy_for_the_tackle_comes_up_lighter() {
        let species = species();
        assert_eq!(fit_to_tackle(&species, (800, 0), 1500.0, 0.5), (800, 0));
        assert_eq!(fit_to_tackle(&species, (4000, LARGE_CLASS), 1500.0, 1.0), (1500, LARGE_CLASS));
        assert_eq!(fit_to_tackle(&species, (4000, LARGE_CLASS), 1500.0, 0.0), (100, 0));
    }

    #[test]
    fn species_too_heavy_for_the_tackle_do_not_bite() {
        let table = FishTable::for_tests(vec![species()], 4);
        let conditions = Conditions { bait: Some(1010), max_grams: 50.0, depth: 50.0, bottom: 100.0, night: false };
        assert!(candidates(&table, &settings(), 4, &conditions).is_empty());
    }

    #[test]
    fn attractive_bait_bites_more_often() {
        assert_eq!(attractiveness("<basePar>120/1/0</basePar>"), 1.2);
        assert_eq!(attractiveness("<basePar>90</basePar>"), 0.9);
        assert_eq!(attractiveness("<weight>1</weight>"), 1.0);
        let mut settings = settings();
        assert!((attracted(&settings, 0.3, 1.2) - 0.36).abs() < 1e-9);
        assert!((attracted(&settings, 0.3, 0.9) - 0.27).abs() < 1e-9);
        assert_eq!(attracted(&settings, 0.9, 1.5), 1.0);
        settings.bait_attraction = 0.0;
        assert_eq!(attracted(&settings, 0.3, 1.5), 0.3);
    }
}
