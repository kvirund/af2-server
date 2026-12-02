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
//! * `<impProc>0.7|1|0</impProc>` — what one step adds to the three numbers of
//!   `basePar`, in percent of the piece's own. A zero leaves that number alone,
//!   which is how «Мононить-спец» (`1|0|0`) grows in test and keeps its
//!   diameter and length.
//!
//! The level itself goes back to the client inside the description as
//! `<implevel>`, which is where the client reads it from (`EKBAPCMPANI`); the
//! «+N» badge on the icon and the improved numbers both come from there, so
//! nothing else has to be sent.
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

/// The text between `<tag>` and `</tag>`, of the first such tag.
fn field<'a>(xml: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let rest = xml.split_once(&open)?.1;
    Some(rest.split_once(&format!("</{tag}>"))?.0.trim())
}

fn number(xml: &str, tag: &str) -> f64 {
    field(xml, tag).and_then(|text| text.replace(',', ".").parse().ok()).unwrap_or(0.0)
}

/// What one step of this piece costs, as `<impCost>` gives it: the money factor
/// and the item asked on top, [template, pieces].
#[derive(Debug, PartialEq)]
pub struct Cost {
    pub money_factor: f64,
    pub item: [i32; 2],
}

/// The per-step growth of the three `basePar` numbers, in percent.
pub type Growth = [f64; 3];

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
    parse_growth(field(xml, "impProc").unwrap_or(""))
}

/// The money one more step costs. The per-item factor is the client's; that the
/// price grows from level to level, and how fast, is ours (`moneyGrowth`).
pub fn money_for(settings: &ImproveSettings, xml: &str, level: i32) -> i64 {
    let price = number(xml, "priceCr");
    let factor = cost_of(xml).money_factor;
    (price * factor * settings.money_growth.powi(level)).round() as i64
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

/// The piece's description with its improvement written in: the `+N` the client
/// reads back out of `<implevel>`, and `basePar` grown by `<impProc>` per level.
pub fn applied(xml: &str, level: i32) -> Option<String> {
    if level <= 0 || !improvable(xml) {
        return None;
    }
    let growth = growth_of(xml);
    let grown = field(xml, "basePar").map(|base| {
        base.split('/')
            .enumerate()
            .map(|(slot, number)| {
                let value: f64 = number.trim().replace(',', ".").parse().unwrap_or(0.0);
                let percent = growth.get(slot).copied().unwrap_or(0.0);
                let grown = value * (1.0 + percent / 100.0 * f64::from(level));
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
    out = out.replacen("<base>", &format!("<base><implevel>{level}</implevel>"), 1);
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
    let gain = growth_of(&template)[0];
    let quality = number(&xml, "baseQuality") as i32;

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
        }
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
        let items = vec![carried(1, 1031, 1), carried(2, 1179, 10), carried(3, 1237, 10)];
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
        assert_eq!(r.single().unwrap(), 0.7);
        r.int32().unwrap();
        assert_eq!(r.int32().unwrap(), 10400);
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
        // Paid: the money, one «Жетон трофейщика», and the five tokens the
        // slider would have allowed out of the ten asked for.
        assert_eq!(player.data.money, 1_000_000 - 10400);
        assert_eq!(inventory::pieces_carried(&player.data, 1179), 9);
        assert_eq!(inventory::pieces_carried(&player.data, 1237), 5);
        // And the client now reads «+1» and the grown test out of the description.
        let xml = inventory::item_xml(&game.session.conn.world, flask);
        assert!(xml.contains("<implevel>1</implevel>"), "{xml}");
        assert!(xml.contains("<basePar>20140/50.5/0</basePar>"), "{xml}");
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
        // 0.7% of 20000 a level in test, 1% of 50 in the second number, and the
        // third is left alone because its growth is 0.
        let plus_ten = applied(FLASK, 10).unwrap();
        assert!(plus_ten.contains("<implevel>10</implevel>"), "{plus_ten}");
        assert!(plus_ten.contains("<basePar>21400/55/0</basePar>"), "{plus_ten}");
        // An unimproved piece keeps its description exactly as it was.
        assert_eq!(applied(FLASK, 0), None);
        assert_eq!(applied("<wpn_add><base><basePar>1/2/3</basePar></base></wpn_add>", 5), None);
    }
}
