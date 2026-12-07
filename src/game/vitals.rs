//! Health, stamina, radiation resistance, food and water.

use std::time::Instant;

use anyhow::Result;

use std::collections::BTreeMap;

use super::{Conn, Outcome, Player, Session, active, character, chat, death, effects, fishing, fridge, inventory, mail, perks, scripts, titles, travel};
use crate::afc::{AfcMessage, AfcWriter};
use crate::config::{DoctorSettings, ProgressionSettings, Settings, VitalsSettings};
use crate::messages as msg;
use crate::storage::{CharacterData, Vitals};
use crate::world::World;

const COUNT: usize = 5;
const LIFE: usize = 0;
const STAMINA: usize = 1;
const RADIATION: usize = 2;
const FOOD: usize = 3;
const WATER: usize = 4;
/// The client's order of the five: health, radiation resistance, stamina, food,
/// water (labels gi_uinf_5..9 of its character info, and the order case 1000 and
/// the character card are read in).
const CLIENT_ORDER: [usize; COUNT] = [LIFE, RADIATION, STAMINA, FOOD, WATER];

/// The five values in the order the client reads them.
pub fn for_client<T: Copy>(values: [T; COUNT]) -> [T; COUNT] {
    CLIENT_ORDER.map(|index| values[index])
}

const CLOTHING_BAG: i32 = 60;
const SUIT_KIND: i32 = 33;

const FOOD_KIND: i32 = 21;
const DRINK_KIND: i32 = 22;
const MEDICINE_KIND: i32 = 23;

pub fn maxima(progression: &ProgressionSettings, level: i32) -> [f32; COUNT] {
    let mut maxima = [progression.base_vital as f32; COUNT];
    for (max, per_level) in maxima.iter_mut().zip(&progression.vitals_per_level) {
        *max += ((level - 1) * per_level) as f32;
    }
    maxima
}

/// A chair is worn like clothing and sat on where the character stands.
const CHAIR_KIND: i32 = 36;

/// What the chair the character carries gives back a second while they sit on
/// it: the second number of its `basePar`, which the client shows as
/// «Восстановление энергии сидя: {0}/сек». Nothing without a chair — the
/// client needs one to sit down at all.
fn chair_rest(world: &World, character: &CharacterData) -> f32 {
    character
        .items
        .iter()
        .filter(|item| world.settings.bags.worn_bags.contains(&item.bag))
        .filter(|item| world.catalog.get(item.template).is_some_and(|template| template.kind == CHAIR_KIND))
        .map(|item| fishing::base_par(&inventory::item_xml(world, item), 1))
        .fold(0.0, f32::max)
}

/// Skills that raise scales: Атлетика food, life and stamina, Сталкер radiation
/// resistance and water, each by its `val` per level.
const SCALE_SKILLS: [(i32, &[usize]); 2] = [(110, &[FOOD, LIFE, STAMINA]), (140, &[RADIATION, WATER])];

fn skill_bonus(settings: &Settings, levels: &BTreeMap<i32, i32>) -> [f32; COUNT] {
    let mut bonus = [0.0; COUNT];
    for (perk, scales) in SCALE_SKILLS {
        let per_level = settings.skill_tree.get(perk).map_or(0.0, |node| node.effect[0]);
        let gain = per_level * f64::from(levels.get(&perk).copied().unwrap_or(0));
        for scale in scales {
            bonus[*scale] += gain as f32;
        }
    }
    bonus
}

/// The character's maxima with what skills and gear add.
pub fn limits(settings: &Settings, catalog: &crate::config::Catalog, character: &CharacterData) -> [f32; COUNT] {
    let bonus = skill_bonus(settings, &perks::levels(settings, catalog, character));
    let mut limits = maxima(&settings.progression, character.level);
    for (max, extra) in limits.iter_mut().zip(bonus) {
        *max += extra;
    }
    limits
}

/// A character who has never been in the game: every scale at its top and a
/// full purse of work points, as a new character starts in the original
/// (ticket #17). Work points come back by themselves, so only the very first
/// time needs them given.
pub fn full(settings: &Settings, level: i32) -> Vitals {
    Vitals { values: maxima(&settings.progression, level), work_points: settings.vitals.max_work_points }
}

