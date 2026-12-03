//! NPC quest chains (`config/quests.json`): Василич, Жека, Игнат, Лиза, the
//! spinners' man at the lake, Кардан. Their texts are the client's dialog files;
//! what each step asks and gives is written in those texts where they say it,
//! and made up where they do not (see the config's comments).
//!
//! The tasks go into the client's task list with the board's records (cases
//! 675, 680, 670), under the quest categories of QTask.xml (below 1000). A
//! chain's place is the quest value `quest_<name>` (steps rewarded) and
//! `quest_<name>_on` (the current step's tasks taken).

use std::collections::BTreeMap;

use anyhow::Result;
use chrono::Utc;

use super::board::{self, FINISHED, PROGRESS, REMOVE, TAKEN};
use super::dialog::{COUNT_MARK, close, open, option, replace, text};
use super::fishing::TROPHY_CLASS;
use super::{Conn, Outcome, Player, Session, active, character, chat, crafting, inventory, keepnet, reputation, titles, travel};
use crate::afc::{AfcMessage, AfcWriter};
use crate::config::{QuestChain, QuestPage, QuestReward, QuestSettings, QuestStep, QuestTask, TaskKind};
use crate::messages as msg;
use crate::storage::{BoardTask, CaughtFish, CharacterData};

const FISH: i32 = 1;
const ITEM_MADE: i32 = 4;
const ITEM_HELD: i32 = 5;
/// The boat's state page and its marks.
const BOAT_FUEL_MARK: &str = "[cntp]";
const BOAT_BIOFUEL_MARK: &str = "[cntf]";
const BOAT_TOKENS_MARK: &str = "[cntt]";
const BOAT_FUEL: &str = "boat_fuel";
const COST_MARK: &str = "[cost]";

fn step_key(chain: &QuestChain) -> String {
    format!("quest_{}", chain.name)
}

fn taken_key(chain: &QuestChain) -> String {
    format!("quest_{}_on", chain.name)
}

fn value(character: &CharacterData, key: &str) -> i32 {
    character.quest_values.get(key).copied().unwrap_or(0)
}

/// How many steps of the chain are rewarded.
fn step_of(character: &CharacterData, chain: &QuestChain) -> usize {
    value(character, &step_key(chain)).max(0) as usize
}

fn finished(settings: &QuestSettings, character: &CharacterData, name: &str) -> bool {
    settings.chains.iter().find(|chain| chain.name == name).is_some_and(|chain| step_of(character, chain) >= chain.steps.len())
}

fn category_of(chain: &QuestChain, task: &QuestTask) -> i32 {
    if task.category > 0 { task.category } else { chain.category }
}

/// The config line behind a task in the list.
fn spec_of<'a>(settings: &'a QuestSettings, task: &BoardTask) -> Option<&'a QuestTask> {
    settings.chains.iter().flat_map(|chain| {
        chain.steps.iter().flat_map(move |step| step.tasks.iter().map(move |spec| (chain, spec)))
    })
    .find(|(chain, spec)| category_of(chain, spec) == task.category && spec.task == task.task)
    .map(|(_, spec)| spec)
}

fn is_quest(task: &BoardTask) -> bool {
    task.category < board::FIRST_BOARD_CATEGORY
}

/// The record for the client's list. Items go in `species` with kind 4 or 5.
fn record(chain: &QuestChain, spec: &QuestTask, id: i64) -> BoardTask {
    let (kind, species) = match spec.kind {
        TaskKind::Make => (ITEM_MADE, spec.item),
        TaskKind::Have => (ITEM_HELD, spec.item),
        _ => (FISH, spec.species),
    };
    BoardTask {
        id,
        base: spec.base,
        category: category_of(chain, spec),
        task: spec.task,
        kind,
        species,
        bait: spec.bait,
        target: spec.count.max(1),
        min_grams: spec.min_grams,
        max_grams: spec.max_grams,
        ..Default::default()
    }
}

/// What a fish adds to a task.
fn counts_for(spec: &QuestTask, fish: &CaughtFish, base: i32, location: i32, rod_kind: Option<i32>) -> i32 {
    let fits = spec.kind == TaskKind::Catch
        && (spec.species == 0 || spec.species == fish.species)
        && (spec.bait == 0 || spec.bait == fish.bait)
        && fish.grams >= spec.min_grams
        && (spec.max_grams == 0 || fish.grams <= spec.max_grams)
        && (spec.base == 0 || spec.base == base)
        && (spec.location == 0 || spec.location == location)
        && (!spec.trophy || fish.size_class == TROPHY_CLASS)
        && (spec.rod_kind == 0 || rod_kind == Some(spec.rod_kind));
    match (fits, spec.weighed) {
        (false, _) => 0,
        (true, true) => fish.grams,
        (true, false) => 1,
    }
}

/// Sends the changed lines and their events: 5 progress, 4 done.
async fn send_changed(conn: &Conn, changed: &[BoardTask]) -> Result<()> {
    if changed.is_empty() {
        return Ok(());
    }
    board::send_tasks(conn, msg::TASK_UPDATES, &changed.iter().collect::<Vec<_>>()).await?;
    let events: Vec<(i32, i64)> =
        changed.iter().map(|task| (if task.progress >= task.target { FINISHED } else { PROGRESS }, task.id)).collect();
    board::send_events(conn, &events).await
}

/// Adds to every quest line `amount` says, and finishes chains that wait for nothing.
async fn advance_lines(conn: &Conn, player: &mut Player, amount: impl Fn(&QuestTask, &BoardTask) -> i32) -> Result<()> {
    let settings = &conn.world.settings.quests;
    let mut changed = Vec::new();
    for task in player.data.board_tasks.iter_mut().filter(|task| is_quest(task) && task.progress < task.target) {
        let Some(spec) = spec_of(settings, task) else { continue };
        let added = amount(spec, task);
        if added > 0 {
            task.progress = (task.progress + added).min(task.target);
            changed.push(task.clone());
        }
    }
    if changed.is_empty() {
        return Ok(());
    }
    conn.save(player).await?;
    send_changed(conn, &changed).await?;
    for task in &changed {
        conn.log(&format!("   -> 680 quest task {}/{}: {}/{}", task.category, task.task, task.progress, task.target));
    }
    settle(conn, player).await
}

/// A fish put in the keepnet "for tasks".
pub async fn fish_kept(conn: &Conn, player: &mut Player, fish: &CaughtFish, rod_kind: Option<i32>) -> Result<()> {
    let base = travel::current_base(&conn.world.settings, player);
    let location = player.location;
    advance_lines(conn, player, |spec, _| counts_for(spec, fish, base, location, rod_kind)).await
}

/// Things made at a station.
pub async fn item_made(conn: &Conn, player: &mut Player, template: i32, count: i32) -> Result<()> {
    advance_lines(conn, player, |spec, _| if spec.kind == TaskKind::Make && spec.item == template { count } else { 0 }).await
}

