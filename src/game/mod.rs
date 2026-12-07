//! Game rules, one file per system. Handlers run on the connection's own task
//! and own the character they change.

pub mod admin;
mod board;
mod cards;
mod chat;
mod character;
mod crafting;
pub mod death;
mod deeds;
mod dialog;
mod doctor;
mod effects;
pub mod advisor;
pub mod fishing;
mod fridge;
mod generator;
mod groundbait;
pub mod improve;
mod klevprop;
mod gathering;
pub mod inventory;
mod loot;
mod mail;
pub mod keepnet;
mod packages;
mod panels;
#[cfg(test)]
pub mod probe;
pub mod perks;
pub mod quests;
mod rating;
mod refining;
pub mod reputation;
mod scripts;
mod shop;
mod skills;
mod spas;
mod titles;
mod tournaments;
mod travel;
mod vip;
mod vitals;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::Instant;

use anyhow::{Context, Result, anyhow};
use tokio::sync::{Notify, mpsc};

use crate::afc::{self, AfcMessage, AfcWriter};
use crate::messages as msg;
use crate::photon;
use crate::storage::{CaughtFish, CharacterData};
use crate::world::{World, Worlds};

#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Answered,
    Unanswered,
}

/// The sending and logging half of a connection. It is a separate field of
/// [`Session`] so a handler can use it while it holds the player.
pub struct Conn {
    pub number: u64,
    frames: mpsc::Sender<Vec<u8>>,
    pub world: Arc<World>,
    worlds: Arc<Worlds>,
}

impl Conn {
    pub fn new(number: u64, frames: mpsc::Sender<Vec<u8>>, worlds: Arc<Worlds>) -> Self {
        Self { number, frames, world: worlds.current(), worlds }
    }

    /// Picks up a reloaded world. Called where a message begins and nowhere
    /// else, so one message reads one world from start to finish.
    pub fn refresh(&mut self) {
        self.world = self.worlds.current();
    }

    pub fn log(&self, text: &str) {
        self.world.log.line(&format!("[c{}] {text}", self.number));
    }

    pub async fn send_raw(&self, frame: Vec<u8>) -> Result<()> {
        self.frames.send(frame).await.context("the connection's writer has stopped")
    }

    pub async fn send(&self, id: i32, payload: Vec<u8>) -> Result<()> {
        self.send_raw(photon::event(0, &afc::outgoing_params(id, payload))).await
    }

    /// Many requests raise a modal black overlay and wait for the reply to lower
    /// it. Case 1310 lowers it and ignores a status it does not recognise.
    pub async fn clear_overlay(&self) -> Result<()> {
        let mut w = AfcWriter::new();
        w.string("none=0");
        self.send(msg::CLEAR_OVERLAY, w.finish()).await
    }

    pub async fn save(&self, player: &Player) -> Result<()> {
        self.world.store.save_character(&player.data).await
    }
}

/// A fish on the hook, waiting for the client to report it landed.
pub struct Bite {
    pub species: i32,
    pub grams: i32,
    pub size_class: i32,
    pub bait: i32,
    pub bait_item: i64,
    /// What luck was worth on the cast that hooked it: the unique traits are
    /// rolled when the fish is landed, and luck lifts their chance too.
    pub luck: f64,
}