/// Puts every scale back to its top, work points aside: what a new level does.
pub fn refill(settings: &Settings, catalog: &crate::config::Catalog, character: &mut CharacterData) {
    let limits = limits(settings, catalog, character);
    match character.vitals.as_mut() {
        Some(vitals) => vitals.values = limits,
        None => character.vitals = Some(Vitals { values: limits, work_points: 0.0 }),
    }
}

struct Passing {
    seconds: f32,
    /// Radiation and aggressive environment that get through the suit.
    radiation: f32,
    aggression: f32,
    resting: bool,
    /// Life and stamina a second from the regeneration effects of food.
    regeneration: [f32; 2],
    /// Running, which spends stamina.
    running: bool,
    /// Stamina a second from the chair the character is sitting on.
    sitting: f32,
}

fn advance(settings: &VitalsSettings, maxima: &[f32; COUNT], vitals: &mut Vitals, passing: &Passing) {
    let seconds = passing.seconds;
    let minutes = seconds / 60.0;
    let values = &mut vitals.values;

    let hunger = 1.0 + (passing.radiation + passing.aggression) * settings.environment_hunger_percent / 100.0;
    let thirst = if values[FOOD] <= 0.0 { settings.no_food_water_factor } else { 1.0 };
    values[WATER] -= settings.water_per_minute * thirst * hunger * minutes;
    values[FOOD] -= settings.food_per_minute * hunger * minutes;
    values[RADIATION] -= passing.radiation * settings.radiation_per_minute_per_point * minutes;
    if values[WATER] <= 0.0 {
        values[LIFE] -= settings.no_water_life_per_second * seconds;
    }
    if values[RADIATION] <= 0.0 {
        values[LIFE] -= settings.no_resistance_life_per_second * seconds;
    }
    if passing.resting && values[FOOD] >= settings.rest_needs_food {
        values[STAMINA] += settings.rest_stamina_per_minute * minutes;
    }
    values[STAMINA] += passing.sitting * seconds;
    if passing.running {
        // The client stops the run itself at this much left, so taking the
        // scale below it would only be the server's own doing.
        let floor = settings.run_needs_stamina.min(values[STAMINA]);
        values[STAMINA] = (values[STAMINA] - settings.run_stamina_per_second * seconds).max(floor);
    }
    values[LIFE] += passing.regeneration[0] * seconds;
    values[STAMINA] += passing.regeneration[1] * seconds;
    vitals.work_points = (vitals.work_points + settings.work_points_per_minute * minutes).min(settings.max_work_points);
    keep_in_range(maxima, vitals);
}

fn keep_in_range(maxima: &[f32; COUNT], vitals: &mut Vitals) {
    for (value, max) in vitals.values.iter_mut().zip(maxima) {
        *value = value.clamp(0.0, *max);
    }
}

/// How far up its base's range a fishing point stands: its own share by day,
/// with the night's on top after dark, and never past the top.
fn share_at(settings: &VitalsSettings, location: i32, night: bool) -> f32 {
    let own = settings.points.get(&location).copied().unwrap_or(settings.point_share);
    (own + if night { settings.night_share } else { 0.0 }).clamp(0.0, 1.0)
}

/// Radiation and aggressive environment where the character stands: its point's
/// place in the base's range, nothing inside a base. The guide gives one range
/// per base («от 5 до 35»), and the points of a base spread over it — they read
/// the same on every point until 0.12.9 (ticket #11).
fn background(conn: &Conn, location: i32) -> [f32; 2] {
    let settings = &conn.world.settings;
    let Some(base) = travel::base_of(&settings.bases, location) else {
        return [0.0; 2];
    };
    let share = share_at(&settings.vitals, location, fishing::is_night(&settings.fishing));
    let at = |table: &BTreeMap<i32, [f32; 2]>| table.get(&base).map_or(0.0, |[low, high]| low + (high - low) * share);
    [at(&settings.vitals.radiation), at(&settings.vitals.aggression)]
}

/// The worn suit's protection from radiation and aggressive environment: the
/// first two numbers of its `basePar` (the client's «wpn_dress1», «wpn_dress2»).
pub fn protection(world: &World, character: &CharacterData) -> [f32; 2] {
    character
        .items
        .iter()
        .filter(|item| item.bag == CLOTHING_BAG && world.catalog.get(item.template).is_some_and(|template| template.kind == SUIT_KIND))
        .map(|item| scripts::base_par(&inventory::item_xml(world, item)))
        .fold([0.0; 2], |best, [radiation, aggression, _]| [best[0].max(radiation as f32), best[1].max(aggression as f32)])
}

