//! «Улучшение» — the `+N` of a rod, reel, line or keepnet. The client draws the
//! window itself (`invn_rec5`..`invn_rec8`) and asks the server twice: case 230
//! for what one step costs and case 235 to take it.
//!
//! What a piece can be improved into is written in its own description, which
//! comes from the player's copy of the game:
//!
//! * `<isImproved>1</isImproved>` — this piece can be improved at all. Fourteen
//!   items carry it: «Конструкт», «Рил-Конструкт», «Лайн-конструкт», the three
//!   «Пустошь» pieces, «Мононить-спец», «СпинКонструкт», Спин «Карела»,
//!   «Рельс-MD» and the four keepnets «Колба-II», «Колба-профи», «Колба-мастер»
//!   and «Труба-мастер».
//! * `<impCost>money=1.3;wpn=1179|1|0</impCost>` — what one step costs: the
//!   money factor and pieces of another item (1179 is «Жетон трофейщика» in
//!   every one of the fourteen).
//! * `<impProc>0.7|1|0</impProc>` — how much of one step each of the three
//!   numbers of `basePar` takes. A zero leaves that number alone, which is how
//!   «Мононить-спец» (`1|0|0`) grows in test and keeps its diameter and length.
//!   The field is a weight, not the percent itself: a step is
//!   `growthPerLevel` percent (4) of the number for a weight of 1, and the
//!   steps compound. That is what the guides' own numbers say. They give the
//!   fish a line holds at «+0» and at «+15», and the heaviest is its test times
//!   1.5: «Мононить-спец» (`1|0|0`, test 7) holds 10.5 kg at «+0» and 18.954 at
//!   «+15», so its test went 7 -> 12.64, times 1.805 over fifteen levels. The
//!   same 4 percent a level lands «Леска Пустошей» (`1.2|0.05|1.1`) and
//!   «Лайн-конструкт» on their own «+15» numbers, while reading the field as the
//!   percent itself would have given times 1.16 and left a «+15» rod almost
//!   where it started (ticket #10).
//!
//! «Лайн-конструкт» is the one improvable piece with no `<impProc>` at all, and
//! the guide has it nearly doubling its test as well, so a missing field means
//! the first number of `basePar` grows alone, with a weight of 1.
//!
//! The level itself goes back to the client inside the description as
//! `<implevel>`, which is where the client reads it from (`EKBAPCMPANI`); the
//! «+N» badge on the icon and the improved numbers both come from there, so
//! nothing else has to be sent.
//!
//! The piece's top durability is in the description as well: the client takes
//! it from `<defDur>` and nowhere else (`EKBAPCMPANI:1596`), and draws the bar
//! as «what is left of it / that». It grows with the level too, by the same
//! step the numbers take: «Конструкт» is 140 at «+0» and 189 at «+9» on the old
//! videos (ticket #10), and 140 grown by 4 percent a level is 199, which is
//! where it lands once the attempts that failed have taken their point each —
//! «При неудачной попытке ... вы будете терять -1 к максимальной базовой
//! прочности предмета, при удачной - будете повышать на ~10%» (guide 844577800;
//! its 10 percent a level would have made that same «Конструкт» 330). Every
//! attempt, successful or not, fills the piece back up to that top.
//!
//! Two numbers are not in the client and are set in `config/settings.json`: how
//! the money cost grows from level to level, and the chance of success. The
//! chance is pinned at one end by the developers' own announcement of
//! 2019-02-15: improving a rod from 14 to 15 is a 5% chance, each «Жетон
//! улучшения» adds 5%, and a failed attempt makes the next one likelier.

use anyhow::Result;
use rand::random;

use super::{Conn, Outcome, Player, Session, active, character, inventory};
use crate::afc::{AfcMessage, AfcWriter};
use crate::config::ImproveSettings;
use crate::messages as msg;
use crate::storage::ItemEntry;

/// The text between `<tag>` and `</tag>`, of the first such tag. Item
/// descriptions are read the same way wherever they are read, so the repair in
/// `game::inventory` borrows these two.
pub(super) fn field<'a>(xml: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let rest = xml.split_once(&open)?.1;
    Some(rest.split_once(&format!("</{tag}>"))?.0.trim())
}

