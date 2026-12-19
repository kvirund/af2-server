//! Items used with «Использовать» (wtype 30, and tokens of wtype 27): boxes,
//! packages, recipe collections, implants, trips, effect cards. The client
//! shows the bar and then sends 275 with the item, the same as for a course.
//! What each one does is its own use script in the client's item table
//! (`scripts.rs`): the server runs that, not a list of its own.

use anyhow::Result;
use rand::random;

use super::{Conn, Outcome, Player, character, chat, crafting, effects, inventory, perks, scripts, travel, vip, vitals};
use super::scripts::Action;
use crate::afc::AfcWriter;
use crate::messages as msg;

/// Free attribute points an implant has given, on top of what the levels gave
/// (`gu.nav_point`). «Образец довоенных технологий. При использовании даёт 3
/// свободных очка параметров» — the description of «Имплант-III» (ticket #19).
pub const PARAMETER_POINTS: &str = "nav_point";

/// An item to give: template, pieces, param, and whether the client should
/// show it in its "you got" window (case 1704), as the scripts that pick do.
type Gift = (i32, i32, i32, bool);

/// Items first, so that nothing is spent when they do not fit.
fn gifts(actions: &[Action], roll: &mut impl FnMut() -> f64) -> Vec<Gift> {
    let mut out = Vec::new();
    for action in actions {
        match action {
            Action::Give { item, count } => out.push((*item, (*count).max(1), 0, false)),
            Action::Pick { choices, card } => {
                let Some(choice) = scripts::pick(choices, roll()) else { continue };
                let count = if choice.max > 0 { choice.min + ((roll() * f64::from(choice.max - choice.min + 1)) as i32).min(choice.max - choice.min) } else { 1 };
                match card {
                    Some((item, species)) if *item == choice.item && !species.is_empty() => {
                        let at = ((roll() * species.len() as f64) as usize).min(species.len() - 1);
                        out.push((choice.item, 1, species[at], true));
                    }
                    _ => out.push((choice.item, count.max(1), 0, true)),
                }
            }
            _ => {}
        }
    }
    out
}

fn name_of(conn: &Conn, template: i32, param: i32) -> String {
    let name = conn.world.catalog.get(template).map_or_else(|| template.to_string(), |item| item.name.clone());
    let species = conn.world.fish.get(param).map_or("?", |species| species.name.as_str());
    name.replace("{0}", species)
}

async fn show_item(conn: &Conn, id: i64) -> Result<()> {
    let mut w = AfcWriter::new();
    w.int64(id);
    conn.send(msg::ITEM_RECEIVED, w.finish()).await
}