/// What gets through a suit (guide 1102257736): all above its protection and
/// a third of the rest, «Р-Зщ=ПР, Зщ/3=ОР, ПР+ОР=ОУ; если Зщ больше Р, ОУ=Р/3».
pub fn felt(level: f32, protection: f32) -> f32 {
    (level - protection).max(0.0) + level.min(protection) / 3.0
}

/// Case 1001 when the location's numbers change. The weather in it stays
/// clear: the server has none of its own.
async fn show_environment(conn: &Conn, player: &mut Player, levels: [f32; 2]) -> Result<()> {
    let shown = levels.map(|level| level.round() as i32);
    if player.environment == Some(shown) {
        return Ok(());
    }
    player.environment = Some(shown);
    let mut w = AfcWriter::new();
    for _ in 0..5 {
        w.single(0.0);
    }
    w.int32(shown[0]).int32(shown[1]);
    conn.send(msg::WEATHER, w.finish()).await?;
    conn.log(&format!("   -> 1001 radiation {}, aggressive environment {}", shown[0], shown[1]));
    Ok(())
}

/// Runs off the client's regular traffic, so it stops when the client does.
pub async fn tick(session: &mut Session) -> Result<()> {
    let Some(player) = session.player.as_mut() else {
        return Ok(());
    };
    if player.dead {
        return Ok(());
    }
    let conn = &session.conn;
    let settings = &conn.world.settings;
    let seconds = player.last_tick.elapsed().as_secs_f32();
    if seconds < settings.vitals.tick_seconds {
        return Ok(());
    }
    player.last_tick = Instant::now();
    character::count_time(&mut player.data, seconds);

    let levels = background(conn, player.location);
    let [radiation, aggression] = protection(&conn.world, &player.data);
    let passing = Passing {
        seconds,
        radiation: felt(levels[0], radiation),
        aggression: felt(levels[1], aggression),
        resting: player.last_active.elapsed().as_secs_f32() >= settings.vitals.rest_after_seconds,
        regeneration: effects::regeneration(&player.data),
        running: player.running,
        sitting: if player.sitting { chair_rest(&conn.world, &player.data) } else { 0.0 },
    };
    show_environment(conn, player, levels).await?;
    conn.world.publish(crate::world::LiveCharacter {
        data: player.data.clone(),
        connection: conn.number,
        base: travel::current_base(settings, player),
        location: player.location,
        entered_at: player.entered_at,
        dead: player.dead,
        casts: player.casts.clone(),
    });
    mail::check(conn, player).await?;
    let limits = limits(settings, &conn.world.catalog, &player.data);
    if let Some(vitals) = player.data.vitals.as_mut() {
        advance(&settings.vitals, &limits, vitals, &passing);
    }
    send(conn, player).await?;
    if death::is_dead(&player.data) {
        return death::die(conn, player).await;
    }

    if player.last_save.elapsed().as_secs_f32() >= settings.vitals.save_every_seconds {
        player.last_save = Instant::now();
        conn.save(player).await?;
    }
    Ok(())
}

/// Case 1000: five floats, an unused vector, work points, an unused float.
pub async fn send(conn: &Conn, player: &Player) -> Result<()> {
    let Some(vitals) = &player.data.vitals else {
        return Ok(());
    };
    let mut w = AfcWriter::new();
    for value in for_client(vitals.values) {
        w.single(value);
    }
    w.double(0.0).double(0.0).double(0.0).single(vitals.work_points).single(0.0);
    conn.send(msg::VITALS, w.finish()).await
}

/// The client asks about bites over and over while the bait is in the water,
/// so this interrupts resting but costs nothing.
pub fn keep_busy(player: &mut Player) {
    player.last_active = Instant::now();
}

pub fn tire(player: &mut Player, amount: f32) {
    keep_busy(player);
    if let Some(vitals) = player.data.vitals.as_mut() {
        vitals.values[STAMINA] = (vitals.values[STAMINA] - amount).max(0.0);
    }
}