/// Biofuel poured into the generator.
pub async fn poured(conn: &Conn, player: &mut Player, count: i32) -> Result<()> {
    advance_lines(conn, player, |spec, _| if spec.kind == TaskKind::Pour { count } else { 0 }).await
}

/// "Получить" lines: done once the items are carried.
async fn check_held(conn: &Conn, player: &mut Player) -> Result<()> {
    let carried: Vec<(i32, i32)> = player
        .data
        .board_tasks
        .iter()
        .filter(|task| is_quest(task) && task.kind == ITEM_HELD)
        .map(|task| (task.species, inventory::pieces_carried(&player.data, task.species)))
        .collect();
    advance_lines(conn, player, |spec, task| {
        if spec.kind != TaskKind::Have {
            return 0;
        }
        let held = carried.iter().find(|(item, _)| *item == spec.item).map_or(0, |(_, n)| *n);
        (held.min(task.target) - task.progress).max(0)
    })
    .await
}

fn lines_of<'a>(character: &'a CharacterData, chain: &'a QuestChain, step: &'a QuestStep) -> impl Iterator<Item = &'a BoardTask> + 'a {
    character
        .board_tasks
        .iter()
        .filter(move |task| step.tasks.iter().any(|spec| category_of(chain, spec) == task.category && spec.task == task.task))
}

fn tasks_done(character: &CharacterData, chain: &QuestChain, step: &QuestStep) -> bool {
    step.tasks.is_empty() || (lines_of(character, chain, step).count() == step.tasks.len() && lines_of(character, chain, step).all(|task| task.progress >= task.target))
}

/// Whether the step may begin: the chain it waits for is finished ("name"),
/// or has so many steps rewarded ("name:N").
fn may_begin(settings: &QuestSettings, character: &CharacterData, step: &QuestStep) -> bool {
    step.requires.as_ref().is_none_or(|wanted| match wanted.split_once(':') {
        Some((name, steps)) => settings
            .chains
            .iter()
            .find(|chain| chain.name == name)
            .is_some_and(|chain| step_of(character, chain) >= steps.parse::<usize>().unwrap_or(usize::MAX)),
        None => finished(settings, character, wanted),
    })
}

/// Puts the step's lines in the list and hands over what the step is given
/// with. Check `given` fits first: this one cannot be put off to the next page
/// the way a reward can, because the step is unplayable without it.
async fn take(conn: &Conn, player: &mut Player, chain_index: usize) -> Result<()> {
    let world = conn.world.clone();
    let settings = &world.settings.quests;
    let chain = &settings.chains[chain_index];
    let step = &chain.steps[step_of(&player.data, chain)];
    player.data.quest_values.insert(taken_key(chain), 1);
    let mut added = Vec::new();
    for spec in &step.tasks {
        let line = record(chain, spec, conn.world.store.next_id().await?);
        player.data.board_tasks.retain(|task| !(task.category == line.category && task.task == line.task));
        player.data.board_tasks.push(line.clone());
        added.push(line);
    }
    conn.save(player).await?;
    if !added.is_empty() {
        board::send_tasks(conn, msg::TASK_UPDATES, &added.iter().collect::<Vec<_>>()).await?;
        board::send_events(conn, &added.iter().map(|task| (TAKEN, task.id)).collect::<Vec<_>>()).await?;
    }
    conn.log(&format!("   -> 680 quest {} step {}: {} task(s)", chain.name, step_of(&player.data, chain), added.len()));
    let said = give(conn, player, &step.given).await?;
    if !said.is_empty() {
        conn.save(player).await?;
        chat::system(conn, &format!("Получено: {}.", said.join(", "))).await?;
        conn.log(&format!("   quest {} step given: {}", chain.name, said.join(", ")));
    }
    Ok(())
}

/// Whether the reward's items fit.
pub(super) fn reward_fits(conn: &Conn, player: &Player, reward: &QuestReward) -> bool {
    let world = &conn.world;
    reward.items.iter().all(|[item, count]| {
        world.catalog.get(*item).is_some_and(|item| inventory::plan_pieces_of(&world.settings.bags, &player.data, item, (*count).max(1), 0).is_ok())
    })
}

fn is_report(chain: &QuestChain, step: &QuestStep, task: &BoardTask) -> bool {
    step.report > 0 && task.category == chain.category && task.task == step.report
}

fn has_report(character: &CharacterData, chain: &QuestChain, step: &QuestStep) -> bool {
    character.board_tasks.iter().any(|task| is_report(chain, step, task))
}

/// The tasks are done: «Поговорить с ...» joins the list.
async fn add_report(conn: &Conn, player: &mut Player, chain_index: usize) -> Result<()> {
    let settings = &conn.world.settings.quests;
    let chain = &settings.chains[chain_index];
    let step = &chain.steps[step_of(&player.data, chain)];
    let line = BoardTask {
        id: conn.world.store.next_id().await?,
        category: chain.category,
        task: step.report,
        kind: FISH,
        target: 1,
        ..Default::default()
    };
    player.data.board_tasks.push(line.clone());
    conn.save(player).await?;
    board::send_tasks(conn, msg::TASK_UPDATES, &[&line]).await?;
    board::send_events(conn, &[(TAKEN, line.id)]).await?;
    conn.log(&format!("   -> 680 quest {}: report line {}/{}", chain.name, chain.category, step.report));
    Ok(())
}

/// Puts back the lines of a taken step that are missing from the list. A step
/// is done only when every one of its lines is there and full, so a step short
/// of one waits for ever. Before 0.12.7 the pages took quest lines off the list
/// one at a time (ticket #12), which left characters standing in front of an
/// NPC with nothing to finish.
async fn restore_lines(conn: &Conn, player: &mut Player, chain_index: usize) -> Result<bool> {
    let world = conn.world.clone();
    let chain = &world.settings.quests.chains[chain_index];
    let Some(step) = chain.steps.get(step_of(&player.data, chain)) else {
        return Ok(false);
    };
    let mut added = Vec::new();
    for spec in &step.tasks {
        let there = player
            .data
            .board_tasks
            .iter()
            .any(|task| task.category == category_of(chain, spec) && task.task == spec.task);
        if !there {
            let line = record(chain, spec, conn.world.store.next_id().await?);
            player.data.board_tasks.push(line.clone());
            added.push(line);
        }
    }
    if added.is_empty() {
        return Ok(false);
    }
    conn.save(player).await?;
    board::send_tasks(conn, msg::TASK_UPDATES, &added.iter().collect::<Vec<_>>()).await?;
    board::send_events(conn, &added.iter().map(|task| (TAKEN, task.id)).collect::<Vec<_>>()).await?;
    conn.log(&format!("   quest {}: {} line(s) of the taken step were missing, put back", chain.name, added.len()));
    Ok(true)
}