/// Runs one action that is not an item. Returns a line for the chat.
async fn run(conn: &Conn, player: &mut Player, action: &Action) -> Result<Option<String>> {
    let world = conn.world.clone();
    let done = match action {
        Action::Give { .. } | Action::Pick { .. } => None,
        Action::TeachRecipe { recipe, uses } => {
            match world.recipes.iter().find(|one| one.id == *recipe) {
                Some(found) if !found.default => {
                    crafting::add_uses(&mut player.data.known_recipes, *recipe, *uses);
                    conn.save(player).await?;
                    Some(format!("рецепт {recipe}"))
                }
                _ => {
                    conn.log(&format!("   recipe {recipe} is unknown or known to all"));
                    None
                }
            }
        }
        Action::Effect { effect, force, seconds } => effects::start(conn, player, *effect, *force, *seconds).await?,
        Action::Experience(amount) => {
            character::award_experience(conn, player, *amount as i32, 1.0).await?;
            Some(format!("{amount} опыта"))
        }
        Action::VipDays(days) => {
            vip::grant(conn, player, *days, 0).await?;
            Some(format!("VIP-премиум продлён на {days} дн."))
        }
        Action::WorkPoints(amount) => {
            let most = world.settings.vitals.max_work_points;
            if let Some(now) = player.data.vitals.as_mut() {
                now.work_points = (now.work_points + *amount as f32).min(most.max(now.work_points));
            }
            conn.save(player).await?;
            vitals::send(conn, player).await?;
            Some(format!("{amount} ОР"))
        }
        Action::Premium(amount) => {
            player.data.premium += amount;
            conn.save(player).await?;
            character::send_money(conn, player, 0).await?;
            Some(format!("{amount} эргов"))
        }
        Action::ParameterPoints(points) => {
            *player.data.quest_values.entry(PARAMETER_POINTS.into()).or_insert(0) += points;
            conn.save(player).await?;
            character::send_update(conn, player).await?;
            Some(format!("+{points} к свободным очкам параметров"))
        }
        Action::ResetParameters => {
            let returned = perks::reset_points(&mut player.data);
            conn.save(player).await?;
            character::send_update(conn, player).await?;
            let free = perks::free_points(&world.settings.attributes, &player.data);
            Some(format!("параметры сброшены, возвращено {returned} оч., свободных очков теперь {free}"))
        }
        Action::Travel { base, location, timed } => {
            if *timed {
                conn.log("   timed trip: the server keeps no time limit, the base is open anyway");
            }
            travel::teleport(conn, player, *base, *location).await?;
            None
        }
        Action::BaseValue { prefix } => {
            let base = travel::current_base(&world.settings, player);
            *player.data.quest_values.entry(format!("{prefix}{base}")).or_insert(0) += 1;
            conn.save(player).await?;
            Some(format!("{prefix}{base} +1"))
        }
        Action::Unknown(call) => {
            conn.log(&format!("   script call {call} is not known to the server"));
            None
        }
    };
    Ok(done)
}