pub(super) fn number(xml: &str, tag: &str) -> f64 {
    field(xml, tag).and_then(|text| text.replace(',', ".").parse().ok()).unwrap_or(0.0)
}

/// What one step of this piece costs, as `<impCost>` gives it: the money factor
/// and the item asked on top, [template, pieces].
#[derive(Debug, PartialEq)]
pub struct Cost {
    pub money_factor: f64,
    pub item: [i32; 2],
}

/// How much of one step each of the three `basePar` numbers takes.
pub type Growth = [f64; 3];

/// What a piece says when it says nothing: the first number grows alone. Only
/// «Лайн-конструкт» leaves `<impProc>` out, and it is a line, whose first
/// number is the test.
const DEFAULT_GROWTH: Growth = [1.0, 0.0, 0.0];

fn parse_cost(text: &str) -> Cost {
    let mut cost = Cost { money_factor: 0.0, item: [0, 0] };
    for part in text.split(';') {
        let Some((key, value)) = part.split_once('=') else { continue };
        match key.trim() {
            "money" => cost.money_factor = value.trim().replace(',', ".").parse().unwrap_or(0.0),
            "wpn" => {
                let mut fields = value.split('|').map(|one| one.trim().parse::<i32>().unwrap_or(0));
                let (item, pieces) = (fields.next().unwrap_or(0), fields.next().unwrap_or(0));
                if item > 0 && pieces > 0 {
                    cost.item = [item, pieces];
                }
            }
            _ => {}
        }
    }
    cost
}

fn parse_growth(text: &str) -> Growth {
    let mut growth = [0.0; 3];
    for (slot, field) in growth.iter_mut().zip(text.split('|')) {
        *slot = field.trim().replace(',', ".").parse().unwrap_or(0.0);
    }
    growth
}

/// Whether the description says this piece can be improved.
pub fn improvable(xml: &str) -> bool {
    field(xml, "isImproved") == Some("1")
}

pub fn cost_of(xml: &str) -> Cost {
    parse_cost(field(xml, "impCost").unwrap_or(""))
}

pub fn growth_of(xml: &str) -> Growth {
    field(xml, "impProc").map_or(DEFAULT_GROWTH, parse_growth)
}

/// The money one more step costs. The per-item factor is the client's; that the
/// price grows from level to level, how fast (`moneyGrowth`) and what the whole
/// thing is scaled by (`moneyFactor`) are ours.
pub fn money_for(settings: &ImproveSettings, xml: &str, level: i32) -> i64 {
    let price = number(xml, "priceCr");
    let factor = cost_of(xml).money_factor;
    (price * factor * settings.money_factor * settings.money_growth.powi(level)).round() as i64
}

/// How many pieces of the cost item one more step asks for: the client's count
/// for every level of the piece so far, so the tenth step costs ten times the first.
pub fn pieces_for(xml: &str, level: i32) -> i32 {
    cost_of(xml).item[1] * (level + 1)
}

/// The chance of success in percent, before any token. It falls with the level
/// and climbs back with every attempt that failed: at level 14 of 15 it is the
/// announced 5%, and `75 - 5 x level` is what puts it there.
pub fn chance_for(settings: &ImproveSettings, item: &ItemEntry) -> f64 {
    let base = settings.base_percent - settings.percent_per_level * f64::from(item.improve_level);
    let pity = settings.fail_percent * f64::from(item.improve_fails);
    (base.max(settings.min_percent) + pity).clamp(0.0, 100.0)
}

/// How many tokens the slider lets the player add: enough to reach 100%.
fn tokens_allowed(settings: &ImproveSettings, chance: f64) -> i32 {
    if settings.token_percent <= 0.0 {
        return 0;
    }
    ((100.0 - chance) / settings.token_percent).ceil().max(0.0) as i32
}

/// What one level multiplies a number of `basePar` by, for a given weight.
pub fn step_of(settings: &ImproveSettings, weight: f64) -> f64 {
    1.0 + weight * settings.growth_per_level / 100.0
}

