//! Logging in, the character screen, entering the world, levels.

use anyhow::{Context, Result};
use chrono::Local;

use super::{Account, Conn, Outcome, Player, Session, board, cards, death, effects, inventory, keepnet, panels, perks, skills, titles, travel, vip, vitals};
use crate::afc::{AfcMessage, AfcReader, AfcWriter};
use crate::messages as msg;
use crate::storage::{CharacterData, ItemEntry};

/// Ergs spent in all, for the patrons' rating.
pub const ERGS_SPENT: &str = "ergs_spent";

/// Takes ergs and remembers them for the patrons' rating.
pub fn spend_premium(character: &mut CharacterData, amount: i64) {
    character.premium -= amount;
    if amount > 0 {
        let spent = character.quest_values.entry(ERGS_SPENT.into()).or_insert(0);
        *spent = spent.saturating_add(i32::try_from(amount).unwrap_or(i32::MAX));
    }
}

/// The client only lets a player enter the world when the login reply carries a
/// non-empty token, so a client without a Steam id still needs one.
const ANONYMOUS_KEY: &str = "local";

/// The first entry is the sex, 1 for a man; the rest pick the first palette entry.
const APPEARANCE: [u8; 17] = [1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
/// The original's limit, from the client's (never shown) «Слишком много персонажей!».
const MOST_CHARACTERS: usize = 5;
const LONGEST_NAME: usize = 12;

fn appearance_of(stored: &[u8]) -> &[u8] {
    if stored.is_empty() { &APPEARANCE } else { stored }
}

/// The client's own check: letters of one alphabet, digits and `_`, at most
/// twelve characters.
fn name_allowed(name: &str) -> bool {
    let fits = |letter: fn(char) -> bool| name.chars().all(|c| letter(c) || c.is_ascii_digit() || c == '_');
    let cyrillic = |c: char| matches!(c, 'а'..='я' | 'А'..='Я' | 'ё' | 'Ё');
    let latin = |c: char| c.is_ascii_alphabetic();
    !name.is_empty() && name.chars().count() <= LONGEST_NAME && (fits(cyrillic) || fits(latin))
}


/// Client: long marker, string name, string password, string Steam id, string
/// device id, string Steam persona, bool Steam login, int pin.
///
/// The Steam id is what the client says it is: nothing proves it yet.
pub async fn login(session: &mut Session, message: &AfcMessage) -> Result<Outcome> {
    let mut r = message.reader();
    r.int64()?;
    r.string()?;
    r.string()?;
    let steam_id = r.string()?;
    r.string()?;
    r.string()?;

    let key = if steam_id.is_empty() { ANONYMOUS_KEY } else { &steam_id };
    let id = session.conn.world.store.account_for(key).await?;
    session.account = Some(Account { id });

    let mut w = AfcWriter::new();
    w.string("Ok").int32(id as i32).string(key).int32(0);
    session.conn.send(msg::LOGIN, w.finish()).await?;
    session.conn.log(&format!("   -> 90 login ok, account {id}"));
    Ok(Outcome::Answered)
}

/// Case 105: long credits, long premium, then the server's date and time.
pub async fn currency(session: &mut Session) -> Result<Outcome> {
    let character = &session.conn.world.settings.character;
    let (money, premium) = match &session.player {
        Some(player) => (player.data.money, player.data.premium),
        None => (character.starting_money, character.premium_money),
    };

    let mut w = AfcWriter::new();
    w.int64(money).int64(premium).date_time(Local::now().naive_local());
    session.conn.send(msg::CURRENCY, w.finish()).await?;
    session.conn.log(&format!("   -> 105 currency {money}/{premium}"));
    Ok(Outcome::Answered)
}

/// Case 110, then 111 (the character screen). An account with no characters
/// goes to the creator instead (112).
pub async fn list(session: &mut Session) -> Result<Outcome> {
    let account = session.account.as_ref().context("character list before login")?.id;
    let characters = session.conn.world.store.list_characters(account).await?;
    if characters.is_empty() {
        let mut w = AfcWriter::new();
        w.int32(0);
        session.conn.send(msg::CREATOR, w.finish()).await?;
        session.conn.log("   -> 112 no characters: the creator");
        return Ok(Outcome::Answered);
    }
    send_list(session).await
}

/// The character screen again: after «Отмена» in the creator, or a new character.
async fn send_list(session: &mut Session) -> Result<Outcome> {
    let account = session.account.as_ref().context("character list before login")?.id;
    let world = session.conn.world.clone();
    let characters = world.store.list_characters(account).await?;
    let start_base = world.settings.character.start_base;
    let mut w = AfcWriter::new();
    for character in &characters {
        w.int64(character.id).string(&character.name).int32(character.level);
        w.int32(0); // short costume id
        // Where this one was left, not where everyone starts; location 0 is
        // standing on the base, which is where a character always comes back.
        let base = if character.base > 0 { character.base } else { start_base };
        w.int32(base).int32(0);
        w.int64(0);
        let appearance = appearance_of(&character.appearance);
        w.int32(appearance.len() as i32).bytes(appearance);
    }
    session.conn.send(msg::CHARACTER_LIST, w.finish()).await?;
    session.conn.send(msg::ENTER_WORLD, Vec::new()).await?;
    session.conn.log(&format!("   -> 110 {} character(s), 111 enter world", characters.len()));
    Ok(Outcome::Answered)
}

/// Case 112 from the creator: «Отмена», back to the character screen.
pub async fn cancel_creator(session: &mut Session) -> Result<Outcome> {
    send_list(session).await
}

/// Case 115: string name → bool free.
pub async fn check_name(session: &mut Session, message: &AfcMessage) -> Result<Outcome> {
    let name = message.reader().string()?.trim().to_owned();
    let free = name_allowed(&name) && !session.conn.world.store.name_taken(&name).await?;
    let mut w = AfcWriter::new();
    w.boolean(free);
    session.conn.send(msg::NAME_CHECK, w.finish()).await?;
    session.conn.log(&format!("   -> 115 name \"{name}\" free: {free}"));
    Ok(Outcome::Answered)
}

/// Case 120: string name, int 0, int sex, then the appearance bytes to the end.
pub async fn create(session: &mut Session, message: &AfcMessage) -> Result<Outcome> {
    let account = session.account.as_ref().context("creating a character before login")?.id;
    let (name, appearance) = read_creation(&mut message.reader())?;

    let conn = &session.conn;
    let world = conn.world.clone();
    if world.store.list_characters(account).await?.len() >= MOST_CHARACTERS {
        let mut w = AfcWriter::new();
        w.int32(1);
        conn.send(msg::CREATE_CHARACTER, w.finish()).await?;
        conn.log("   -> 120 too many characters");
        return send_list(session).await;
    }
    if !name_allowed(&name) || world.store.name_taken(&name).await? {
        let mut w = AfcWriter::new();
        w.boolean(false);
        conn.send(msg::NAME_CHECK, w.finish()).await?;
        conn.log(&format!("   -> 115 cannot create \"{name}\": the name is taken or not allowed"));
        return Ok(Outcome::Answered);
    }
    create_character(conn, account, &name, appearance).await?;
    send_list(session).await
}

fn read_creation(r: &mut AfcReader) -> Result<(String, Vec<u8>)> {
    let name = r.string()?.trim().to_owned();
    r.int32()?;
    r.int32()?;
    Ok((name, r.rest().to_vec()))
}

async fn create_character(conn: &Conn, account: i64, name: &str, appearance: Vec<u8>) -> Result<()> {
    let world = &conn.world;
    let settings = &world.settings.character;

    let mut items = Vec::with_capacity(world.settings.starter_kit.len());
    for kit in &world.settings.starter_kit {
        let item = world.catalog.get(kit.item).context("starter kit item vanished")?;
        items.push(ItemEntry {
            id: world.store.next_id().await?,
            bag: kit.bag,
            cell: kit.cell,
            count: kit.count,
            durability: item.durability,
            template: item.id,
            param: 0,
            parts: [0; 4], ..Default::default() });
    }

    let character = CharacterData {
        account,
        name: name.to_owned(),
        appearance,
        level: settings.level,
        money: settings.starting_money,
        premium: settings.premium_money,
        items,
        ..Default::default()
    };
    let id = world.store.create_character(&character).await?;
    conn.log(&format!("   created character {id} \"{name}\""));
    Ok(())
}

/// Client: long character id, from the "В игру" button. The replies are ordered:
/// 150 indexes into the catalogue 145 builds, and the Base scene needs a current
/// base before it starts running.
pub async fn go_to_game(session: &mut Session, message: &AfcMessage) -> Result<Outcome> {
    let account = session.account.as_ref().context("entering the game before login")?.id;
    let character_id = message.reader().int64()?;

    let world = session.conn.world.clone();
    let Some(data) = world.store.load_character(character_id).await? else {
        session.conn.log(&format!("   no character {character_id}"));
        return Ok(Outcome::Unanswered);
    };
    if data.account != account {
        session.conn.log(&format!("   character {character_id} belongs to another account"));
        return Ok(Outcome::Unanswered);
    }

    session.leave();
    if world.claim(character_id, session.conn.number, session.kick.clone(), session.admin.clone()) {
        session.conn.log("   took the character over from another connection");
    }
    let player = session.player.insert(Player::new(data));
    let level = player.data.level;
    player.data.vitals.get_or_insert_with(|| vitals::full(&world.settings, level));
    if death::is_dead(&player.data) {
        death::revive(&world.settings, &world.catalog, &mut player.data);
        session.conn.log("   left the game dead: back to life without a second loss");
    }
    let kind_of = |template| world.catalog.get(template).map_or(0, |item| item.kind);
    let moved = inventory::move_old_backpack(&world.settings.bags, &mut player.data, kind_of);
    let info = |template| {
        world.catalog.get(template).map_or(inventory::StackInfo { kind: 0, stacks: false, max_count: 1 }, |item| {
            inventory::StackInfo { kind: item.kind, stacks: item.stacks, max_count: item.max_count }
        })
    };
    let separated = inventory::separate_shared_cells(&world.settings.bags, &mut player.data, info);
    let counted = cards::count_old_records(&mut player.data);
    let mended = inventory::mend_improved(&world, &mut player.data);
    if moved > 0 || separated > 0 || counted > 0 || mended > 0 {
        session.conn.save(player).await?;
        session.conn.log(&format!(
            "   moved {moved} items from the old backpack or «Разное» onto their pages, {separated} out of shared cells; {counted} old records counted as caught; {mended} improved pieces mended after 0.12.5"
        ));
    }

    // The base the character was left on, not the one everyone starts at: it
    // goes into 150 (its locations), into the character's own details and, last
    // of all, into 160, which is what actually puts the client on it.
    //
    // The details (100) come first, before anything about the base: that is the
    // message that gives the client its own character, and a client that has
    // just been started has none until it arrives. Its 150 handler begins by
    // writing to the character («spawn point 0»), so 150 before 100 threw a
    // NullReferenceException there and the base's locations were lost; worse,
    // the base scene falls back to base 1 when the character is missing
    // (`BaseLogic`: `int num = 1; if (player != null) num = player.base`), which
    // is how a relog landed on Убежище (ticket #4).
    let base = travel::current_base(&world.settings, player);
    let location = travel::current_location(&world.settings, base, player.location);
    // A location the base no longer lists is dropped here as well, so that the
    // session agrees with what the client was told.
    player.location = location;
    player.data.location = location;
    send_details(&session.conn, player, msg::CHARACTER_DETAILS).await?;
    travel::send_base_list(&session.conn).await?;
    travel::send_base_details(&session.conn, base).await?;
    if vip::active(&player.data) {
        vip::send_icon(&session.conn, &player.data).await?;
    }
    effects::send_icons(&session.conn, &player.data).await?;
    inventory::send_all(&session.conn, player).await?;
    perks::send(&session.conn, player).await?;
    skills::send_study(&session.conn, player).await?;
    keepnet::send_all(&session.conn, player).await?;
    board::enter(&session.conn, player).await?;
    super::mail::enter(&session.conn, player).await?;
    travel::load_where_left(&session.conn, base, location).await?;
    session.conn.log(&format!(
        "   -> 100, 145, 150, 180, 174, 175, 160 entered as {character_id} on base {base} location {location}"
    ));
    Ok(Outcome::Answered)
}

/// Where the seconds a character has been played are kept: a number of their
/// own among the named ones, as the attribute points are.
const PLAYED_KEY: &str = "played_seconds";

/// Counts time that has passed into the character's played time. The card
/// shows it in minutes, as «Время онлайн».
pub fn count_time(character: &mut CharacterData, seconds: f32) {
    let played = character.quest_values.entry(PLAYED_KEY.to_owned()).or_insert(0);
    *played = played.saturating_add(seconds.round() as i32);
}

fn played_minutes(character: &CharacterData) -> i32 {
    character.quest_values.get(PLAYED_KEY).copied().unwrap_or(0).max(0) / 60
}

/// Fields of `NEBJANKNJOG.BJJMPDCPDMN`, after the character id.
async fn send_details(conn: &Conn, player: &Player, message_id: i32) -> Result<()> {
    let settings = &conn.world.settings;
    let character = &player.data;
    let progression = &settings.progression;

    let mut w = AfcWriter::new();
    w.int64(character.id);
    w.string(&character.name);
    w.int32(i32::from(appearance_of(&character.appearance)[0])).int32(character.level).int32(0); // sex, level, unknown
    let effects = perks::effects(conn, player);
    w.int64(character.experience).int64(progression.experience_needed(character.level, effects.level_cost));
    w.int64(character.money).int64(character.premium);
    w.string("");
    // Base and location. The client keeps both on the character itself and the
    // map reads them from there, so an update (102) has to name the location the
    // character is really at: writing 0 told the client it was standing on the
    // base every time its money or experience changed.
    w.int32(travel::current_base(settings, player)).int32(player.location);
    w.int32(titles::shown(character)).int64(0);

    // An int the client reads and never uses, then each scale as float value,
    // int maximum. Writing the maximum first shifted every maximum one scale
    // along and left water with a maximum of 0: an empty bar that never filled.
    w.int32(0);
    let current = character.vitals.clone().unwrap_or_else(|| vitals::full(settings, character.level));
    let maxima = vitals::for_client(vitals::limits(settings, &conn.world.catalog, character));
    for (max, value) in maxima.iter().zip(vitals::for_client(current.values)) {
        w.single(value).int32(*max as i32);
    }

    let bonuses = perks::levels(settings, &conn.world.catalog, character);
    for value in perks::attributes(&bonuses, character) {
        w.int32(value);
    }
    // An int the client reads and never uses, the points left to put into the
    // attributes (the number by the «+» buttons on the card), and the minutes
    // the character has been played, which the card shows as «Время онлайн».
    w.int32(0).int32(perks::free_points(&settings.attributes, character)).int32(played_minutes(character));
    // The three lines under the attributes: «Получение опыта», «Шанс вылова
    // лута (от базового)» and «Опыт навыков», each a share the client puts a
    // hundred times on the card. They are what the server itself works with,
    // so what the card says is what the rules do.
    let skill_share = settings.skills.experience_percent / 100.0 * effects.skill_experience;
    w.single(effects.experience as f32).single(effects.trophy as f32).single(skill_share as f32);
    let bags = &settings.bags;
    w.int32(bags.pages);
    for bag in 1..=bags.pages {
        w.int32(panels::cells_in(bags, character, bag));
    }
    let appearance = appearance_of(&character.appearance);
    w.int32(appearance.len() as i32).bytes(appearance);
    conn.send(message_id, w.finish()).await
}

pub async fn send_update(conn: &Conn, player: &Player) -> Result<()> {
    send_details(conn, player, msg::CHARACTER_UPDATE).await
}

/// Case 155: long gained, long current, float skill share, long base, float
/// multiplier. Each new level is case 103: int level, long experience to the
/// next, two unread ints, then life, stamina, radiation, food and water gains.
pub async fn award_experience(conn: &Conn, player: &mut Player, experience: i32, multiplier: f64) -> Result<()> {
    let gained = (f64::from(experience) * multiplier).round() as i64;
    let effects = perks::effects(conn, player);
    let cost = effects.level_cost;
    let was = player.data.level;
    let reached = add_experience(&conn.world.settings.progression, &mut player.data, gained, cost);
    // A level reached puts every scale back to full, as the original's did.
    if !reached.is_empty() {
        vitals::refill(&conn.world.settings, &conn.world.catalog, &mut player.data);
    }
    conn.save(player).await?;
    // «Изучение навыков» from food raises the share that goes into the skill.
    let share = skills::share(&conn.world.settings.skills, gained)
        * effects.skill_experience
        * effects::skill_learning(&player.data);
    skills::give(conn, player, share).await?;

    let progression = &conn.world.settings.progression;
    let mut w = AfcWriter::new();
    w.int64(gained)
        .int64(player.data.experience)
        .single(share as f32)
        .int64(i64::from(experience))
        .single(multiplier as f32);
    conn.send(msg::EXPERIENCE_GAINED, w.finish()).await?;
    conn.log(&format!(
        "   -> 155 +{gained} exp, now {}/{} at level {}",
        player.data.experience,
        progression.experience_needed(player.data.level, cost),
        player.data.level
    ));

    for level in &reached {
        let mut w = AfcWriter::new();
        w.int32(*level).int64(progression.experience_needed(*level, cost)).int32(0).int32(0);
        for per_level in &progression.vitals_per_level {
            w.int32(*per_level);
        }
        conn.send(msg::LEVEL_UP, w.finish()).await?;
        conn.log(&format!("   -> 103 level {level}"));
    }

    // A level lost shows nowhere else: the panel is drawn from these details.
    if !reached.is_empty() || player.data.level != was {
        send_details(conn, player, msg::CHARACTER_UPDATE).await?;
    }
    Ok(())
}

/// Returns each level reached, in order. A negative amount walks back down the
/// same levels, which is how experience is taken away; the first level and no
/// experience at all is as low as it goes.
fn add_experience(
    progression: &crate::config::ProgressionSettings,
    character: &mut CharacterData,
    amount: i64,
    cost: f64,
) -> Vec<i32> {
    let mut reached = Vec::new();
    character.experience += amount;
    while character.level < progression.max_level
        && character.experience >= progression.experience_needed(character.level, cost)
    {
        character.experience -= progression.experience_needed(character.level, cost);
        character.level += 1;
        reached.push(character.level);
    }
    while character.experience < 0 && character.level > 1 {
        character.level -= 1;
        character.experience += progression.experience_needed(character.level, cost);
    }
    character.experience = character.experience.max(0);
    reached
}

/// Case 21: long shown, long shown, long premium, long credits.
pub async fn send_money(conn: &Conn, player: &Player, change: i64) -> Result<()> {
    let mut w = AfcWriter::new();
    w.int64(0).int64(change).int64(player.data.premium).int64(player.data.money);
    conn.send(msg::MONEY_CHANGED, w.finish()).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ProgressionSettings;
    use crate::game::probe::{self, Probe};

    /// Ticket #4: entering the world, the client stood on the base it had from
    /// before while the server had the character somewhere else — one base's
    /// map over another's scene. The base reaches the client in 160 and in
    /// nothing else of what entry sends, so this reads it back out of 160.
    #[tokio::test]
    async fn entering_the_world_stands_the_character_on_the_base_it_left() {
        let mut game = Probe::new().await;
        // Left the game on Пустошь, which is not where everyone starts.
        let left_on = 3;
        let outcome = game.enter(CharacterData { level: 10, base: left_on, ..Default::default() }).await;
        assert_eq!(outcome, Outcome::Answered);

        let sent = game.sent();
        let ids = probe::ids(&sent);
        // The catalogue of bases, then the one base, then the character.
        let order = |id| ids.iter().position(|sent| *sent == id).unwrap_or_else(|| panic!("no {id} sent"));
        // The character first of all: a client that has just been started has
        // none, and its 150 handler writes to the character before reading the
        // base, so the base scene fell back to base 1 (ticket #4 again).
        assert_eq!(ids.first(), Some(&msg::CHARACTER_DETAILS));
        assert!(order(msg::CHARACTER_DETAILS) < order(msg::BASE_LIST));
        assert!(order(msg::BASE_LIST) < order(msg::BASE_DETAILS));
        // 151 loads the scene without saying which base: it is not enough, and
        // the server sends it nowhere.
        assert!(!ids.contains(&151), "entry sent 151: {ids:?}");

        // Last of all, 160: the base, and location 0 for standing on it.
        assert_eq!(ids.last(), Some(&msg::GO_TO_LOCATION));
        assert_eq!(probe::ints(&sent, msg::GO_TO_LOCATION, 2), [left_on, 0]);
        // The base in 150 and in the character's own details is the same one.
        assert_eq!(probe::ints(&sent, msg::BASE_DETAILS, 1), [left_on]);
        assert_eq!(details_base(&probe::last(&sent, msg::CHARACTER_DETAILS)), left_on);
    }

    /// Ticket #4, the third time: the base came back but the location did not,
    /// so the map opened on the spot the character had been fishing at while
    /// the character itself stood at the base's camp.
    #[tokio::test]
    async fn entering_the_world_comes_back_to_the_spot_it_left() {
        let mut game = Probe::new().await;
        // Left the game standing at location 61 of Карасиный пруд.
        let (left_on, spot) = (6, 61);
        let data = CharacterData { level: 10, base: left_on, location: spot, ..Default::default() };
        assert_eq!(game.enter(data).await, Outcome::Answered);

        let sent = game.sent();
        let ids = probe::ids(&sent);
        // An arrival, as from the map: the spawn point, then the location.
        assert_eq!(ids.last(), Some(&msg::GO_TO_LOCATION));
        assert_eq!(probe::ints(&sent, msg::GO_TO_LOCATION, 2), [left_on, spot]);
        assert_eq!(probe::ints(&sent, msg::SPAWN_POINT, 1), [0]);
        assert_eq!(probe::ints(&sent, msg::BASE_DETAILS, 1), [left_on]);

        // A location the base does not list any more leaves the character on
        // the base, and the session agrees with what the client was told.
        let mut game = Probe::new().await;
        let data = CharacterData { level: 10, base: left_on, location: 999, ..Default::default() };
        assert_eq!(game.enter(data).await, Outcome::Answered);
        let sent = game.sent();
        assert_eq!(probe::ints(&sent, msg::GO_TO_LOCATION, 2), [left_on, 0]);
        let player = game.session.player.as_ref().expect("in the game");
        assert_eq!((player.location, player.data.location), (0, 0));
    }

    /// Ticket #4 again: the client keeps the base and the location on the
    /// character itself, and the map reads them from there, so an update has to
    /// say where the character really is.
    #[tokio::test]
    async fn an_update_names_the_location_the_character_is_at() {
        let mut game = Probe::new().await;
        game.enter(CharacterData { level: 10, base: 4, ..Default::default() }).await;
        // Standing on the base, entry says so: location 0.
        let sent = game.sent();
        assert_eq!(details_place(&probe::last(&sent, msg::CHARACTER_DETAILS)), (4, 0));

        // Afloat on one of that base's locations.
        game.session.player.as_mut().expect("in the game").location = 44;
        let player = game.session.player.take().expect("in the game");
        send_update(&game.session.conn, &player).await.unwrap();
        game.session.player = Some(player);
        let sent = game.sent();
        assert_eq!(details_place(&probe::last(&sent, msg::CHARACTER_UPDATE)), (4, 44));
    }

    /// Ticket #17: in the original every scale went back to full on a new
    /// level, and the server left them where they were.
    #[tokio::test]
    async fn a_new_level_fills_the_scales() {
        let mut game = Probe::new().await;
        game.enter(CharacterData { level: 5, base: 1, ..Default::default() }).await;
        let mut player = game.session.player.take().expect("in the game");
        let conn = &game.session.conn;
        let settings = &conn.world.settings;

        let limits = vitals::limits(settings, &conn.world.catalog, &player.data);
        let half = limits.map(|top| top / 2.0);
        player.data.vitals = Some(crate::storage::Vitals { values: half, work_points: 7.0 });

        // Experience that falls short of the level leaves the scales alone.
        award_experience(conn, &mut player, 1, 1.0).await.unwrap();
        assert_eq!(player.data.level, 5);
        assert_eq!(player.data.vitals.as_ref().expect("scales").values, half);

        let cost = perks::effects(conn, &player).level_cost;
        let needed = settings.progression.experience_needed(5, cost);
        award_experience(conn, &mut player, needed as i32, 1.0).await.unwrap();
        assert_eq!(player.data.level, 6);
        let after = player.data.vitals.as_ref().expect("scales");
        // Full again, at the tops the new level gives, work points untouched.
        assert_eq!(after.values, vitals::limits(settings, &conn.world.catalog, &player.data));
        assert!(after.values.iter().zip(half).all(|(now, was)| *now > was));
        assert_eq!(after.work_points, 7.0);
        game.session.player = Some(player);
    }

    /// Ticket #17: a new character started with no work points at all, so the
    /// first craft was hours of standing around away.
    #[tokio::test]
    async fn a_new_character_starts_with_a_full_purse_of_work_points() {
        let mut game = Probe::new().await;
        game.enter(CharacterData { level: 1, base: 1, ..Default::default() }).await;
        let most = game.session.conn.world.settings.vitals.max_work_points;
        assert!(most > 0.0);
        let player = game.session.player.as_ref().expect("in the game");
        assert_eq!(player.data.vitals.as_ref().expect("scales").work_points, most);

        // A character who has been in the game before keeps what they spent.
        let mut game = Probe::new().await;
        let spent = crate::storage::Vitals { values: [50.0; 5], work_points: 5.0 };
        let data = CharacterData { level: 1, base: 1, vitals: Some(spent), ..Default::default() };
        game.enter(data).await;
        let player = game.session.player.as_ref().expect("in the game");
        assert_eq!(player.data.vitals.as_ref().expect("scales").work_points, 5.0);
    }

    /// Ticket #16: the three lines under the attributes — «Получение опыта»,
    /// «Шанс вылова лута» and «Опыт навыков» — all read 0%, because the card
    /// carried three zeroes where the client wanted the shares.
    #[tokio::test]
    async fn the_card_carries_what_the_attributes_are_worth() {
        let mut game = Probe::new().await;
        game.enter(CharacterData { level: 20, base: 1, ..Default::default() }).await;
        let sent = game.sent();
        let bare = details_shares(&probe::last(&sent, msg::CHARACTER_DETAILS));
        // Nothing is zero: a character with no points still gains experience,
        // catches loot and studies.
        assert!(bare.iter().all(|share| *share > 0.0), "{bare:?}");

        // Ten points into education, the card over again.
        let player = game.session.player.as_mut().expect("in the game");
        player.data.quest_values.insert("param_4".to_owned(), 10);
        let player = game.session.player.take().expect("in the game");
        send_update(&game.session.conn, &player).await.unwrap();
        let world = game.session.conn.world.clone();
        let attributes = &world.settings.attributes;
        let sent = game.sent();
        let taught = details_shares(&probe::last(&sent, msg::CHARACTER_UPDATE));

        // Experience and the skill's share follow education; loot does not.
        // Education stands at eleven: the one every character starts with and
        // the ten points.
        let percent = |value: f64| 11.0 * value / 100.0;
        let experience = 1.0 + percent(attributes.education_experience_percent);
        let share = world.settings.skills.experience_percent / 100.0
            * (1.0 + percent(attributes.education_skill_experience_percent));
        assert!((taught[0] - experience as f32).abs() < 1e-4, "{bare:?} -> {taught:?}");
        assert!((taught[2] - share as f32).abs() < 1e-4, "{bare:?} -> {taught:?}");
        assert!(taught[0] > bare[0] && taught[2] > bare[2], "{bare:?} -> {taught:?}");
        assert!((taught[1] - bare[1]).abs() < 1e-6, "{bare:?} -> {taught:?}");
        game.session.player = Some(player);
    }

    /// The three shares the card ends with, as the client reads them.
    fn details_shares(payload: &[u8]) -> [f32; 3] {
        let mut r = AfcReader::new(payload);
        r.int64().unwrap();
        r.string().unwrap();
        for _ in 0..3 {
            r.int32().unwrap();
        }
        for _ in 0..4 {
            r.int64().unwrap();
        }
        r.string().unwrap();
        // Base, location, titles, a long, an int the client never uses.
        for _ in 0..3 {
            r.int32().unwrap();
        }
        r.int64().unwrap();
        r.int32().unwrap();
        // Five scales, each a value and its top.
        for _ in 0..5 {
            r.single().unwrap();
            r.int32().unwrap();
        }
        // Four attributes, the same four with bonuses, then three ints.
        for _ in 0..11 {
            r.int32().unwrap();
        }
        [r.single().unwrap(), r.single().unwrap(), r.single().unwrap()]
    }

    /// Where `send_details` writes the base, as the client reads it.
    fn details_base(payload: &[u8]) -> i32 {
        details_place(payload).0
    }

    /// The base and the location out of a character record.
    fn details_place(payload: &[u8]) -> (i32, i32) {
        let mut r = AfcReader::new(payload);
        r.int64().unwrap();
        r.string().unwrap();
        for _ in 0..3 {
            r.int32().unwrap();
        }
        for _ in 0..4 {
            r.int64().unwrap();
        }
        r.string().unwrap();
        (r.int32().unwrap(), r.int32().unwrap())
    }

    #[test]
    fn names_follow_the_client_rule() {
        assert!(name_allowed("Антон"));
        assert!(name_allowed("Fisher_42"));
        assert!(name_allowed("Ёжик"));
        assert!(!name_allowed("Антон Горев"));
        assert!(!name_allowed("АнтонFisher"));
        assert!(!name_allowed(""));
        assert!(!name_allowed("Тринадцатьбук"));
        assert!(name_allowed("Двенадцатьбу"));
    }

    #[test]
    fn the_creator_sends_a_name_and_the_appearance() {
        // A real 120 from the client: «Тоха», a man, beard and moustache.
        let payload = [
            0x08, 0x00, 0xD0, 0xA2, 0xD0, 0xBE, 0xD1, 0x85, 0xD0, 0xB0, 0, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1, 1, 0xDB,
            0x8B, 0x42, 0x52, 0xDB, 0x8B, 0x42, 0x52, 0, 0, 0, 1, 1,
        ];
        let (name, appearance) = read_creation(&mut AfcReader::new(&payload)).unwrap();
        assert_eq!(name, "Тоха");
        assert_eq!(appearance.len(), 19);
        assert_eq!(appearance[0], 1);
        assert_eq!(&appearance[17..], &[1, 1]);
    }

    #[test]
    fn time_played_counts_up_in_minutes() {
        let mut character = CharacterData::default();
        assert_eq!(played_minutes(&character), 0);
        for _ in 0..30 {
            count_time(&mut character, 3.0);
        }
        assert_eq!(played_minutes(&character), 1);
    }

    #[test]
    fn a_character_without_appearance_is_the_default_man() {
        assert_eq!(appearance_of(&[]), &APPEARANCE);
        assert_eq!(appearance_of(&[2, 1]), &[2, 1]);
    }

    fn progression() -> ProgressionSettings {
        ProgressionSettings {
            max_level: 3,
            level_base: 10.0,
            level_exponent: 1.0,
            experience_per_fish: 1.0,
            experience_per_kg: 1.0,
            large_experience_factor: 1.0,
            trophy_experience_factor: 1.0,
            record_experience_factor: 3,
            base_vital: 100,
            vitals_per_level: vec![1; 5],
        }
    }

    #[test]
    fn experience_carries_over_levels() {
        let mut character = CharacterData { level: 1, ..Default::default() };
        // Level 1 needs 10, level 2 needs 20.
        assert_eq!(add_experience(&progression(), &mut character, 35, 1.0), vec![2, 3]);
        assert_eq!(character.level, 3);
        assert_eq!(character.experience, 5);
    }

    #[test]
    fn experience_taken_away_walks_the_levels_back() {
        let mut character = CharacterData { level: 3, experience: 5, ..Default::default() };
        // Level 2 needs 20, level 1 needs 10: 25 back is level 2 with no experience.
        assert!(add_experience(&progression(), &mut character, -25, 1.0).is_empty());
        assert_eq!((character.level, character.experience), (2, 0));
        // Below the first level there is nowhere to go.
        add_experience(&progression(), &mut character, -500, 1.0);
        assert_eq!((character.level, character.experience), (1, 0));
    }

    #[test]
    fn level_stops_at_the_cap() {
        let mut character = CharacterData { level: 3, ..Default::default() };
        assert!(add_experience(&progression(), &mut character, 1000, 1.0).is_empty());
        assert_eq!(character.level, 3);
    }
}