/// Gives the reward, drops the step's lines and moves on.
async fn reward(conn: &Conn, player: &mut Player, chain_index: usize) -> Result<()> {
    let world = conn.world.clone();
    let chain = &world.settings.quests.chains[chain_index];
    let index = step_of(&player.data, chain);
    let step = &chain.steps[index];
    let mut gone: Vec<i64> = lines_of(&player.data, chain, step).map(|task| task.id).collect();
    gone.extend(player.data.board_tasks.iter().filter(|task| is_report(chain, step, task)).map(|task| task.id));
    player.data.board_tasks.retain(|task| !gone.contains(&task.id));
    board::send_events(conn, &gone.iter().map(|id| (REMOVE, *id)).collect::<Vec<_>>()).await?;
    player.data.quest_values.insert(step_key(chain), index as i32 + 1);
    player.data.quest_values.insert(taken_key(chain), 0);
    conn.save(player).await?;

    let said = give(conn, player, &step.reward).await?;
    if !said.is_empty() {
        chat::system(conn, &format!("Задание выполнено: {}.", said.join(", "))).await?;
    }
    conn.log(&format!("   quest {} step {} rewarded: {}", chain.name, index, said.join(", ")));
    Ok(())
}

/// Gives a reward and says what it was, piece by piece.
pub(super) async fn give(conn: &Conn, player: &mut Player, reward: &QuestReward) -> Result<Vec<String>> {
    let world = conn.world.clone();
    for flag in &reward.flags {
        player.data.quest_values.insert(flag.clone(), 1);
    }
    let mut said = Vec::new();
    for [template, count] in &reward.items {
        let Some(item) = world.catalog.get(*template) else { continue };
        match inventory::give(conn, player, item, (*count).max(1)).await? {
            Ok(changed) => {
                inventory::send_updates(conn, player.data.id, &changed).await?;
                said.push(if *count > 1 { format!("{} x{count}", item.name) } else { item.name.clone() });
            }
            Err(error) => conn.log(&format!("   quest reward {template}: {}", error.status())),
        }
    }
    for recipe in &reward.recipes {
        crafting::add_uses(&mut player.data.known_recipes, *recipe, -1);
    }
    if !reward.recipes.is_empty() {
        said.push(format!("рецептов: {}", reward.recipes.len()));
    }
    for [faction, points] in &reward.reputation {
        reputation::add(conn, player, *faction as i32, *points).await?;
        said.push(format!("{points} репутации"));
    }
    if reward.money > 0 {
        player.data.money += reward.money;
        character::send_money(conn, player, reward.money).await?;
    }
    if reward.premium > 0 {
        player.data.premium += reward.premium;
        character::send_money(conn, player, 0).await?;
        said.push(format!("{} эргов", reward.premium));
    }
    if reward.experience > 0 {
        character::award_experience(conn, player, reward.experience, 1.0).await?;
        said.push(format!("{} опыта", reward.experience));
    }
    titles::grant(conn, player, reward.title).await?;
    conn.save(player).await?;
    Ok(said)
}

/// Takes the steps that need no word and rewards the ones done without a
/// page, in every chain, until nothing moves.
async fn settle(conn: &Conn, player: &mut Player) -> Result<()> {
    let world = conn.world.clone();
    let settings = &world.settings.quests;

    // A step rewarded before its reward carried a flag left that flag unset,
    // and the step never comes again: the character has it behind them with
    // nothing to show for it (the tackle profile Кардан opens, ticket #13).
    // A flag is only ever set to 1, so setting one again gives nothing twice.
    let mut set = Vec::new();
    for chain in &settings.chains {
        for step in chain.steps.iter().take(step_of(&player.data, chain)) {
            for flag in &step.reward.flags {
                if value(&player.data, flag) == 0 {
                    player.data.quest_values.insert(flag.clone(), 1);
                    set.push(flag.clone());
                }
            }
        }
    }
    if !set.is_empty() {
        conn.save(player).await?;
        conn.log(&format!("   quest flags of steps already rewarded were missing, set now: {}", set.join(" ")));
    }

    loop {
        let mut moved = false;
        for (index, chain) in settings.chains.iter().enumerate() {
            let Some(step) = chain.steps.get(step_of(&player.data, chain)) else { continue };
            if !may_begin(settings, &player.data, step) {
                continue;
            }
            let taken = value(&player.data, &taken_key(chain)) > 0;
            // A character who took the step before `given` existed holds the
            // task and nothing to do it with, and the offer that hands the
            // recipes over will not come again. Recipes are kept for good, so
            // handing a missing one over now cannot give anything twice; the
            // things are left alone, since those could be.
            if taken {
                let missing: Vec<i32> = step
                    .given
                    .recipes
                    .iter()
                    .copied()
                    .filter(|recipe| !player.data.known_recipes.contains_key(recipe))
                    .collect();
                if !missing.is_empty() {
                    for recipe in &missing {
                        crafting::add_uses(&mut player.data.known_recipes, *recipe, -1);
                    }
                    conn.save(player).await?;
                    conn.log(&format!("   quest {}: the step was taken without recipes {missing:?}, given now", chain.name));
                }
                if restore_lines(conn, player, index).await? {
                    moved = true;
                }
            }
            if !taken && step.offer.is_none() {
                if !reward_fits(conn, player, &step.given) {
                    conn.log(&format!("   quest {}: no room for what the step is given with", chain.name));
                    continue;
                }
                take(conn, player, index).await?;
                moved = true;
            } else if taken && step.done.is_none() && tasks_done(&player.data, chain, step) {
                reward(conn, player, index).await?;
                moved = true;
            } else if taken && step.done.is_some() && tasks_done(&player.data, chain, step) && step.report > 0 && !has_report(&player.data, chain, step) {
                add_report(conn, player, index).await?;
                moved = true;
            }
        }
        if !moved {
            return send_icons(conn, player).await;
        }
    }
}

/// The chain a line in the list belongs to: the one whose step asks for it, or
/// whose step adds it as the «Поговорить с ...» line.
fn chain_of<'a>(settings: &'a QuestSettings, task: &BoardTask) -> Option<(usize, &'a QuestChain)> {
    settings.chains.iter().enumerate().find(|(_, chain)| {
        chain.steps.iter().any(|step| {
            step.tasks.iter().any(|spec| category_of(chain, spec) == task.category && spec.task == task.task) || is_report(chain, step, task)
        })
    })
}

/// The name of the chain a line belongs to, for the pages' list of tasks.
pub fn chain_named(settings: &QuestSettings, task: &BoardTask) -> Option<String> {
    chain_of(settings, task).map(|(_, chain)| chain.name.clone())
}