/// The top durability of a piece at this level, with the point every failed
/// attempt has taken off it. A piece always has at least one point of it.
pub fn top_durability(settings: &ImproveSettings, xml: &str, level: i32, lost: i32) -> f32 {
    let fresh = number(xml, "defDur");
    let grown = (fresh * step_of(settings, 1.0).powi(level.max(0))).round() - f64::from(lost.max(0));
    grown.max(1.0) as f32
}

/// The piece's description with its improvement written in: the `+N` the client
/// reads back out of `<implevel>`, `basePar` grown by `<impProc>` per level, the
/// top durability grown by a whole step a level and worn by what the failures
/// took, and the quality the icon is framed in, which the guides say changes
/// every three levels («Каждые 3 уровня улучшения, меняют цвет предмета»).
pub fn applied(settings: &ImproveSettings, xml: &str, level: i32, lost: i32) -> Option<String> {
    if (level <= 0 && lost <= 0) || !improvable(xml) {
        return None;
    }
    let growth = growth_of(xml);
    let grown = field(xml, "basePar").map(|base| {
        base.split('/')
            .enumerate()
            .map(|(slot, number)| {
                let value: f64 = number.trim().replace(',', ".").parse().unwrap_or(0.0);
                let weight = growth.get(slot).copied().unwrap_or(0.0);
                let grown = value * step_of(settings, weight).powi(level);
                // Numbers go back as the client writes them: whole where they
                // are whole, three decimals at most where they are not.
                if (grown - grown.round()).abs() < 1e-9 {
                    format!("{}", grown.round() as i64)
                } else {
                    format!("{grown:.3}").trim_end_matches('0').trim_end_matches('.').to_owned()
                }
            })
            .collect::<Vec<_>>()
            .join("/")
    });

    let mut out = xml.to_owned();
    if let (Some(base), Some(grown)) = (field(xml, "basePar"), grown) {
        out = out.replacen(&format!("<basePar>{base}</basePar>"), &format!("<basePar>{grown}</basePar>"), 1);
    }
    if let Some(fresh) = field(xml, "defDur") {
        let top = top_durability(settings, xml, level, lost).round() as i64;
        out = out.replacen(&format!("<defDur>{fresh}</defDur>"), &format!("<defDur>{top}</defDur>"), 1);
    }
    if let Some(quality) = field(xml, "quality") {
        let framed = quality.parse::<i32>().unwrap_or(0) + level / 3;
        out = out.replacen(&format!("<quality>{quality}</quality>"), &format!("<quality>{framed}</quality>"), 1);
    }
    if level > 0 {
        out = out.replacen("<base>", &format!("<base><implevel>{level}</implevel>"), 1);
    }
    Some(out)
}

/// The piece and its description, if the player is holding it.
fn held<'a>(conn: &Conn, player: &'a Player, id: i64) -> Option<(&'a ItemEntry, String)> {
    let item = player.data.items.iter().find(|item| item.id == id)?;
    let xml = inventory::item_xml(&conn.world, item);
    Some((item, xml))
}

/// Client case 230: long item. Reply case 230: long item, int (read and
/// dropped), float chance, float what the next level adds, int quality, int
/// money, int the item asked on top and how many of it, int the token that
/// raises the chance.
pub async fn window(session: &mut Session, message: &AfcMessage) -> Result<Outcome> {
    let id = message.reader().int64()?;
    let player = active(&mut session.player)?;
    let conn = &session.conn;
    let settings = &conn.world.settings.improve;

    let Some((item, xml)) = held(conn, player, id) else {
        conn.log(&format!("   improve: item {id} is not in the inventory"));
        return Ok(Outcome::Unanswered);
    };
    // The template's own description: `applied` has already grown the numbers
    // of the piece in hand, and the cost is counted off the template's price.
    let template = conn.world.catalog.get(item.template).map_or("", |one| one.xml.as_str()).to_owned();
    if !improvable(&template) || item.improve_level >= settings.max_level {
        conn.log(&format!("   improve: item {id} ({}) cannot be improved further", item.template));
        return Ok(Outcome::Unanswered);
    }

    let chance = chance_for(settings, item);
    let cost = cost_of(&template);
    let money = money_for(settings, &template, item.improve_level);
    let pieces = pieces_for(&template, item.improve_level);
    // The client logs these two as «paramsup» and «toquality» and shows neither:
    // what the step adds to the piece's first number, in percent, and the
    // quality it will be framed in once the step is taken.
    let gain = (step_of(settings, growth_of(&template)[0]) - 1.0) * 100.0;
    let quality = number(&xml, "quality") as i32 + (item.improve_level + 1) / 3;

    let mut w = AfcWriter::new();
    w.int64(id).int32(0);
    w.single(chance as f32).single(gain as f32);
    w.int32(quality).int32(money as i32);
    w.int32(cost.item[0]).int32(pieces);
    w.int32(settings.token_item);
    conn.send(msg::IMPROVE_WINDOW, w.finish()).await?;
    conn.log(&format!(
        "   -> 230 improve item {id} (+{} -> +{}): {money} money, {pieces} of item {}, {chance:.0}%",
        item.improve_level,
        item.improve_level + 1,
        cost.item[0]
    ));
    Ok(Outcome::Answered)
}