/// The doctor's treatment, within the character's limits.
pub fn heal(settings: &Settings, catalog: &crate::config::Catalog, character: &mut CharacterData, doctor: &DoctorSettings) {
    let limits = limits(settings, catalog, character);
    if let Some(vitals) = character.vitals.as_mut() {
        vitals.values[LIFE] += doctor.life;
        vitals.values[RADIATION] += doctor.radiation;
        vitals.values[FOOD] += doctor.food;
        vitals.values[WATER] += doctor.water;
        keep_in_range(&limits, vitals);
    }
}

/// Work points for a landed fish, up to the most a character holds.
pub fn reward_catch(settings: &VitalsSettings, player: &mut Player, grams: i32) {
    if let Some(vitals) = player.data.vitals.as_mut() {
        let gained = settings.work_points_per_kg * (grams / 1000) as f32;
        vitals.work_points = (vitals.work_points + gained).min(settings.max_work_points.max(vitals.work_points));
    }
}

/// The effect using a thing of this kind switches on, which holds back the
/// next one of the same kind: «Сытость» after food, «Отсутствие жажды» after a
/// drink, «Интоксикация» after medicine (icons 23-25).
fn guard_of(kind: i32) -> Option<i32> {
    match kind {
        FOOD_KIND => Some(effects::SATIETY),
        DRINK_KIND => Some(effects::NO_THIRST),
        MEDICINE_KIND => Some(effects::INTOXICATION),
        _ => None,
    }
}

/// What each of the three `basePar` numbers changes, as the item's tooltip says.
fn targets(kind: i32) -> Option<[usize; 3]> {
    match kind {
        FOOD_KIND => Some([FOOD, WATER, RADIATION]),
        DRINK_KIND => Some([FOOD, WATER, STAMINA]),
        MEDICINE_KIND => Some([LIFE, RADIATION, STAMINA]),
        _ => None,
    }
}

fn effect(kind: i32, xml: &str) -> Option<[(usize, f32); 3]> {
    let targets = targets(kind)?;
    let numbers = xml.split_once("<basePar>")?.1.split('<').next()?;
    let mut numbers = numbers.split('/').map(|number| number.parse::<f32>().unwrap_or(0.0));
    Some(targets.map(|target| (target, numbers.next().unwrap_or(0.0))))
}