/// A character in play. `data` is what gets saved; the rest lasts one session.
pub struct Player {
    pub data: CharacterData,
    pub location: i32,
    /// The base the character is at or fishing from; location 0 alone does not say.
    pub base: i32,
    pub bites_by_rod: HashMap<i32, Bite>,
    /// Gather points as this client last heard of them; `None` after a scene change.
    pub shown_points: Option<BTreeMap<i32, i32>>,
    /// The base and point whose gathering bar is running.
    pub harvesting: Option<(i32, i32)>,
    pub landed: HashMap<i64, CaughtFish>,
    /// Landed fish that set a personal record of their species. The record
    /// itself is written when the fish comes out of the water, so that letting
    /// it go does not leave the species without one; keeping such a fish is
    /// what the three times experience is for.
    pub records_landed: HashSet<i64>,
    /// The kind of rod each landed fish came on, for quest tasks.
    pub rod_kinds: HashMap<i64, i32>,
    /// The dialog file whose window is open; the client's answers do not say.
    pub dialog: Option<i32>,
    pub last_tick: Instant,
    /// Radiation and aggressive environment last shown on the bottom panel.
    pub environment: Option<[i32; 2]>,
    /// When the character was last told match tackle needs «Матч».
    pub match_warned: Option<Instant>,
    pub last_save: Instant,
    /// VIP skill experience earned online and not handed out yet.
    pub vip_skill_points: f64,
    pub last_vip_tick: Instant,
    pub last_title_check: Instant,
    /// The NPC icon values last sent (case 15), so only changes go again.
    pub icons: BTreeMap<String, i64>,
    /// Life ran out and the client has not asked to come back yet.
    pub dead: bool,
    /// The last cast at each location this session, for the web pages.
    pub casts: BTreeMap<i32, LastCast>,
    /// Groundbait thrown this session, each ball where it fell: «действие
    /// работает пока ты в игре и на этой базе».
    pub fed: Vec<groundbait::Ball>,
    /// When the character entered the game, Unix seconds.
    pub entered_at: i64,
    /// A cast whose energy has not been taken yet: 1110 says the bait is in
    /// the water, and which rod it went off comes with the first 1120 after.
    pub casting: bool,
    /// What 1006 last said the character is doing: running spends stamina,
    /// sitting on a chair gives it back.
    pub running: bool,
    pub sitting: bool,
}

pub use crate::world::LastCast;

/// A one-line answer the client reads as `key=value`: it splits the line at
/// '=' and takes what is before it as the key, so a bare word (no '=') comes
/// out as the key "-" and is never recognised. A bare word gets a value.
pub(crate) fn keyed(text: &str) -> String {
    if text.contains('=') { text.to_owned() } else { format!("{text}=1") }
}

impl Player {
    fn new(data: CharacterData) -> Self {
        let now = Instant::now();
        // Where the character was left: the base, and the location of it they
        // were standing at, which is 0 for the base itself.
        let (base, location) = (data.base, data.location);
        Self {
            data,
            location,
            base,
            bites_by_rod: HashMap::new(),
            shown_points: None,
            harvesting: None,
            landed: HashMap::new(),
            records_landed: HashSet::new(),
            rod_kinds: HashMap::new(),
            dialog: None,
            last_tick: now,
            environment: None,
            match_warned: None,
            last_save: now,
            vip_skill_points: 0.0,
            last_vip_tick: now,
            last_title_check: now,
            icons: BTreeMap::new(),
            dead: false,
            casts: BTreeMap::new(),
            fed: Vec::new(),
            entered_at: chrono::Utc::now().timestamp(),
            casting: false,
            running: false,
            sitting: false,
        }
    }
}

pub struct Account {
    pub id: i64,
}

pub struct Session {
    pub conn: Conn,
    pub account: Option<Account>,
    pub player: Option<Player>,
    kick: Arc<Notify>,
    /// Handed to the world when the character is claimed, so the admin API can
    /// reach this connection while it holds them.
    admin: tokio::sync::mpsc::Sender<crate::world::AdminJob>,
}

impl Session {
    pub fn new(conn: Conn, kick: Arc<Notify>, admin: tokio::sync::mpsc::Sender<crate::world::AdminJob>) -> Self {
        Self { conn, account: None, player: None, kick, admin }
    }

    pub fn leave(&mut self) {
        if let Some(player) = self.player.take() {
            self.conn.world.release(player.data.id, self.conn.number);
        }
    }
}

/// Time passing for the character, if enough of it has.
pub async fn tick(session: &mut Session) -> Result<()> {
    vitals::tick(session).await?;
    tournaments::tick(session).await?;
    titles::tick(session).await?;
    vip::tick(session).await
}