/// Client 275 for an item with a use script. `None` when it has none.
pub async fn open(conn: &Conn, player: &mut Player, id: i64, template: i32) -> Result<Option<Outcome>> {
    let world = conn.world.clone();
    let Some(item) = world.catalog.get(template) else {
        return Ok(None);
    };
    let Some(script) = scripts::script_of(&item.xml) else {
        return Ok(None);
    };
    let actions = scripts::parse(&script, &item.xml);
    let title = item.name.clone();
    if actions.is_empty() {
        conn.log(&format!("   item {template}: its script does nothing the server knows"));
        return Ok(None);
    }

    let mut roll = random::<f64>;
    let out = gifts(&actions, &mut roll);
    // Everything has to fit before the item is spent; the item's own cell is
    // not counted, so a nearly full page may refuse what would just fit.
    for (inside, count, param, _) in &out {
        let fits = world.catalog.get(*inside).is_some_and(|item| {
            inventory::plan_pieces_of(&world.settings.bags, &player.data, item, *count, *param).is_ok()
        });
        if !fits {
            chat::system(conn, &format!("{title}: содержимое не помещается в рюкзак.")).await?;
            conn.log(&format!("   item {template}: {inside} x{count} does not fit or is not in the catalog"));
            return Ok(Some(Outcome::Answered));
        }
    }
    inventory::use_piece(conn, player, id).await?;

    let mut got = Vec::new();
    for (inside, count, param, show) in out {
        let Some(item) = world.catalog.get(inside) else { continue };
        match inventory::give_of(conn, player, item, count, param).await? {
            Ok(changed) => {
                inventory::send_updates(conn, player.data.id, &changed).await?;
                if let Some(piece) = changed.iter().find(|entry| entry.template == inside).filter(|_| show) {
                    show_item(conn, piece.id).await?;
                }
                let name = name_of(conn, inside, param);
                got.push(if count > 1 { format!("{name} x{count}") } else { name });
            }
            Err(error) => conn.log(&format!("   item {inside} from {template} lost: {}", error.status())),
        }
    }
    conn.save(player).await?;
    let mut recipes = 0;
    for action in &actions {
        if let Some(line) = run(conn, player, action).await? {
            if matches!(action, Action::TeachRecipe { .. }) {
                recipes += 1;
            } else {
                got.push(line);
            }
        }
    }
    if recipes > 0 {
        got.push(format!("изучено рецептов: {recipes}"));
    }
    if !got.is_empty() {
        chat::system(conn, &format!("{title}: {}.", got.join(", "))).await?;
    }
    conn.log(&format!("   -> item {template} used: {}", got.join(", ")));
    Ok(Some(Outcome::Answered))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::CatalogItem;
    use crate::storage::CharacterData;
    use scripts::Choice;

    #[test]
    fn fixed_items_come_first_and_quietly() {
        let actions = vec![Action::Give { item: 1153, count: 3 }, Action::Experience(5), Action::Give { item: 1154, count: 1 }];
        assert_eq!(gifts(&actions, &mut || 0.5), vec![(1153, 3, 0, false), (1154, 1, 0, false)]);
    }

    #[test]
    fn a_pick_gives_a_count_or_a_fish_card() {
        let choices = vec![Choice { item: 1308, min: 10, max: 20, weight: 1.0 }, Choice { item: 1309, min: 0, max: 0, weight: 1.0 }];
        let pick = vec![Action::Pick { choices: choices.clone(), card: Some((1309, vec![77, 78])) }];
        let mut rolls = [0.1, 0.99].into_iter();
        assert_eq!(gifts(&pick, &mut || rolls.next().unwrap()), vec![(1308, 20, 0, true)]);
        let mut rolls = [0.9, 0.6].into_iter();
        assert_eq!(gifts(&pick, &mut || rolls.next().unwrap()), vec![(1309, 1, 78, true)]);
    }

    /// Tickets #19 and #20, the two halves of one misreading. «Имплант-III»
    /// says «даёт 3 свободных очка параметров», and the course that resets
    /// «параметры» takes the points back out of the four attributes of the
    /// card. The implant used to raise the skills limit instead, and the reset
    /// wiped the «Параметры» branch of the skill tree, leaving the card alone.
    #[tokio::test]
    async fn an_implant_gives_points_and_the_course_takes_them_back() {
        const USABLE: i32 = 30;
        let (implant, course) = (1424, 1407);
        let item = |id: i32, script: &str| CatalogItem {
            id,
            kind: USABLE,
            durability: 1.0,
            stacks: true,
            max_count: 99,
            xml: format!("<base><useScript>{script}</useScript></base>"),
            ..Default::default()
        };
        let catalog = vec![
            item(implant, "do  local ppt=3;  gu.nav_point=gu.nav_point+ppt;  gu:store();end;"),
            item(course, "do gu:resetParametrs();end;"),
        ];
        let mut game = crate::game::probe::Probe::with_catalog(catalog).await;
        let piece = |id: i64, template: i32| crate::storage::ItemEntry {
            id,
            bag: 1,
            cell: (id - 1) as i32,
            count: 1,
            durability: 1.0,
            template,
            ..Default::default()
        };
        // Level 10 gives eighteen points, and ten of them went into luck.
        let mut character = CharacterData { level: 10, items: vec![piece(1, implant), piece(2, course)], ..Default::default() };
        character.quest_values.insert("param_3".into(), 10);
        character.skills.insert(500, crate::storage::Skill { level: 3, experience: 10.0 });
        game.enter(character).await;

        let world = game.session.conn.world.clone();
        let free = |game: &crate::game::probe::Probe| {
            let player = game.session.player.as_ref().expect("in the game");
            perks::free_points(&world.settings.attributes, &player.data)
        };
        assert_eq!(free(&game), 8, "eighteen earned, ten in luck");

        let use_item = |id: i64| {
            let mut w = AfcWriter::new();
            w.int64(id);
            w.finish()
        };
        assert_eq!(game.client(msg::COURSE_STUDY, use_item(1)).await, Outcome::Answered);
        assert_eq!(free(&game), 11, "the implant gives three free points");

        assert_eq!(game.client(msg::COURSE_STUDY, use_item(2)).await, Outcome::Answered);
        assert_eq!(free(&game), 21, "the course takes the ten back out of luck");
        let player = game.session.player.as_ref().expect("in the game");
        assert_eq!(perks::points_in(&player.data, 3), 0, "luck stands at its base again");
        assert_eq!(player.data.skills[&500].level, 3, "the skill tree is not what the course resets");
    }
}
