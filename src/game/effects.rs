//! Timed effects that items switch on: cards and packages through their use
//! scripts (`gu:addActiveEffectLUA`), food, drink and medicine through the
//! `<use_effect>` block of the item itself. The client draws them from its
//! `ActiveIcons.xml`, which also names them. The character keeps the effect's
//! end and strength among its quest values. A second use does not add up: the
//! effect lasts until the later of the two ends, at the stronger force (the
//! record token's description: «эффекты не суммируются»).

use anyhow::Result;
use chrono::{DateTime, Local, Utc};

use super::{Conn, Player, vip};
use crate::afc::AfcWriter;
use crate::messages as msg;
use crate::storage::CharacterData;

/// «Регенерация [X]»: X life a second.
pub const REGENERATION: i32 = 19;
/// «Обучение +[X]%»: X percent more experience for a fish.
pub const EDUCATION: i32 = 21;
/// «Сытость»: «Вы не хотите есть. Эффекты пищи снижены на [X]% а доп. эффекты
/// не применяются» — one of the three that follow using food, drink and
/// medicine and hold the next one of that kind back.
pub const SATIETY: i32 = 23;
/// «Интоксикация»: the same for medicine.
pub const INTOXICATION: i32 = 24;
/// «Отсутствие жажды»: the same for drink.
pub const NO_THIRST: i32 = 25;
/// «Изучение навыков»: X percent more of that experience into the skill on
/// study (the guide: baked corn gives 10%, roast 25%).
pub const SKILL_LEARNING: i32 = 27;
/// «Регенерация выносливости»: X stamina a second.
pub const STAMINA_REGENERATION: i32 = 28;
/// The VIP icon; as an effect it is a short patent.
pub const VIP: i32 = 20;
/// Effects the server keeps; any other an item names is only logged.
const KEPT: [i32; 7] =
    [REGENERATION, EDUCATION, SKILL_LEARNING, STAMINA_REGENERATION, SATIETY, INTOXICATION, NO_THIRST];

fn until_key(effect: i32) -> String {
    format!("effect_{effect}_until")
}

fn force_key(effect: i32) -> String {
    format!("effect_{effect}_force")
}

fn now_seconds() -> i64 {
    Utc::now().timestamp()
}

/// The force of an effect that has not run out, or `None`.
fn force_at(character: &CharacterData, effect: i32, now: i64) -> Option<i32> {
    let until = i64::from(character.quest_values.get(&until_key(effect)).copied().unwrap_or(0));
    (until > now).then(|| character.quest_values.get(&force_key(effect)).copied().unwrap_or(0))
}

/// 1 plus the percent of «Обучение» while it lasts.
pub fn education(character: &CharacterData) -> f64 {
    force_at(character, EDUCATION, now_seconds()).map_or(1.0, |percent| 1.0 + f64::from(percent) / 100.0)
}

/// The percent an effect holds while it lasts, 0 when it is not on.
pub fn percent(character: &CharacterData, effect: i32) -> i32 {
    force_at(character, effect, now_seconds()).unwrap_or(0)
}

/// 1 plus the percent of «Изучение навыков» while it lasts.
pub fn skill_learning(character: &CharacterData) -> f64 {
    force_at(character, SKILL_LEARNING, now_seconds()).map_or(1.0, |percent| 1.0 + f64::from(percent) / 100.0)
}

/// Life and stamina a second from the two regeneration effects.
pub fn regeneration(character: &CharacterData) -> [f32; 2] {
    let now = now_seconds();
    let at = |effect| force_at(character, effect, now).unwrap_or(0) as f32;
    [at(REGENERATION), at(STAMINA_REGENERATION)]
}

/// What an item switches on when it is used: icon, force and seconds, from its
/// `<use_effect>` block — `<effect id="19" value="8/0/0" time="3600" />`. Food
/// and medicine carry their timed part there, the way the client's tooltip
/// lists it under «Эффекты при использовании».
pub fn of_item(xml: &str) -> Vec<(i32, i32, i64)> {
    let Some(block) = xml.split_once("<use_effect>").and_then(|(_, rest)| rest.split_once("</use_effect>")) else {
        return Vec::new();
    };
    block
        .0
        .split("<effect")
        .skip(1)
        .filter_map(|entry| {
            let id = attribute(entry, "id")?.parse().ok()?;
            let force = attribute(entry, "value")?.split('/').next()?.parse::<f64>().ok()? as i32;
            let seconds = attribute(entry, "time")?.parse().ok()?;
            Some((id, force, seconds))
        })
        .collect()
}

fn attribute<'a>(entry: &'a str, name: &str) -> Option<&'a str> {
    entry.split_once(&format!("{name}=\""))?.1.split('"').next()
}