/// The character in play. A borrow of the field alone leaves `conn` usable.
fn active(player: &mut Option<Player>) -> Result<&mut Player> {
    player.as_mut().ok_or_else(|| anyhow!("no character has entered the game"))
}

pub async fn handle(session: &mut Session, message: &AfcMessage) -> Result<Outcome> {
    match message.id {
        msg::LOGIN => character::login(session, message).await,
        msg::CURRENCY => character::currency(session).await,
        msg::CHARACTER_LIST => character::list(session).await,
        msg::GO_TO_GAME => character::go_to_game(session, message).await,
        msg::CREATOR => character::cancel_creator(session).await,
        msg::NAME_CHECK if session.player.is_none() => character::check_name(session, message).await,
        msg::CREATE_CHARACTER if session.player.is_none() => character::create(session, message).await,

        msg::TRAVEL | msg::TRAVEL_ARRIVE => travel::go(session, message).await,
        msg::WALK_ON => travel::walk_on(session, message).await,
        msg::TRAVEL_OPTIONS => travel::options(session, message).await,
        msg::BASE_LIST => travel::return_to_base(session).await,
        msg::TRAVEL_START => {
            session.conn.log("   map travel started");
            Ok(Outcome::Answered)
        }

        msg::SHOP_OPEN | msg::SHOP_LIST => shop::list(session, message).await,
        msg::SHOP_BUY => shop::buy(session, message).await,
        msg::ITEM_MOVE => inventory::move_item(session, message).await,
        msg::ITEM_SWAP => inventory::swap_items(session, message).await,
        msg::ITEM_MERGE => inventory::merge_items(session, message).await,
        msg::ITEM_REPAIR => inventory::repair(session, message).await,
        msg::ROD_PROFILE => inventory::rod_profile(session, message).await,
        msg::ITEMS_REMOVED => inventory::throw_away(session, message).await,
        msg::ITEM_BROKEN => inventory::broken(session, message).await,
        msg::LINE_TORN => inventory::line_torn(session, message).await,
        msg::TACKLE_LOST => inventory::tackle_lost(session, message).await,
        msg::TACKLE_NEWS => {
            session.conn.log("   tackle news: no other players to tell");
            Ok(Outcome::Answered)
        }

        msg::PLAYER_ACTION => fishing::stance(session, message).await,
        msg::BAIT_IN_WATER => fishing::cast(session).await,
        msg::BITE => fishing::bite(session, message).await,
        msg::GROUNDBAIT => groundbait::thrown(session, message).await,
        msg::FISH_LANDED => fishing::landed(session, message).await,
        msg::FISH_KEPT | msg::FISH_KEPT_ALT => fishing::kept(session, message).await,

        msg::FISH_TO_SPARE | msg::FISH_TO_IN_USE => keepnet::move_between_lists(session, message).await,
        msg::FISH_RELEASE => keepnet::release(session, message).await,
        msg::FISH_SWAP_KEEPNETS => keepnet::swap_keepnets(session).await,
        msg::FRIDGE => fridge::open(session, message).await,
        msg::FRIDGE_PUT | msg::FRIDGE_TAKE => fridge::transfer(session, message).await,
        // The doctor talks; of the rest only the NPCs listed in fishMarket.buyers
        // trade fish, and the others' windows are still to do. The click names
        // the NPC by its scene number and nothing else, and that number is not
        // unique: in Пустошь Лиза and both fish stalls are number 1, in Кулгу
        // Сашка-торговец and the stall are, so one of the two would always be
        // out of reach. Both windows go out, the talker's last so it lands on
        // top of the market.
        msg::NPC_TALK => {
            let market = keepnet::open_market(session, message).await?;
            let talk = match doctor::talk(session, message).await? {
                Some(outcome) => Some(outcome),
                None => match generator::talk(session, message).await? {
                    Some(outcome) => Some(outcome),
                    None => match spas::talk(session, message).await? {
                        Some(outcome) => Some(outcome),
                        None => quests::talk(session, message).await?,
                    },
                },
            };
            Ok(talk.unwrap_or(market))
        }
        msg::DIALOG_ANSWER if generator::is_open(session) => generator::answer(session, message).await,
        msg::DIALOG_ANSWER if spas::is_open(session) => spas::answer(session, message).await,
        msg::DIALOG_ANSWER if quests::is_open(session) => quests::answer(session, message).await,
        msg::DIALOG_ANSWER => doctor::answer(session, message).await,
        msg::REPUTATION => reputation::tab(session).await,
        msg::ATTRIBUTE_POINT => perks::spend_point(session, message).await,
        msg::CHARACTER_CARD => panels::card(session, message).await,
        msg::STATISTICS => cards::statistics(session).await,
        msg::RECORDS if matches!(message.reader().int32(), Ok(0)) => cards::records(session).await,
        msg::ACHIEVEMENTS if matches!(message.reader().int32(), Ok(0)) => deeds::tab(session).await,
        msg::TITLES if matches!(message.reader().int32(), Ok(0)) => titles::tab(session).await,
        msg::TITLE_CHOOSE => titles::choose(session, message).await,
        msg::DEATH => death::respawn(session).await,
        msg::RATING => rating::board(session, message).await,
        id @ (msg::TITLES | msg::RECORDS | msg::ACHIEVEMENTS) => {
            panels::empty_tab(session, message, id).await
        }
        msg::PERKS => perks::window(session).await,
        msg::PERK_STUDY => skills::choose_study(session, message).await,
        msg::COURSE_STUDY => skills::study_course(session, message).await,
        msg::AUCTION => panels::auction(session).await,
        msg::ARTELS => panels::artels(session).await,
        id @ (msg::CRAFT | msg::CRAFT_STATION) => crafting::station(session, message, id).await,
        msg::RECIPE_LEARN => crafting::learn(session, message).await,
        msg::CRAFT_MAKE => crafting::make(session, message).await,
        msg::CONSTRUCT => crafting::build(session, message).await,
        msg::USER_STATE => {
            // The same header as 1006, and the only one that comes regularly.
            fishing::stance(session, message).await?;
            gathering::show(session).await
        }
        msg::HARVEST_START => gathering::start(session, message).await,
        msg::HARVEST_FINISH => gathering::finish(session, message).await,
        msg::REFINE => refining::refine(session, message).await,
        msg::IMPROVE_WINDOW => improve::window(session, message).await,
        msg::IMPROVE_RESULT => improve::attempt(session, message).await,
        msg::STORAGE => panels::storage(session).await,
        msg::BAG_PRICE => panels::bag_price(session, message).await,
        msg::BAG_BOUGHT => panels::buy_cells(session, message).await,
        msg::ITEM_SPLIT => inventory::split_item(session, message).await,
        msg::ITEM_USE => vitals::use_item(session, message).await,
        msg::FISH_PRICES => keepnet::prices(session, message).await,
        msg::FISH_SELL => keepnet::sell(session, message).await,
        msg::BOARD => board::open(session, message).await,
        msg::BOARD_REFUSE => board::refuse(session, message).await,
        msg::BOARD_TAKE => board::take(session, message).await,
        msg::VIP_BUY => vip::buy(session).await,
        msg::MAIL => mail::open(session).await,
        msg::MAIL_READ => mail::read(session, message).await,
        msg::MAIL_TAKE => mail::take(session, message).await,
        msg::MAIL_DELETE => mail::delete(session, message).await,
        msg::MAIL_DELETE_ALL => mail::delete_all(session).await,
        msg::MAIL_SEND => mail::send(session, message).await,
        msg::PLAYER_SEARCH => mail::search(session, message).await,

        _ => Ok(Outcome::Unanswered),
    }
}