/// Counts a quest line as done from outside the game (the pages' «Засчитать»).
/// A board line carries its own reward and the board closes it; these belong to
/// a chain, so the chain has to close them — closing one the board's way left
/// the chain where it was and the NPC still asking for the task (ticket #12).
/// The «Поговорить с ...» line stands for the talk itself, so finishing it pays
/// the step the way answering the NPC would.
///
/// `None` when the line is not a quest's, and the board takes it from there.
pub(super) async fn finish_line(conn: &Conn, player: &mut Player, id: i64) -> Result<Option<Result<String, String>>> {
    let world = conn.world.clone();
    let settings = &world.settings.quests;
    let Some(task) = player.data.board_tasks.iter().find(|task| task.id == id && is_quest(task)).cloned() else {
        return Ok(None);
    };
    let Some((index, chain)) = chain_of(settings, &task) else {
        return Ok(None);
    };
    let step = chain.steps.get(step_of(&player.data, chain));
    let report = step.filter(|step| is_report(chain, step, &task));

    if let Some(line) = player.data.board_tasks.iter_mut().find(|line| line.id == id) {
        line.progress = line.target.max(1);
        let full = line.clone();
        conn.save(player).await?;
        send_changed(conn, &[full]).await?;
    }
    if let Some(step) = report {
        if !reward_fits(conn, player, &step.reward) {
            return Ok(Some(Err(format!("награда за шаг цепочки «{}» не помещается в рюкзак", chain.name))));
        }
        reward(conn, player, index).await?;
    }
    settle(conn, player).await?;
    conn.log(&format!("   quest {} line {id} counted from the pages", chain.name));
    Ok(Some(Ok(format!("задание {id} цепочки «{}» засчитано", chain.name))))
}

/// Takes a quest step back from outside the game (the pages' «Снять»). The
/// whole step goes, not the one line: a step waits for all of its lines, so
/// dropping one of them would leave it unfinishable. The chain forgets the step
/// was taken, and offers it again.
///
/// `None` when the line is not a quest's.
pub(super) async fn drop_line(conn: &Conn, player: &mut Player, id: i64) -> Result<Option<String>> {
    let world = conn.world.clone();
    let settings = &world.settings.quests;
    let Some(task) = player.data.board_tasks.iter().find(|task| task.id == id && is_quest(task)).cloned() else {
        return Ok(None);
    };
    let Some((_, chain)) = chain_of(settings, &task) else {
        return Ok(None);
    };
    let Some(step) = chain.steps.get(step_of(&player.data, chain)) else {
        return Ok(None);
    };
    let mut gone: Vec<i64> = lines_of(&player.data, chain, step).map(|line| line.id).collect();
    gone.extend(player.data.board_tasks.iter().filter(|line| is_report(chain, step, line)).map(|line| line.id));
    if !gone.contains(&id) {
        gone.push(id);
    }
    player.data.board_tasks.retain(|line| !gone.contains(&line.id));
    player.data.quest_values.insert(taken_key(chain), 0);
    conn.save(player).await?;
    board::send_events(conn, &gone.iter().map(|id| (REMOVE, *id)).collect::<Vec<_>>()).await?;
    settle(conn, player).await?;
    conn.log(&format!("   quest {} step taken back from the pages", chain.name));
    Ok(Some(format!("шаг цепочки «{}» снят, она предложит его заново", chain.name)))
}

/// Whether the chain's NPC has something new to say: a step to offer, or a
/// page with no tasks before it. Done tasks with a report line show the
/// client's check mark instead; done tasks without one light the «!» too.
fn has_news(settings: &QuestSettings, character: &CharacterData, chain: &QuestChain) -> bool {
    let Some(step) = chain.steps.get(step_of(character, chain)) else {
        return false;
    };
    if !may_begin(settings, character, step) {
        return false;
    }
    let taken = value(character, &taken_key(chain)) > 0;
    let ready = taken && step.done.is_some() && tasks_done(character, chain, step);
    (!taken && step.offer.is_some()) || (ready && (step.tasks.is_empty() || step.report == 0))
}

/// On entering the game: steps due and report lines for tasks done before
/// these existed, then the icons.
pub async fn refresh(conn: &Conn, player: &mut Player) -> Result<()> {
    player.icons.clear();
    settle(conn, player).await
}

/// The value of each icon key: the one that lights the NPC's «!», or another.
fn icon_values(settings: &QuestSettings, character: &CharacterData) -> BTreeMap<String, i64> {
    settings
        .icons
        .iter()
        .map(|(key, rule)| {
            if rule.stored {
                return (key.clone(), i64::from(value(character, key)));
            }
            let lit = settings.chains.iter().find(|chain| chain.name == rule.chain).is_some_and(|chain| has_news(settings, character, chain));
            (key.clone(), if lit { rule.show } else { rule.show + 1 })
        })
        .collect()
}

/// Case 15 with the icon keys that changed. The client draws the icons over
/// the NPCs itself, once a second (`NPC.ALFPGAOOBBB`): «!» when the key has the
/// NPC's value (a missing key reads 0), a check mark while one of its tasks is
/// in the list unfinished, «?» while the character holds what it takes.
pub async fn send_icons(conn: &Conn, player: &mut Player) -> Result<()> {
    let values = icon_values(&conn.world.settings.quests, &player.data);
    let mut w = AfcWriter::new();
    let mut changed = Vec::new();
    for (key, value) in &values {
        if player.icons.get(key) != Some(value) {
            w.string(key).int64(*value);
            changed.push(format!("{key}={value}"));
        }
    }
    if changed.is_empty() {
        return Ok(());
    }
    player.icons = values;
    conn.send(msg::USER_PARAMS, w.finish()).await?;
    conn.log(&format!("   -> 15 NPC icons {}", changed.join(" ")));
    Ok(())
}

/// What the client shows for a page or answer its dialog file leaves empty.
const EMPTY_TEXT: &str = "- none -";

/// Shows page `node`, or the chain's own text for it.
async fn say(conn: &Conn, chain: &QuestChain, node: i32) -> Result<()> {
    text(conn, chain.dialog, node).await?;
    if let Some(own) = chain.texts.get(&format!("n{node}")) {
        replace(conn, EMPTY_TEXT, own).await?;
    }
    Ok(())
}

/// Adds answer `answer`, or the chain's own text for it. Each own text goes in
/// before the next empty line arrives, so one replacement hits one line.
async fn reply(conn: &Conn, chain: &QuestChain, node: i32, answer: i32, param: i64) -> Result<()> {
    option(conn, chain.dialog, node, answer, param).await?;
    if let Some(own) = chain.texts.get(&format!("a{answer}")) {
        replace(conn, EMPTY_TEXT, own).await?;
    }
    Ok(())
}