/// How the client's `ActiveIcons.xml` names an effect, for the chat line.
fn told(effect: i32, force: i32) -> String {
    match effect {
        REGENERATION => format!("«Регенерация»: +{force} жизни в секунду"),
        SATIETY => format!("«Сытость»: пища действует на {force}% слабее"),
        INTOXICATION => format!("«Интоксикация»: медикаменты действуют на {force}% слабее"),
        NO_THIRST => format!("«Отсутствие жажды»: напитки действуют на {force}% слабее"),
        EDUCATION => format!("«Обучение +{force}%»"),
        SKILL_LEARNING => format!("«Изучение навыков +{force}%»"),
        STAMINA_REGENERATION => format!("«Регенерация выносливости»: +{force} в секунду"),
        other => format!("эффект {other}"),
    }
}

fn start_at(character: &mut CharacterData, effect: i32, force: i32, seconds: i64, now: i64) {
    let force = force_at(character, effect, now).map_or(force, |old| old.max(force));
    let until = i64::from(character.quest_values.get(&until_key(effect)).copied().unwrap_or(0)).max(now + seconds);
    character.quest_values.insert(until_key(effect), until as i32);
    character.quest_values.insert(force_key(effect), force);
}

/// Case 260 for one kept effect: int icon, 3 x double for the tooltip's [X],
/// [Y], [Z], end date, bool never ends.
async fn send_icon(conn: &Conn, effect: i32, force: i32, until: i64) -> Result<()> {
    let ends = DateTime::from_timestamp(until, 0).map_or_else(|| Local::now().naive_local(), |at| at.with_timezone(&Local).naive_local());
    let mut w = AfcWriter::new();
    w.int32(effect).double(f64::from(force)).double(0.0).double(0.0);
    w.date_time(ends);
    w.boolean(false);
    conn.send(msg::ACTIVE_ICONS, w.finish()).await
}

/// The icons of the effects still running, when the character enters the game.
pub async fn send_icons(conn: &Conn, character: &CharacterData) -> Result<()> {
    let now = now_seconds();
    for effect in KEPT {
        if let Some(force) = force_at(character, effect, now) {
            let until = i64::from(character.quest_values.get(&until_key(effect)).copied().unwrap_or(0));
            send_icon(conn, effect, force, until).await?;
        }
    }
    Ok(())
}

/// Switches an effect on for `seconds`. Returns what to tell the player, or
/// `None` for an effect the server does not know.
pub async fn start(conn: &Conn, player: &mut Player, effect: i32, force: i32, seconds: i64) -> Result<Option<String>> {
    let minutes = seconds / 60;
    match effect {
        VIP => {
            let now = now_seconds();
            player.data.vip_until = player.data.vip_until.max(now + seconds);
            conn.save(player).await?;
            vip::send_icon(conn, &player.data).await?;
            Ok(Some(format!("VIP на {minutes} мин.")))
        }
        kept if KEPT.contains(&kept) => {
            let now = now_seconds();
            start_at(&mut player.data, effect, force, seconds, now);
            conn.save(player).await?;
            let until = i64::from(player.data.quest_values[&until_key(effect)]);
            let force = player.data.quest_values[&force_key(effect)];
            send_icon(conn, effect, force, until).await?;
            Ok(Some(format!("{} на {minutes} мин.", told(effect, force))))
        }
        _ => {
            conn.log(&format!("   effect {effect} (force {force}, {seconds} s) is not kept by the server"));
            Ok(None)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_use_effects_of_the_royal_soup() {
        let xml = r#"<wpn_add><base><basePar>100/100/100</basePar></base><use_effect><effect id="19" value="8/0/0" time="3600" /><effect id="28" value="8/0/0" time="3600" /><effect id="21" value="30/0/0" time="3600" /></use_effect></wpn_add>"#;
        assert_eq!(of_item(xml), vec![(19, 8, 3600), (28, 8, 3600), (21, 30, 3600)]);
        assert!(of_item("<wpn_add><base /></wpn_add>").is_empty());
    }

    #[test]
    fn education_runs_out() {
        let mut character = CharacterData::default();
        start_at(&mut character, EDUCATION, 50, 7200, 1000);
        assert_eq!(force_at(&character, EDUCATION, 1000), Some(50));
        assert_eq!(force_at(&character, EDUCATION, 8200), None);
    }

    #[test]
    fn a_second_use_does_not_add_up() {
        let mut character = CharacterData::default();
        start_at(&mut character, EDUCATION, 50, 7200, 1000);
        start_at(&mut character, EDUCATION, 20, 300, 2000);
        assert_eq!(force_at(&character, EDUCATION, 8000), Some(50));
        assert_eq!(force_at(&character, EDUCATION, 8200), None);
    }
}