/// Client case 235: long item, int tokens spent on the chance. Reply case 235:
/// long item, bool whether it worked.
pub async fn attempt(session: &mut Session, message: &AfcMessage) -> Result<Outcome> {
    let mut r = message.reader();
    let id = r.int64()?;
    let tokens = r.int32()?.max(0);

    let player = active(&mut session.player)?;
    let conn = &session.conn;
    let world = conn.world.clone();
    let settings = &world.settings.improve;

    let Some((item, _)) = held(conn, player, id) else {
        conn.log(&format!("   improve: item {id} is not in the inventory"));
        return Ok(Outcome::Unanswered);
    };
    let (template_id, level) = (item.template, item.improve_level);
    let template = world.catalog.get(template_id).map_or("", |one| one.xml.as_str()).to_owned();
    if !improvable(&template) || level >= settings.max_level {
        conn.log(&format!("   improve: item {id} ({template_id}) cannot be improved further"));
        return Ok(Outcome::Unanswered);
    }

    let chance = chance_for(settings, item);
    let tokens = tokens.min(tokens_allowed(settings, chance));
    let cost = cost_of(&template);
    let money = money_for(settings, &template, level);
    let pieces = pieces_for(&template, level);

    let short_of_money = player.data.money < money;
    let short_of_pieces =
        cost.item[0] > 0 && inventory::pieces_carried(&player.data, cost.item[0]) < pieces;
    let short_of_tokens =
        tokens > 0 && inventory::pieces_carried(&player.data, settings.token_item) < tokens;
    if short_of_money || short_of_pieces || short_of_tokens {
        conn.log(&format!("   improve: item {id} is not paid for ({money} money, {pieces} pieces, {tokens} tokens)"));
        return Ok(Outcome::Unanswered);
    }

    let before = player.data.money;
    player.data.money -= money;
    let mut changed: Vec<ItemEntry> = Vec::new();
    let mut gone: Vec<i64> = Vec::new();
    for (template, amount) in [(cost.item[0], pieces), (settings.token_item, tokens)] {
        if template > 0
            && amount > 0
            && let Some((smaller, taken)) = inventory::take_carried(&mut player.data, template, amount)
        {
            changed.extend(smaller);
            gone.extend(taken);
        }
    }

    let worked = random::<f64>() * 100.0 < chance + settings.token_percent * f64::from(tokens);
    if let Some(item) = player.data.items.iter_mut().find(|item| item.id == id) {
        if worked {
            item.improve_level += 1;
            item.improve_fails = 0;
        } else {
            item.improve_fails += 1;
            // «При неудачной попытке, вы также будете терять -1 к максимальной
            // базовой прочности предмета» — guide 844577800.
            item.durability_lost += 1;
        }
        // «При каждой попытки улучшения (удачной или не удачной), вы
        // восстанавливаете прочность предмета»: whole again, at its new top.
        item.durability = top_durability(settings, &template, item.improve_level, item.durability_lost);
        changed.push(item.clone());
    }

    conn.save(player).await?;
    let mut w = AfcWriter::new();
    w.int64(id).boolean(worked);
    conn.send(msg::IMPROVE_RESULT, w.finish()).await?;
    for id in gone {
        inventory::send_removed(conn, id).await?;
    }
    inventory::send_updates(conn, player.data.id, &changed).await?;
    character::send_money(conn, player, player.data.money - before).await?;
    conn.log(&format!(
        "   -> 235 improve item {id} ({template_id}) +{level}: {}, {money} money and {tokens} tokens spent",
        if worked { "worked" } else { "failed" }
    ));
    Ok(Outcome::Answered)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::afc::AfcReader;
    use crate::config::CatalogItem;
    use crate::game::probe::{self, Probe};
    use crate::storage::CharacterData;

    /// «Колба-II», word for word out of the player's copy of the game.
    const FLASK: &str = "<wpn_add><base><tid>1031</tid><isImproved>1</isImproved><impCost>money=1.3;wpn=1179|1|0</impCost><impProc>0.7|1|0</impProc><basePar>20000/50/0</basePar><defDur>100</defDur><priceCr>8000</priceCr><baseQuality>2</baseQuality></base></wpn_add>";

    fn settings() -> ImproveSettings {
        ImproveSettings {
            max_level: 15,
            base_percent: 75.0,
            percent_per_level: 5.0,
            min_percent: 5.0,
            token_item: 1237,
            token_percent: 5.0,
            fail_percent: 5.0,
            money_growth: 1.3,
            money_factor: 1.0,
            growth_per_level: 4.0,
            missing_fields: Default::default(),
        }
    }

    fn piece(level: i32, fails: i32) -> ItemEntry {
        ItemEntry { id: 1, template: 1031, count: 1, durability: 1.0, improve_level: level, improve_fails: fails, ..Default::default() }
    }

    #[test]
    fn the_cost_line_is_read_as_the_client_writes_it() {
        assert_eq!(cost_of(FLASK), Cost { money_factor: 1.3, item: [1179, 1] });
        assert_eq!(growth_of(FLASK), [0.7, 1.0, 0.0]);
        assert!(improvable(FLASK));
        assert!(!improvable("<wpn_add><base><basePar>1/2/3</basePar></base></wpn_add>"));
    }

    #[test]
    fn a_step_costs_more_than_the_one_before_it() {
        let settings = settings();
        assert_eq!(money_for(&settings, FLASK, 0), 10400);
        assert_eq!(money_for(&settings, FLASK, 1), 13520);
        assert_eq!(pieces_for(FLASK, 0), 1);
        assert_eq!(pieces_for(FLASK, 9), 10);
        // Ticket #10 again: «отрезать один ноль». The whole price is what the
        // knob takes, the client's own factor and the growth both left alone.
        let cheaper = ImproveSettings { money_factor: 0.1, ..settings };
        assert_eq!(money_for(&cheaper, FLASK, 0), 1040);
        assert_eq!(money_for(&cheaper, FLASK, 1), 1352);
    }

    #[test]
    fn the_last_step_is_the_five_percent_the_developers_announced() {
        // «вы улучшаете удочку с 14 на 15й уровень, у вас 5% шанс успеха»
        // (announcement of 2019-02-15). A failed attempt is not wasted: the
        // same example has the next one start at 10%.
        let settings = settings();
        assert_eq!(chance_for(&settings, &piece(14, 0)), 5.0);
        assert_eq!(chance_for(&settings, &piece(14, 1)), 10.0);
        assert_eq!(chance_for(&settings, &piece(0, 0)), 75.0);
        // Five tokens on top of the 5% make the 30% of that same example.
        assert_eq!(chance_for(&settings, &piece(14, 0)) + settings.token_percent * 5.0, 30.0);
        // The slider stops where the chance reaches 100.
        assert_eq!(tokens_allowed(&settings, 5.0), 19);
        assert_eq!(tokens_allowed(&settings, 100.0), 0);
    }

    fn flask() -> CatalogItem {
        CatalogItem { id: 1031, kind: 16, xml: FLASK.to_owned(), stacks: false, ..Default::default() }
    }

    fn token(id: i32) -> CatalogItem {
        CatalogItem { id, kind: 27, xml: "<wpn_add><base /></wpn_add>".to_owned(), stacks: true, max_count: 99, ..Default::default() }
    }

    fn carried(id: i64, template: i32, count: i32) -> ItemEntry {
        ItemEntry { id, bag: 1, cell: id as i32, count, durability: 1.0, template, ..Default::default() }
    }

    /// Ticket #10: the window never opened and the tokens lay dead, because the
    /// server answered neither 230 nor 235.
    #[tokio::test]
    async fn a_step_is_paid_for_and_the_piece_carries_it_afterwards() {
        let mut game = Probe::with_catalog(vec![flask(), token(1179), token(1237)]).await;
        let mut worn = carried(1, 1031, 1);
        worn.durability = 40.0;
        let items = vec![worn, carried(2, 1179, 10), carried(3, 1237, 10)];
        game.enter(CharacterData { level: 10, base: 1, money: 1_000_000, items, ..Default::default() }).await;
        game.sent();

        // 230 says what the step costs: «Колба-II» is 8000 x 1.3 of money and
        // one «Жетон трофейщика», and the chance starts at the shipped 75%.
        let mut w = AfcWriter::new();
        w.int64(1);
        assert_eq!(game.client(msg::IMPROVE_WINDOW, w.finish()).await, Outcome::Answered);
        let sent = game.sent();
        let payload = probe::last(&sent, msg::IMPROVE_WINDOW);
        let mut r = AfcReader::new(&payload);
        assert_eq!(r.int64().unwrap(), 1);
        r.int32().unwrap();
        assert_eq!(r.single().unwrap(), 75.0);
        // «paramsup»: 0.7 of one 4% step.
        assert_eq!(r.single().unwrap(), 2.8);
        r.int32().unwrap();
        // 8000 x 1.3 of the client's own factor, with the tenth the server takes.
        assert_eq!(r.int32().unwrap(), 1040);
        assert_eq!([r.int32().unwrap(), r.int32().unwrap()], [1179, 1]);
        assert_eq!(r.int32().unwrap(), 1237);

        // 235 takes it. Ten tokens on top of 75% make it certain, so the only
        // outcome the test can see is the one it asked for.
        let mut w = AfcWriter::new();
        w.int64(1).int32(10);
        assert_eq!(game.client(msg::IMPROVE_RESULT, w.finish()).await, Outcome::Answered);
        let sent = game.sent();
        let payload = probe::last(&sent, msg::IMPROVE_RESULT);
        let mut r = AfcReader::new(&payload);
        assert_eq!(r.int64().unwrap(), 1);
        // The bool that follows: 75% and five tokens over the top cannot fail.
        assert_eq!(r.rest(), [1]);

        let player = game.session.player.as_ref().expect("in the game");
        let flask = player.data.items.iter().find(|item| item.id == 1).expect("the keepnet");
        assert_eq!(flask.improve_level, 1);
        assert_eq!(flask.improve_fails, 0);
        // «При каждой попытки улучшения ... вы восстанавливаете прочность
        // предмета» (guide 844577800): it went in worn to 40 of its 100, and
        // comes out whole at the 104 that «+1» makes of its `<defDur>`.
        assert_eq!(flask.durability, 104.0);
        assert_eq!(flask.durability_lost, 0);
        // Paid: the money, one «Жетон трофейщика», and the five tokens the
        // slider would have allowed out of the ten asked for.
        assert_eq!(player.data.money, 1_000_000 - 1040);
        assert_eq!(inventory::pieces_carried(&player.data, 1179), 9);
        assert_eq!(inventory::pieces_carried(&player.data, 1237), 5);
        // And the client now reads «+1» and the grown test out of the description.
        let xml = inventory::item_xml(&game.session.conn.world, flask);
        assert!(xml.contains("<implevel>1</implevel>"), "{xml}");
        assert!(xml.contains("<basePar>20560/52/0</basePar>"), "{xml}");
    }

    /// A piece whose description says nothing about improving is left alone,
    /// and so is one that has run out of levels.
    #[tokio::test]
    async fn only_what_the_client_offers_can_be_improved() {
        let plain = CatalogItem {
            id: 9001,
            kind: 1,
            xml: "<wpn_add><base><basePar>3/3/200</basePar><priceCr>100</priceCr></base></wpn_add>".to_owned(),
            ..Default::default()
        };
        let mut game = Probe::with_catalog(vec![flask(), plain]).await;
        let mut topped = carried(2, 1031, 1);
        topped.improve_level = 15;
        let items = vec![carried(1, 9001, 1), topped];
        game.enter(CharacterData { level: 10, base: 1, money: 1_000_000, items, ..Default::default() }).await;
        game.sent();

        for id in [1, 2] {
            let mut w = AfcWriter::new();
            w.int64(id);
            assert_eq!(game.client(msg::IMPROVE_WINDOW, w.finish()).await, Outcome::Unanswered);
            let mut w = AfcWriter::new();
            w.int64(id).int32(0);
            assert_eq!(game.client(msg::IMPROVE_RESULT, w.finish()).await, Outcome::Unanswered);
        }
        let player = game.session.player.as_ref().expect("in the game");
        assert_eq!(player.data.money, 1_000_000);
    }

    #[test]
    fn improving_grows_the_numbers_the_client_reads() {
        // 0.7 of a step a level on the first number, a whole step on the
        // second, and the third left alone because its weight is 0.
        let settings = settings();
        let plus_ten = applied(&settings, FLASK, 10, 0).unwrap();
        assert!(plus_ten.contains("<implevel>10</implevel>"), "{plus_ten}");
        assert!(plus_ten.contains("<basePar>26360.955/74.012/0</basePar>"), "{plus_ten}");
        // An unimproved piece keeps its description exactly as it was.
        assert_eq!(applied(&settings, FLASK, 0, 0), None);
        assert_eq!(applied(&settings, "<wpn_add><base><basePar>1/2/3</basePar></base></wpn_add>", 5, 0), None);
    }

    /// Ticket #10: «если у конструкта 0 уровня базовая прочность была 140, то
    /// на 9 уровне уже 189». The top durability is in `<defDur>`, where the
    /// client reads it, and it grows by the same step as everything else —
    /// less the point each failed attempt has taken off it.
    #[test]
    fn improving_raises_the_top_durability_and_failing_lowers_it() {
        let settings = settings();
        let rod = "<wpn_add><base><isImproved>1</isImproved><impProc>1|1|1</impProc><basePar>2.5/2.5/150</basePar><defDur>140</defDur></base></wpn_add>";
        assert_eq!(top_durability(&settings, rod, 0, 0), 140.0);
        assert_eq!(top_durability(&settings, rod, 9, 0), 199.0);
        assert_eq!(top_durability(&settings, rod, 9, 10), 189.0);
        // Never nothing, however many attempts were spoiled.
        assert_eq!(top_durability(&settings, rod, 0, 999), 1.0);
        let plus_nine = applied(&settings, rod, 9, 10).unwrap();
        assert!(plus_nine.contains("<defDur>189</defDur>"), "{plus_nine}");
        // What the failures took shows even at «+0», and without a «+0» badge.
        let spoiled = applied(&settings, rod, 0, 3).unwrap();
        assert!(spoiled.contains("<defDur>137</defDur>"), "{spoiled}");
        assert!(!spoiled.contains("<implevel>"), "{spoiled}");
    }

    /// A step that fails takes its point off the top and still fills the piece
    /// up: «При каждой попытки улучшения (удачной или не удачной), вы
    /// восстанавливаете прочность предмета» (guide 844577800).
    #[tokio::test]
    async fn a_step_that_fails_costs_a_point_of_the_top_and_mends_the_piece() {
        let mut game = Probe::with_catalog(vec![flask(), token(1179), token(1237)]).await;
        let mut worn = carried(1, 1031, 1);
        worn.durability = 12.0;
        // At «+14» the chance is the announced 5%, and no token is spent here,
        // so the roll is all but certain to fail; the test allows for both.
        worn.improve_level = 14;
        let items = vec![worn, carried(2, 1179, 20), carried(3, 1237, 10)];
        game.enter(CharacterData { level: 10, base: 1, money: 10_000_000, items, ..Default::default() }).await;
        game.sent();

        let mut w = AfcWriter::new();
        w.int64(1).int32(0);
        assert_eq!(game.client(msg::IMPROVE_RESULT, w.finish()).await, Outcome::Answered);
        let player = game.session.player.as_ref().expect("in the game");
        let flask = player.data.items.iter().find(|item| item.id == 1).expect("the keepnet");
        let worked = flask.improve_level == 15;
        assert_eq!(flask.durability_lost, i32::from(!worked));
        let settings = &game.session.conn.world.settings.improve;
        assert_eq!(flask.durability, top_durability(settings, FLASK, flask.improve_level, flask.durability_lost));
        assert!(flask.durability > 100.0, "{}", flask.durability);
    }

    /// Ticket #10 again: a «+15» rod had grown by a seventh, because the growth
    /// read `<impProc>` as the percent itself. The guides give the fish a line
    /// holds at «+0» and at «+15», and the heaviest of them is its test times
    /// 1.5, so they pin the growth from the outside.
    #[test]
    fn a_plus_fifteen_line_holds_what_the_guides_say_it_holds() {
        let settings = settings();
        let test_of = |xml: &str, level: i32| -> f64 {
            let grown = applied(&settings, xml, level, 0).unwrap();
            field(&grown, "basePar").unwrap().split('/').next().unwrap().parse().unwrap()
        };
        // «Мононить-спец+0 ... до 10,5кг, Мононить-спец+15 ... до 18,954кг»
        // (guide 1102257736). Test 7, growth `1|0|0`.
        let mono = "<wpn_add><base><isImproved>1</isImproved><impProc>1|0|0</impProc><basePar>7/0.28/75</basePar></base></wpn_add>";
        assert!((test_of(mono, 15) * 1.5 - 18.954).abs() < 0.05, "{}", test_of(mono, 15));
        // Its diameter and length are the two zeros, and they do not budge.
        let grown = applied(&settings, mono, 15, 0).unwrap();
        assert!(grown.contains("/0.28/75</basePar>"), "{grown}");
        // «Леска Пустошей 15+15 ... до 44,021кг»: `1.2|0.05|1.1` over the
        // test of 14.4 that fourteen components of the craft make of its 6.
        let waste = "<wpn_add><base><isImproved>1</isImproved><impProc>1.2|0.05|1.1</impProc><basePar>14.4/0.15/45</basePar></base></wpn_add>";
        assert!((test_of(waste, 15) * 1.5 - 44.021).abs() < 0.4, "{}", test_of(waste, 15));
    }

    /// «Лайн-конструкт» is the one improvable piece with no `<impProc>`, and
    /// the guide has it going from 14,21кг of fish at «+0» to 26,535кг at «+15»
    /// all the same — the test of a twelve-component craft, 9.8, grown alone.
    #[test]
    fn a_piece_that_names_no_growth_grows_its_first_number() {
        let settings = settings();
        let line = "<wpn_add><base><isImproved>1</isImproved><impCost>money=0.5;wpn=1179|1|0</impCost><basePar>9.8/0.25/42</basePar></base></wpn_add>";
        assert_eq!(growth_of(line), [1.0, 0.0, 0.0]);
        let grown = applied(&settings, line, 15, 0).unwrap();
        assert!(grown.contains("<basePar>17.649/0.25/42</basePar>"), "{grown}");
        assert!((17.649 * 1.5 - 26.535f64).abs() < 0.1);
    }

    /// «Каждые 3 уровня улучшения, меняют цвет предмета» (guide 844577800):
    /// the frame the icon is drawn in is the item's own `<quality>`.
    #[test]
    fn every_third_level_reframes_the_icon() {
        let settings = settings();
        let rod = "<wpn_add><base><quality>0</quality><isImproved>1</isImproved><impProc>1|1|1</impProc><basePar>2.5/2.5/150</basePar></base></wpn_add>";
        for (level, quality) in [(1, 0), (3, 1), (8, 2), (15, 5)] {
            let grown = applied(&settings, rod, level, 0).unwrap();
            assert!(grown.contains(&format!("<quality>{quality}</quality>")), "+{level}: {grown}");
        }
    }
}