async fn page(conn: &Conn, player: &mut Player, chain: &QuestChain, page: QuestPage) -> Result<()> {
    say(conn, chain, page.node).await?;
    if page.answer > 0 {
        reply(conn, chain, page.node, page.answer, 0).await?;
    }
    if page.decline > 0 {
        reply(conn, chain, page.node, page.decline, 0).await?;
    }
    open(conn, player, chain.dialog).await
}

/// Fish with the trait in the keepnets.
fn delivered(character: &CharacterData, trait_id: i32) -> Vec<i64> {
    character.fish.iter().filter(|fish| keepnet::in_keepnet(fish) && fish.traits.contains(&trait_id)).map(|fish| fish.id).collect()
}

/// What the chain's NPC says now.
async fn show_chain(conn: &Conn, player: &mut Player, chain_index: usize) -> Result<()> {
    let world = conn.world.clone();
    let settings = &world.settings.quests;
    let chain = &settings.chains[chain_index];
    let file = chain.dialog;
    let Some(step) = chain.steps.get(step_of(&player.data, chain)).filter(|step| may_begin(settings, &player.data, step)) else {
        return page(conn, player, chain, chain.idle).await;
    };
    let taken = value(&player.data, &taken_key(chain)) > 0;
    if !taken {
        return match step.offer {
            Some(offer) => page(conn, player, chain, offer).await,
            None => page(conn, player, chain, chain.idle).await,
        };
    }
    if !tasks_done(&player.data, chain, step) {
        return page(conn, player, chain, step.waiting.unwrap_or(chain.idle)).await;
    }
    let Some(done) = step.done else {
        return page(conn, player, chain, chain.idle).await;
    };
    if step.deliver_trait > 0 {
        say(conn, chain, done.node).await?;
        for fish in delivered(&player.data, step.deliver_trait) {
            reply(conn, chain, done.node, done.answer, fish).await?;
        }
        if done.decline > 0 {
            reply(conn, chain, done.node, done.decline, 0).await?;
        }
        return open(conn, player, file).await;
    }
    page(conn, player, chain, done).await
}

async fn show_menu(conn: &Conn, player: &mut Player, chain_index: usize) -> Result<()> {
    let chain = &conn.world.settings.quests.chains[chain_index];
    let Some(menu) = chain.menu.as_ref() else {
        return show_chain(conn, player, chain_index).await;
    };
    say(conn, chain, menu.node).await?;
    reply(conn, chain, menu.node, menu.quests, 0).await?;
    if let Some(tokens) = &menu.tokens {
        reply(conn, chain, menu.node, tokens.answer, 0).await?;
    }
    reply(conn, chain, menu.node, menu.leave, 0).await?;
    open(conn, player, chain.dialog).await
}

async fn show_tokens(conn: &Conn, player: &mut Player, chain_index: usize) -> Result<()> {
    let chain = &conn.world.settings.quests.chains[chain_index];
    let (Some(menu), file) = (chain.menu.as_ref(), chain.dialog) else { return Ok(()) };
    let Some(tokens) = &menu.tokens else { return Ok(()) };
    let carried = inventory::pieces_carried(&player.data, tokens.item);
    text(conn, file, tokens.node).await?;
    replace(conn, COUNT_MARK, &carried.to_string()).await?;
    if carried > 0 {
        option(conn, file, tokens.node, tokens.one, 0).await?;
        option(conn, file, tokens.node, tokens.all, 0).await?;
        replace(conn, COST_MARK, &(i64::from(carried) * tokens.points).to_string()).await?;
    }
    option(conn, file, tokens.node, menu.leave, 0).await?;
    open(conn, player, file).await
}

fn chain_for(settings: &QuestSettings, file: i32) -> Option<usize> {
    settings.chains.iter().position(|chain| chain.dialog == file)
}

/// Client 60 for an NPC with a quest dialog. `None` leaves it to the others.
pub async fn talk(session: &mut Session, message: &AfcMessage) -> Result<Option<Outcome>> {
    let npc = message.reader().int64()?;
    let player = active(&mut session.player)?;
    let conn = &session.conn;
    let world = conn.world.clone();
    let settings = &world.settings.quests;
    let base = travel::current_base(&world.settings, player);
    if let Some(boat) = settings.boat.as_ref().filter(|boat| boat.base == base && i64::from(boat.npc) == npc) {
        text(conn, boat.dialog, 1).await?;
        option(conn, boat.dialog, 1, 2, 0).await?;
        option(conn, boat.dialog, 1, 5, 0).await?;
        open(conn, player, boat.dialog).await?;
        return Ok(Some(Outcome::Answered));
    }
    let Some(file) = settings.npcs.iter().find(|one| one.base == base && i64::from(one.npc) == npc).map(|one| one.dialog) else {
        return Ok(None);
    };
    // Talking is itself the task of "Поговорить с ...".
    advance_lines(conn, player, |spec, _| i32::from(spec.kind == TaskKind::Talk && spec.dialog == file)).await?;
    check_held(conn, player).await?;
    settle(conn, player).await?;
    match chain_for(settings, file) {
        Some(index) => show_menu(conn, player, index).await?,
        None => conn.log(&format!("   NPC {npc} at base {base}: dialog {file} has no chain")),
    }
    conn.log(&format!("   -> 70/72/74 NPC {npc} at base {base}, dialog {file}"));
    Ok(Some(Outcome::Answered))
}

/// Whether the open dialog is a quest NPC's or the boat's.
pub fn is_open(session: &Session) -> bool {
    let settings = &session.conn.world.settings.quests;
    let Some(file) = session.player.as_ref().and_then(|player| player.dialog) else {
        return false;
    };
    settings.npcs.iter().any(|npc| npc.dialog == file) || settings.boat.as_ref().is_some_and(|boat| boat.dialog == file)
}