/// Client: long item. It takes the piece away itself and expects no reply, only
/// the new values.
pub async fn use_item(session: &mut Session, message: &AfcMessage) -> Result<Outcome> {
    let id = message.reader().int64()?;
    let player = active(&mut session.player)?;
    let conn = &session.conn;
    let settings = &conn.world.settings;

    let Some(template) = player.data.items.iter().find(|item| item.id == id).map(|item| item.template) else {
        conn.log(&format!("   use: character has no item {id}"));
        return Ok(Outcome::Unanswered);
    };
    if template == settings.fridge.card {
        let base = fridge::use_card(settings, player);
        inventory::remove_one(&mut player.data, id);
        conn.save(player).await?;
        conn.log(&format!("   fridge card used at base {base}"));
        return Ok(Outcome::Answered);
    }
    let kind = conn.world.catalog.get(template).map_or(0, |item| item.kind);
    let found = conn.world.catalog.get(template).and_then(|item| effect(item.kind, &item.xml));
    let Some(changes) = found else {
        conn.log(&format!("   use: item {template} is not food or medicine"));
        return Ok(Outcome::Unanswered);
    };

    // The icons say what the three effects do to the next helping: «Эффекты
    // пищи снижены на [X]% а доп. эффекты не применяются». So a second meal
    // straight after the first fills the scales less and gives no bonuses at
    // all, and the full helping is worth waiting for.
    let guard = guard_of(kind);
    let held_back = guard.map_or(0, |effect| effects::percent(&player.data, effect));
    let share = 1.0 - (held_back as f32 / 100.0).clamp(0.0, 1.0);

    let limits = limits(settings, &conn.world.catalog, &player.data);
    if let Some(vitals) = player.data.vitals.as_mut() {
        for (target, change) in changes {
            vitals.values[target] += change * share;
        }
        keep_in_range(&limits, vitals);
    }
    inventory::remove_one(&mut player.data, id);
    match kind {
        FOOD_KIND => titles::count(player, "eat", 1),
        DRINK_KIND => titles::count(player, "drink", 1),
        _ => {}
    }
    conn.save(player).await?;
    send(conn, player).await?;
    // The timed half of the item: regeneration, «Обучение», «Изучение навыков».
    // The client lists it in the tooltip under «Эффекты при использовании», and
    // until now the server threw it away, so food only filled the scales.
    let xml = conn.world.catalog.get(template).map(|item| item.xml.clone()).unwrap_or_default();
    if held_back == 0 {
        for (effect, force, seconds) in effects::of_item(&xml) {
            if let Some(told) = effects::start(conn, player, effect, force, seconds).await? {
                chat::system(conn, &told).await?;
            }
        }
    } else if !effects::of_item(&xml).is_empty() {
        chat::system(conn, "Ещё не прошло — эффекты этой порции не подействовали.").await?;
    }
    if let Some(effect) = guard {
        let (percent, minutes) = (settings.vitals.after_use_percent, settings.vitals.after_use_minutes);
        if percent > 0 && minutes > 0 {
            effects::start(conn, player, effect, percent, minutes * 60).await?;
        }
    }
    conn.log(&format!(
        "   -> 1000 used item {template}{}",
        if held_back > 0 { format!(", held back by {held_back}%") } else { String::new() }
    ));
    Ok(Outcome::Answered)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::CatalogItem;
    use crate::game::probe::Probe;
    use crate::storage::ItemEntry;

    /// Bread of its own, with a timed bonus like the soups carry.
    fn bread() -> CatalogItem {
        let xml = r#"<wpn_add><base><wtype>21</wtype><basePar>40/10/0</basePar><defDur>1</defDur></base><use_effect><effect id="19" value="8/0/0" time="3600" /></use_effect></wpn_add>"#;
        CatalogItem { id: 9001, kind: FOOD_KIND, xml: xml.to_owned(), stacks: false, ..Default::default() }
    }

    /// «Сытость»: «Эффекты пищи снижены на [X]% а доп. эффекты не применяются».
    #[tokio::test]
    async fn a_second_helping_straight_away_is_held_back() {
        let mut game = Probe::with_catalog(vec![bread()]).await;
        let piece = |id| ItemEntry { id, bag: 4, cell: id as i32, count: 1, durability: 1.0, template: 9001, param: 0, parts: [0; 4], ..Default::default() };
        let empty = Vitals { values: [100.0, 0.0, 100.0, 0.0, 100.0], work_points: 0.0 };
        game.enter(CharacterData { level: 10, base: 1, items: vec![piece(1), piece(2)], vitals: Some(empty), ..Default::default() })
            .await;

        let mut w = AfcWriter::new();
        w.int64(1);
        assert_eq!(game.client(msg::ITEM_USE, w.finish()).await, Outcome::Answered);
        let player = game.session.player.as_ref().expect("in the game");
        // The whole helping, and the bonus it carries.
        assert_eq!(player.data.vitals.as_ref().unwrap().values[FOOD], 40.0);
        assert_eq!(effects::percent(&player.data, effects::REGENERATION), 8);
        let full = effects::percent(&player.data, effects::SATIETY);
        assert_eq!(full, game.session.conn.world.settings.vitals.after_use_percent);

        let mut w = AfcWriter::new();
        w.int64(2);
        assert_eq!(game.client(msg::ITEM_USE, w.finish()).await, Outcome::Answered);
        let player = game.session.player.as_ref().expect("in the game");
        // Half of it this time, by the shipped 50%, and «Сытость» holds.
        assert_eq!(player.data.vitals.as_ref().unwrap().values[FOOD], 40.0 + 40.0 * (1.0 - full as f32 / 100.0));
        assert_eq!(effects::percent(&player.data, effects::SATIETY), full);
    }

    fn settings() -> VitalsSettings {
        VitalsSettings {
            tick_seconds: 5.0,
            save_every_seconds: 30.0,
            food_per_minute: 1.0,
            water_per_minute: 1.0,
            no_food_water_factor: 3.0,
            no_water_life_per_second: 0.2,
            no_resistance_life_per_second: 0.1,
            rest_stamina_per_minute: 6.0,
            rest_after_seconds: 30.0,
            rest_needs_food: 30.0,
            run_stamina_per_second: 1.0,
            run_needs_stamina: 5.0,
            radiation_per_minute_per_point: 0.1,
            death_experience_percent: 10.0,
            respawn_percent: 50.0,
            work_points_per_minute: 10.0,
            work_points_per_kg: 1.0,
            max_work_points: 3000.0,
            radiation: Default::default(),
            aggression: Default::default(),
            points: Default::default(),
            point_share: 0.25,
            night_share: 0.5,
            environment_hunger_percent: 1.0,
            after_use_percent: 50,
            after_use_minutes: 20,
        }
    }


    const LIMITS: [f32; COUNT] = [100.0; COUNT];

    fn vitals(values: [f32; COUNT]) -> Vitals {
        Vitals { values, work_points: 0.0 }
    }

    fn after_a_minute(start: [f32; COUNT], radiation: f32, resting: bool) -> Vitals {
        let mut vitals = vitals(start);
        advance(&settings(), &LIMITS, &mut vitals, &Passing { seconds: 60.0, radiation, aggression: 0.0, resting, regeneration: [0.0; 2], running: false, sitting: 0.0 });
        vitals
    }

    fn after_a_minute_of(start: [f32; COUNT], running: bool, sitting: f32) -> Vitals {
        let mut vitals = vitals(start);
        let passing = Passing {
            seconds: 60.0,
            radiation: 0.0,
            aggression: 0.0,
            resting: false,
            regeneration: [0.0; 2],
            running,
            sitting,
        };
        advance(&settings(), &LIMITS, &mut vitals, &passing);
        vitals
    }

    /// Ticket #17: running spent nothing and a chair gave nothing back.
    #[test]
    fn running_spends_stamina_and_a_chair_gives_it_back() {
        // A second a point: a minute of running takes sixty.
        assert_eq!(after_a_minute_of([100.0, 100.0, 50.0, 100.0, 100.0], true, 0.0).values[STAMINA], 40.0);
        // The client stops the run at five left, so the server stops there too.
        assert_eq!(after_a_minute_of([100.0, 20.0, 50.0, 100.0, 100.0], true, 0.0).values[STAMINA], 5.0);
        // Below it already, running takes nothing more.
        assert_eq!(after_a_minute_of([100.0, 2.0, 50.0, 100.0, 100.0], true, 0.0).values[STAMINA], 2.0);
        // «Простой стул» gives one a second, and no higher than the top.
        assert_eq!(after_a_minute_of([100.0, 10.0, 50.0, 100.0, 100.0], false, 1.0).values[STAMINA], 70.0);
        assert_eq!(after_a_minute_of([100.0, 90.0, 50.0, 100.0, 100.0], false, 1.0).values[STAMINA], LIMITS[STAMINA]);
    }

    #[test]
    fn food_and_water_run_down_and_work_points_grow() {
        let result = after_a_minute([100.0, 50.0, 100.0, 100.0, 100.0], 0.0, false);
        assert_eq!(result.values, [100.0, 50.0, 100.0, 99.0, 99.0]);
        assert_eq!(result.work_points, 10.0);
    }

    #[test]
    fn without_food_water_goes_three_times_faster() {
        assert_eq!(after_a_minute([100.0, 50.0, 100.0, 0.0, 100.0], 0.0, false).values[WATER], 97.0);
    }

    #[test]
    fn without_water_life_drains() {
        let result = after_a_minute([100.0, 50.0, 100.0, 100.0, 0.0], 0.0, false);
        assert!((result.values[LIFE] - 88.0).abs() < 0.001);
    }

    #[test]
    fn life_runs_out_at_zero() {
        assert_eq!(after_a_minute([2.0, 50.0, 100.0, 100.0, 0.0], 0.0, false).values[LIFE], 0.0);
    }

    #[test]
    fn resting_needs_enough_food() {
        assert_eq!(after_a_minute([100.0, 50.0, 100.0, 80.0, 100.0], 0.0, true).values[STAMINA], 56.0);
        assert_eq!(after_a_minute([100.0, 50.0, 100.0, 20.0, 100.0], 0.0, true).values[STAMINA], 50.0);
        assert_eq!(after_a_minute([100.0, 50.0, 100.0, 80.0, 100.0], 0.0, false).values[STAMINA], 50.0);
    }

    #[test]
    fn a_suit_lets_through_what_is_above_it_and_a_third_of_the_rest() {
        // The guide's example: 60/30 in a 40/40 suit is 33.3 radiation and 10 aggressive.
        assert!((felt(60.0, 40.0) - 33.333).abs() < 0.01);
        assert!((felt(30.0, 40.0) - 10.0).abs() < 0.01);
        assert_eq!(felt(50.0, 0.0), 50.0);
    }

    #[test]
    fn the_environment_makes_one_hungry_and_thirsty() {
        let mut vitals = vitals([100.0; COUNT]);
        advance(&settings(), &LIMITS, &mut vitals, &Passing { seconds: 60.0, radiation: 0.0, aggression: 100.0, resting: false, regeneration: [0.0; 2], running: false, sitting: 0.0 });
        assert_eq!((vitals.values[FOOD], vitals.values[WATER]), (98.0, 98.0));
    }

    #[test]
    fn radiation_wears_down_resistance() {
        assert_eq!(after_a_minute([100.0, 50.0, 100.0, 100.0, 100.0], 20.0, false).values[RADIATION], 98.0);
    }

    #[test]
    fn the_three_numbers_depend_on_the_kind_of_item() {
        let xml = "<base><basePar>10/-15/5</basePar></base>";
        assert_eq!(effect(21, xml), Some([(FOOD, 10.0), (WATER, -15.0), (RADIATION, 5.0)]));
        assert_eq!(effect(22, xml), Some([(FOOD, 10.0), (WATER, -15.0), (STAMINA, 5.0)]));
        assert_eq!(effect(23, xml), Some([(LIFE, 10.0), (RADIATION, -15.0), (STAMINA, 5.0)]));
        assert_eq!(effect(1, xml), None);
    }

    #[test]
    fn the_client_gets_radiation_before_stamina() {
        assert_eq!(for_client([1, 2, 3, 4, 5]), [1, 3, 2, 4, 5]);
    }

    /// Ticket #11: every point of a base read the same, and the panel only
    /// ever showed two numbers for the whole base. A point stands where its
    /// own share puts it in the base's range, and the night lifts it.
    #[test]
    fn each_point_stands_at_its_own_place_in_the_bases_range() {
        let mut settings = settings();
        settings.points = [(61, 0.0), (64, 0.5), (65, 1.0)].into();

        let at = |location, night| share_at(&settings, location, night);
        assert_eq!(at(61, false), 0.0, "the quiet one sits at the bottom");
        assert_eq!(at(64, false), 0.5);
        assert_eq!(at(65, false), 1.0);
        assert_eq!(at(66, false), 0.25, "a point the map does not name takes the usual share");
        assert_eq!(at(61, true), 0.5, "the night lifts every one of them");
        assert_eq!(at(65, true), 1.0, "and none of them past the top");
    }

    /// And the ranges the release ships turn those shares into numbers that
    /// differ from point to point.
    #[test]
    fn the_shipped_ranges_read_differently_on_two_points_of_one_base() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/config/settings.json");
        let settings: crate::config::Settings = af2_server::files::read_commented(std::path::Path::new(path)).expect("settings");
        let vitals = &settings.vitals;
        // Карасиный пруд: «на среднем и верхнем прудах повышенная по сравнению
        // с остальными локациями» (гайд 1102257736).
        let [low, high] = vitals.radiation[&6];
        let on = |location| low + (high - low) * share_at(vitals, location, false);
        assert!(on(64) > on(61), "the middle pond is the dirtier of the two");
        assert!(on(65) > on(64), "and the upper one dirtier still");
        assert!(on(61) >= low && on(65) <= high, "both stay inside the base's range");
        // Дельта: «Нефтебаза: зона отдыха с 0 радиацией».
        let [low, high] = vitals.radiation[&8];
        assert_eq!(low + (high - low) * share_at(vitals, 81, false), low);
    }

    #[test]
    fn every_whole_kilogram_caught_gives_a_work_point() {
        let mut player = Player::new(CharacterData { vitals: Some(vitals([100.0; COUNT])), ..Default::default() });
        reward_catch(&settings(), &mut player, 2900);
        assert_eq!(player.data.vitals.as_ref().unwrap().work_points, 2.0);
        reward_catch(&settings(), &mut player, 900);
        assert_eq!(player.data.vitals.as_ref().unwrap().work_points, 2.0);
    }
}