/// Client 65 in a quest dialog.
pub async fn answer(session: &mut Session, message: &AfcMessage) -> Result<Outcome> {
    let mut r = message.reader();
    let answer = r.int32()?;
    let param = r.int64()?;
    let player = active(&mut session.player)?;
    let conn = &session.conn;
    let world = conn.world.clone();
    let settings = &world.settings.quests;
    let Some(file) = player.dialog else {
        return Ok(Outcome::Unanswered);
    };
    if settings.boat.as_ref().is_some_and(|boat| boat.dialog == file) {
        boat_answer(conn, player, answer).await?;
        return Ok(Outcome::Answered);
    }
    let Some(index) = chain_for(settings, file) else {
        close(conn, player, file).await?;
        return Ok(Outcome::Answered);
    };
    let chain = &settings.chains[index];
    if let Some(menu) = &chain.menu {
        if answer == menu.quests {
            show_chain(conn, player, index).await?;
            return Ok(Outcome::Answered);
        }
        if let Some(tokens) = menu.tokens.as_ref().filter(|tokens| [tokens.answer, tokens.one, tokens.all].contains(&answer)) {
            if answer != tokens.answer {
                let carried = inventory::pieces_carried(&player.data, tokens.item);
                let amount = if answer == tokens.one { carried.min(1) } else { carried };
                if let Some((smaller, gone)) = (amount > 0).then(|| inventory::take_carried(&mut player.data, tokens.item, amount)).flatten() {
                    for id in gone {
                        inventory::send_removed(conn, id).await?;
                    }
                    inventory::send_updates(conn, player.data.id, &smaller).await?;
                    conn.save(player).await?;
                    reputation::add(conn, player, tokens.faction, tokens.points * i64::from(amount)).await?;
                    conn.log(&format!("   quest NPC took {amount} tokens"));
                }
            }
            show_tokens(conn, player, index).await?;
            return Ok(Outcome::Answered);
        }
    }

    let step_index = step_of(&player.data, chain);
    let step = chain.steps.get(step_index).filter(|step| may_begin(settings, &player.data, step));
    let taken = value(&player.data, &taken_key(chain)) > 0;
    match step {
        Some(step) if !taken && step.offer.is_some_and(|offer| offer.answer == answer) => {
            if !reward_fits(conn, player, &step.given) {
                match chain.full {
                    Some(full) => page(conn, player, chain, full).await?,
                    None => {
                        chat::system(conn, "В рюкзаке нет места для того, что даёт задание.").await?;
                        close(conn, player, file).await?;
                    }
                }
                return Ok(Outcome::Answered);
            }
            take(conn, player, index).await?;
            if step.tasks.is_empty() {
                show_chain(conn, player, index).await?;
            } else {
                close(conn, player, file).await?;
            }
        }
        Some(step) if taken && step.done.is_some_and(|done| done.answer == answer) && tasks_done(&player.data, chain, step) => {
            if step.deliver_trait > 0 {
                let Some(fish) = player.data.fish.iter().find(|fish| fish.id == param && fish.traits.contains(&step.deliver_trait)).map(|fish| fish.id) else {
                    close(conn, player, file).await?;
                    return Ok(Outcome::Answered);
                };
                player.data.fish.retain(|kept| kept.id != fish);
                let mut w = AfcWriter::new();
                w.int64(fish);
                conn.send(msg::FISH_REMOVE, w.finish()).await?;
            }
            if !reward_fits(conn, player, &step.reward) {
                match chain.full {
                    Some(full) => page(conn, player, chain, full).await?,
                    None => {
                        chat::system(conn, "Награда не помещается в рюкзак.").await?;
                        close(conn, player, file).await?;
                    }
                }
                return Ok(Outcome::Answered);
            }
            reward(conn, player, index).await?;
            settle(conn, player).await?;
            // The next step's question or reward page comes at once; a step
            // already under way leaves the window closed.
            let next = chain.steps.get(step_of(&player.data, chain)).filter(|step| may_begin(settings, &player.data, step));
            let talks_on = next.is_some_and(|next| {
                let taken = value(&player.data, &taken_key(chain)) > 0;
                (!taken && next.offer.is_some()) || (taken && next.done.is_some() && tasks_done(&player.data, chain, next))
            });
            if talks_on {
                show_chain(conn, player, index).await?;
            } else {
                close(conn, player, file).await?;
            }
        }
        _ => close(conn, player, file).await?,
    }
    Ok(Outcome::Answered)
}

/// Whether the map may not take the character to this location (the boat's).
pub fn closed_on_map(settings: &QuestSettings, base: i32, location: i32) -> bool {
    settings.boat.as_ref().is_some_and(|boat| boat.base == base && boat.location == location)
}

async fn boat_state(conn: &Conn, player: &mut Player) -> Result<()> {
    let Some(boat) = conn.world.settings.quests.boat.as_ref() else { return Ok(()) };
    let file = boat.dialog;
    text(conn, file, 2).await?;
    replace(conn, BOAT_FUEL_MARK, &value(&player.data, BOAT_FUEL).to_string()).await?;
    replace(conn, BOAT_BIOFUEL_MARK, &inventory::pieces_carried(&player.data, boat.fuel_item).to_string()).await?;
    replace(conn, BOAT_TOKENS_MARK, &inventory::pieces_carried(&player.data, boat.token).to_string()).await?;
    for answer in [3, 4, 5] {
        option(conn, file, 2, answer, 0).await?;
    }
    open(conn, player, file).await
}

/// 11.lng: 1 go (shows the state), 2 state, 3 fuel up, 4 go for a token, 5 leave.
async fn boat_answer(conn: &Conn, player: &mut Player, answer: i32) -> Result<()> {
    let world = conn.world.clone();
    let Some(boat) = world.settings.quests.boat.as_ref() else { return Ok(()) };
    let fuel = value(&player.data, BOAT_FUEL);
    let pay = |player: &mut Player, item: i32| inventory::take_carried(&mut player.data, item, 1);
    match answer {
        1 | 2 => boat_state(conn, player).await,
        3 => {
            if fuel + boat.fuel_percent <= 100
                && let Some((smaller, gone)) = pay(player, boat.fuel_item)
            {
                for id in gone {
                    inventory::send_removed(conn, id).await?;
                }
                inventory::send_updates(conn, player.data.id, &smaller).await?;
                player.data.quest_values.insert(BOAT_FUEL.into(), fuel + boat.fuel_percent);
                conn.save(player).await?;
            }
            boat_state(conn, player).await
        }
        4 => {
            if fuel < boat.trip_percent {
                chat::system(conn, "Катер не заправлен.").await?;
                return boat_state(conn, player).await;
            }
            let Some((smaller, gone)) = pay(player, boat.token) else {
                chat::system(conn, "Нужен жетон кладовщика.").await?;
                return boat_state(conn, player).await;
            };
            for id in gone {
                inventory::send_removed(conn, id).await?;
            }
            inventory::send_updates(conn, player.data.id, &smaller).await?;
            player.data.quest_values.insert(BOAT_FUEL.into(), fuel - boat.trip_percent);
            conn.save(player).await?;
            close(conn, player, boat.dialog).await?;
            conn.log(&format!("   boat trip at {}", Utc::now().timestamp()));
            travel::teleport(conn, player, boat.base, boat.location).await
        }
        _ => close(conn, player, boat.dialog).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::FishTable;
    use crate::game::probe::Probe;

    /// A chain of one step with `tasks` lines and no pages at all: it is taken
    /// as soon as the character enters and paid as soon as the lines are full.
    async fn with_chain(tasks: Vec<QuestTask>, report: i32) -> Probe {
        let chain = QuestChain {
            name: "проба".into(),
            dialog: 1,
            category: 7,
            steps: vec![QuestStep {
                tasks,
                report,
                done: (report > 0).then_some(crate::config::QuestPage { node: 1, answer: 1, decline: 0 }),
                reward: QuestReward { experience: 500, ..Default::default() },
                ..Default::default()
            }],
            ..Default::default()
        };
        let mut game = Probe::tuned(Vec::new(), FishTable::for_tests(Vec::new(), 0), |settings| {
            settings.quests.chains = vec![chain];
        })
        .await;
        game.enter(CharacterData { level: 10, ..Default::default() }).await;
        game.sent();
        game
    }

    /// The pages' «Засчитать» on a quest line (ticket #12). The line sits in
    /// the same list as the board's, and closing it the board's way paid its
    /// own empty reward and left the chain where it was, so the NPC went on
    /// asking for the task. The chain has to close it.
    #[tokio::test]
    async fn counting_a_quest_line_from_the_pages_pays_the_step() {
        let mut game = with_chain(vec![QuestTask { task: 1, species: 95, count: 3, ..Default::default() }], 0).await;
        let player = game.session.player.as_mut().expect("in the game");
        let line = player.data.board_tasks.first().expect("the step's line").clone();
        assert_eq!((line.category, line.progress, line.target), (7, 0, 3));

        let conn = &game.session.conn;
        let told = finish_line(conn, player, line.id).await.unwrap();
        assert!(told.expect("a quest line, not the board's").is_ok());

        let player = game.session.player.as_ref().expect("in the game");
        assert!(player.data.board_tasks.is_empty(), "the line goes with the reward");
        assert_eq!(value(&player.data, "quest_проба"), 1, "the step is rewarded");
        assert_eq!(player.data.experience, 500);
    }

    /// A step that ends in «Поговорить с ...» is paid by the talk, so counting
    /// that line stands for the talk itself.
    #[tokio::test]
    async fn counting_the_report_line_pays_the_step_as_the_talk_would() {
        let mut game = with_chain(vec![QuestTask { task: 1, species: 95, count: 1, ..Default::default() }], 9).await;
        let player = game.session.player.as_mut().expect("in the game");
        let line = player.data.board_tasks.first().expect("the step's line").clone();
        let conn = &game.session.conn;
        finish_line(conn, player, line.id).await.unwrap().expect("a quest line").expect("counted");

        let player = game.session.player.as_mut().expect("in the game");
        let report = player.data.board_tasks.iter().find(|task| task.task == 9).expect("the report line").clone();
        assert_eq!(value(&player.data, "quest_проба"), 0, "the step waits for the talk");
        let conn = &game.session.conn;
        finish_line(conn, player, report.id).await.unwrap().expect("a quest line").expect("counted");

        let player = game.session.player.as_ref().expect("in the game");
        assert!(player.data.board_tasks.is_empty());
        assert_eq!(value(&player.data, "quest_проба"), 1);
        assert_eq!(player.data.experience, 500);
    }

    /// «Снять» takes the whole step back: it waits for all of its lines, so one
    /// line short would leave it unfinishable. This step has no offer page, so
    /// the chain hands it straight out again, with new lines.
    #[tokio::test]
    async fn dropping_a_quest_line_takes_the_step_back() {
        let tasks = vec![
            QuestTask { task: 1, species: 95, count: 1, ..Default::default() },
            QuestTask { task: 2, species: 37, count: 1, ..Default::default() },
        ];
        let mut game = with_chain(tasks, 0).await;
        let player = game.session.player.as_mut().expect("in the game");
        let before: Vec<i64> = player.data.board_tasks.iter().map(|task| task.id).collect();
        assert_eq!(before.len(), 2);

        let conn = &game.session.conn;
        drop_line(conn, player, before[0]).await.unwrap().expect("a quest line");

        let player = game.session.player.as_ref().expect("in the game");
        let after: Vec<i64> = player.data.board_tasks.iter().map(|task| task.id).collect();
        assert_eq!(after.len(), 2, "the step is handed out again, whole");
        assert!(after.iter().all(|id| !before.contains(id)), "with new lines");
        assert_eq!(player.data.experience, 0, "and nothing is paid for it");
    }

    /// A step waits for all of its lines, so one missing left it unfinishable
    /// and the character in front of an NPC with nothing to do. The pages took
    /// lines off one at a time before 0.12.7, so the missing ones come back.
    #[tokio::test]
    async fn a_taken_step_short_of_a_line_gets_it_back() {
        let tasks = vec![
            QuestTask { task: 1, species: 95, count: 1, ..Default::default() },
            QuestTask { task: 2, species: 37, count: 1, ..Default::default() },
        ];
        let mut game = with_chain(tasks, 0).await;
        let player = game.session.player.as_mut().expect("in the game");
        let gone = player.data.board_tasks.remove(0).id;

        let conn = &game.session.conn;
        settle(conn, player).await.unwrap();

        let player = game.session.player.as_ref().expect("in the game");
        assert_eq!(player.data.board_tasks.len(), 2, "the step is whole again");
        assert!(player.data.board_tasks.iter().all(|task| task.id != gone), "with a new line, not the old one");
        assert_eq!(value(&player.data, "quest_проба"), 0, "and it is not paid for");
    }

    fn fish(species: i32, grams: i32, size_class: i32, bait: i32) -> CaughtFish {
        CaughtFish { id: 1, species, grams, size_class, bait, list: 0, experience: 1, traits: Vec::new() }
    }

    #[test]
    fn a_fish_counts_where_and_how_the_task_says() {
        let on_bait = QuestTask { task: 0, count: 10, bait: 1018, location: 4, ..Default::default() };
        assert_eq!(counts_for(&on_bait, &fish(77, 300, 0, 1018), 1, 4, None), 1);
        assert_eq!(counts_for(&on_bait, &fish(77, 300, 0, 1018), 1, 3, None), 0);
        assert_eq!(counts_for(&on_bait, &fish(77, 300, 0, 1197), 1, 4, None), 0);
        let trophy = QuestTask { species: 95, trophy: true, rod_kind: 3, ..Default::default() };
        assert_eq!(counts_for(&trophy, &fish(95, 5000, TROPHY_CLASS, 1), 4, 42, Some(3)), 1);
        assert_eq!(counts_for(&trophy, &fish(95, 5000, TROPHY_CLASS, 1), 4, 42, Some(1)), 0);
        assert_eq!(counts_for(&trophy, &fish(95, 3000, 1, 1), 4, 42, Some(3)), 0);
        let weight = QuestTask { species: 37, weighed: true, ..Default::default() };
        assert_eq!(counts_for(&weight, &fish(37, 800, 0, 1), 6, 61, None), 800);
        let made = QuestTask { kind: TaskKind::Make, item: 1167, ..Default::default() };
        assert_eq!(counts_for(&made, &fish(37, 800, 0, 1), 6, 61, None), 0);
    }

    #[test]
    fn the_config_has_one_line_per_task_text() {
        let text = std::fs::read_to_string("config/quests.json").expect("config/quests.json");
        let settings: QuestSettings = json_comments_parse(&text);
        let mut seen = std::collections::HashSet::new();
        for chain in &settings.chains {
            for step in &chain.steps {
                for spec in &step.tasks {
                    assert!(seen.insert((category_of(chain, spec), spec.task)), "{} {}/{}", chain.name, category_of(chain, spec), spec.task);
                }
                if step.report > 0 {
                    assert!(seen.insert((chain.category, step.report)), "{} report {}", chain.name, step.report);
                }
                if let Some(wanted) = &step.requires {
                    let name = wanted.split(':').next().unwrap_or_default();
                    assert!(settings.chains.iter().any(|chain| chain.name == name), "{name}");
                }
            }
        }
    }

    /// Ticket #13: `act_prof_100` is not a lamp, it is how many tackle profiles
    /// are open beyond the first, and the server sent it as a lamp — 1 from the
    /// first login, whatever Кардан's quest said, and back to 0 whenever he had
    /// something to say. Now it is the character's own value: 0 until his quest
    /// pays, 1 after, and the «!» over him follows from the same number.
    #[test]
    fn the_tackle_profile_opens_with_kardans_quest_and_not_before() {
        let text = std::fs::read_to_string("config/quests.json").expect("config/quests.json");
        let settings: QuestSettings = json_comments_parse(&text);
        let kardan = settings.chains.iter().find(|chain| chain.name == "kardan").expect("Кардан");
        let last = kardan.steps.last().expect("a step");
        assert!(last.reward.flags.contains(&"act_prof_100".to_string()), "his last step opens the profile");

        let kinds = ["act_prof_100", "act_prof_101", "act_prof_102"];
        for kind in kinds {
            assert!(last.reward.flags.contains(&kind.to_string()), "{kind}: every rod gets the second profile");
        }

        let mut character = CharacterData::default();
        let values = icon_values(&settings, &character);
        assert!(kinds.iter().all(|kind| values[*kind] == 0), "one profile until the quest");
        for kind in kinds {
            character.quest_values.insert(kind.into(), 1);
        }
        let values = icon_values(&settings, &character);
        assert!(kinds.iter().all(|kind| values[*kind] == 1), "two once it is paid");
    }

    /// Whoever finished the quest before the flag existed has the step behind
    /// them and no profile; it comes at the first check of the chains.
    #[tokio::test]
    async fn a_step_rewarded_before_its_flag_existed_sets_it_at_login() {
        let text = std::fs::read_to_string("config/quests.json").expect("config/quests.json");
        let mut game = Probe::tuned(Vec::new(), FishTable::for_tests(Vec::new(), 0), move |settings| {
            settings.quests = json_comments_parse(&text);
        })
        .await;
        let mut done = CharacterData { level: 30, ..Default::default() };
        done.quest_values.insert("quest_kardan".into(), 2);
        game.enter(done).await;

        let player = game.session.player.as_ref().expect("in the game");
        for kind in ["act_prof_100", "act_prof_101", "act_prof_102"] {
            assert_eq!(value(&player.data, kind), 1, "{kind}: the profile Кардан paid for");
        }
    }

    #[test]
    fn the_icons_name_chains_that_exist() {
        let text = std::fs::read_to_string("config/quests.json").expect("config/quests.json");
        let settings: QuestSettings = json_comments_parse(&text);
        for (key, rule) in &settings.icons {
            assert!(rule.chain.is_empty() || settings.chains.iter().any(|chain| chain.name == rule.chain), "{key}: {}", rule.chain);
        }
    }

    #[test]
    fn an_npc_with_something_to_offer_lights_its_icon() {
        let text = std::fs::read_to_string("config/quests.json").expect("config/quests.json");
        let settings: QuestSettings = json_comments_parse(&text);
        let mut character = CharacterData::default();
        let fresh = icon_values(&settings, &character);
        assert_eq!(fresh["q1_vasil"], 1, "Василич offers his first step");
        assert_eq!(fresh["q6_doctor"], 1, "the doctor has nothing: anything but 0");
        let vasil = settings.chains.iter().find(|chain| chain.name == "vasil").unwrap();
        character.quest_values.insert(step_key(vasil), vasil.steps.len() as i32);
        assert_eq!(icon_values(&settings, &character)["q1_vasil"], 2, "nothing left");
    }

    /// Жека asked for a float to be made and handed out the recipe for it as
    /// the reward for making it, so the step could not be finished at all
    /// (ticket #1). Every `make` task is checked against what the character can
    /// have in hand by then: a recipe open to everyone, one an earlier step
    /// gave, or one a recipe item from an earlier step teaches. The recipes and
    /// the items are read out of the player's own copy of the game, which is
    /// not in the repository, so without it there is nothing to check.
    #[test]
    fn nothing_has_to_be_made_before_its_recipe_is_given() {
        let root = std::path::Path::new(".");
        if !root.join("data/items.json").is_file() || !root.join("data/recipes.json").is_file() {
            eprintln!("warning: data/items.json or data/recipes.json missing, so the quest chains went unchecked");
            return;
        }
        let data = crate::config::load(&root.join("config"), root).expect("the game data");
        for chain in &data.settings.quests.chains {
            let mut known: std::collections::HashSet<i32> =
                data.recipes.iter().filter(|recipe| recipe.default).map(|recipe| recipe.id).collect();
            for (index, step) in chain.steps.iter().enumerate() {
                for recipe in &step.given.recipes {
                    known.insert(*recipe);
                }
                for [template, _] in &step.given.items {
                    if let Some(item) = data.catalog.get(*template)
                        && let Some((recipe, _)) = crafting::taught_by(&item.xml)
                    {
                        known.insert(recipe);
                    }
                }
                for spec in step.tasks.iter().filter(|spec| spec.kind == TaskKind::Make) {
                    let made: Vec<i32> = data
                        .recipes
                        .iter()
                        .filter(|recipe| recipe.result[0] as i32 == spec.item)
                        .map(|recipe| recipe.id)
                        .collect();
                    assert!(!made.is_empty(), "{} step {index}: nothing makes item {}", chain.name, spec.item);
                    assert!(
                        made.iter().any(|recipe| known.contains(recipe)),
                        "{} step {index} asks to make item {}, whose recipes {made:?} no one has yet",
                        chain.name,
                        spec.item
                    );
                }
                for recipe in &step.reward.recipes {
                    known.insert(*recipe);
                }
                for [template, _] in &step.reward.items {
                    if let Some(item) = data.catalog.get(*template)
                        && let Some((recipe, _)) = crafting::taught_by(&item.xml)
                    {
                        known.insert(recipe);
                    }
                }
            }
        }
    }

    fn json_comments_parse(text: &str) -> QuestSettings {
        use std::io::Read;
        let mut clean = String::new();
        json_comments::StripComments::new(text.as_bytes()).read_to_string(&mut clean).expect("comments");
        serde_json::from_str(&clean).expect("quests.json")
    }
}
