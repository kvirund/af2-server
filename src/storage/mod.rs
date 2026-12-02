//! Where accounts and characters live. Game code only sees [`Storage`], so
//! another database needs one more implementation and nothing else.

mod sqlite;

use std::collections::{BTreeMap, HashMap};

use anyhow::Result;
use async_trait::async_trait;

pub use sqlite::SqliteStorage;

#[derive(Debug, Clone, PartialEq, Default)]
pub struct ItemEntry {
    pub id: i64,
    pub bag: i32,
    pub cell: i32,
    pub count: i32,
    pub durability: f32,
    pub template: i32,
    /// What this one piece is of, where the template leaves it open: the
    /// species of a fish card. 0 for everything else.
    pub param: i32,
    /// A thing built in «Конструирование»: the extra parts of components A,
    /// B and C, then the «Механик» level of its maker. Zeros for everything else.
    pub parts: [i32; 4],
    /// «Улучшение»: the `+N` of this one piece, 0..15, and how many attempts
    /// have failed since the last success. A failed attempt is not wasted —
    /// it makes the next one likelier (see `game::improve`).
    pub improve_level: i32,
    pub improve_fails: i32,
    /// How much the attempts that failed have taken off the piece's own top
    /// durability, one point each: «При неудачной попытке ... вы будете терять
    /// -1 к максимальной базовой прочности предмета» (guide 844577800).
    pub durability_lost: i32,
}

/// How `parts` is kept: "a/b/c/d", empty for none.
pub fn parts_text(parts: &[i32; 4]) -> String {
    if *parts == [0; 4] {
        return String::new();
    }
    parts.map(|part| part.to_string()).join("/")
}

pub fn parse_parts(text: &str) -> [i32; 4] {
    let mut parts = [0; 4];
    for (part, field) in parts.iter_mut().zip(text.split('/')) {
        *part = field.trim().parse().unwrap_or(0);
    }
    parts
}

/// Worms: shown for catches saved before baits were recorded.
pub const UNKNOWN_BAIT: i32 = 1010;

#[derive(Debug, Clone, PartialEq)]
pub struct CaughtFish {
    pub id: i64,
    pub species: i32,
    pub grams: i32,
    pub size_class: i32,
    /// Item template of the bait; the catch window needs it to draw anything.
    pub bait: i32,
    /// Which keepnet holds it: 0 is the one in use, 1 the spare.
    pub list: i32,
    /// Experience before the personal-record multiplier.
    pub experience: i32,
    /// Individual traits (`type_100`..`type_108` in the client's fishLang.txt),
    /// such as 108 «Красная икра» that the caviar recipe asks for.
    pub traits: Vec<i32>,
}

/// Traits as the client and the database spell them: numbers and commas.
pub fn traits_text(traits: &[i32]) -> String {
    traits.iter().map(i32::to_string).collect::<Vec<_>>().join(",")
}

/// The other way round; anything that is not a number is dropped.
pub fn parse_traits(text: &str) -> Vec<i32> {
    text.split(',').filter_map(|part| part.trim().parse().ok()).collect()
}

/// The heaviest fish of a species kept, and where and on what it was caught.
/// Records from before the place was kept have location 0 and the unknown bait.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Record {
    pub grams: i32,
    pub location: i32,
    pub bait: i32,
}

/// How many fish of a species were landed and their weight together.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Catches {
    pub count: i64,
    pub grams: i64,
}

/// Life, stamina, radiation resistance, food and water, plus work points.
#[derive(Debug, Clone, PartialEq)]
pub struct Vitals {
    pub values: [f32; 5],
    pub work_points: f32,
}

/// A skill the character has studied: its level without gear bonuses and the
/// points gathered towards the next one.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Skill {
    pub level: i32,
    pub experience: f64,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct CharacterData {
    pub id: i64,
    pub account: i64,
    pub name: String,
    pub level: i32,
    pub experience: i64,
    pub money: i64,
    pub premium: i64,
    pub items: Vec<ItemEntry>,
    pub fish: Vec<CaughtFish>,
    /// Heaviest fish kept, by species id.
    pub records: HashMap<i32, Record>,
    /// Fish landed, by species id.
    pub catches: BTreeMap<i32, Catches>,
    /// Cells bought on top of the starting size, by bag.
    pub bag_extra: HashMap<i32, i32>,
    /// Uses left of each learned recipe, negative meaning no limit.
    pub known_recipes: HashMap<i32, i32>,
    /// Skills opened by a course, by perk id; sub-skills start at level 0.
    pub skills: BTreeMap<i32, Skill>,
    /// Named numbers the original's item and quest scripts read and set with
    /// `getQValue` and `setQValue`, such as `holod_1`, the fridge cards used at
    /// base 1. A missing name reads as 0.
    pub quest_values: BTreeMap<String, i32>,
    /// Reputation points earned with each faction, all levels together.
    pub reputation: BTreeMap<i32, i64>,
    /// The skill experience goes to, 0 for none.
    pub studying: i32,
    /// When the doctor last healed the character, Unix seconds; 0 for never.
    pub healed_at: i64,
    /// The base the character was last at, to come back to on the next login;
    /// 0 for a character who has not been anywhere yet.
    pub base: i32,
    /// The location of that base the character was last at, to come back to
    /// standing where they left off; 0 is the base itself.
    pub location: i32,
    /// VIP for good, set by hand in the database: the bought patent is `vip_until`.
    pub vip: bool,
    /// When the bought VIP patent ends, Unix seconds; 0 for never bought.
    pub vip_until: i64,
    /// `None` until the character first enters the game: it starts at full.
    pub vitals: Option<Vitals>,
    /// Tasks taken from the boards and not finished yet.
    pub board_tasks: Vec<BoardTask>,
    /// What the creator chose, as `Character.initShadowsParams` reads it: sex
    /// (1 a man), hair, top and bottom colours and camouflages, eight
    /// camouflage bytes, three unused, beard, moustache. Empty for a default man.
    pub appearance: Vec<u8>,
}

/// A task taken from a base's board. It counts only fish caught at that base.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct BoardTask {
    pub id: i64,
    pub base: i32,
    /// The board's tab: 1000 income, 1010 resources, 1020 experience and
    /// reputation, 1100 daily.
    pub category: i32,
    /// The client's task text in QTask.xml: 1 count, 2 count from a weight,
    /// 4 trophies, 5 total weight from a weight, 6 total weight, 7 total weight
    /// on a bait.
    pub task: i32,
    /// Colour from black 0 to gold 4.
    pub quality: i32,
    /// What the line is about: 1 (or 0) fish, 4 and 5 an item in `species`.
    pub kind: i32,
    /// Its name in QTask.xml `qdynamic`.
    pub title: i32,
    /// 0 for any fish.
    pub species: i32,
    pub bait: i32,
    /// Fish for counted tasks, grams for weighed ones.
    pub target: i32,
    pub min_grams: i32,
    pub max_grams: i32,
    pub progress: i32,
    /// The client's reward line: `money=..;exp=..;repfrac=faction/points;wpn=item/count`.
    pub reward: String,
    /// When it has to be done by, Unix seconds; 0 for no limit.
    pub ends_at: i64,
}

#[derive(Debug, Clone)]
pub struct CharacterSummary {
    pub id: i64,
    pub name: String,
    pub level: i32,
    /// The base to show the character on, 0 for one who has been nowhere.
    pub base: i32,
    pub appearance: Vec<u8>,
}

/// A gather point of a base scene, shared by every player.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StoredGatherPoint {
    pub base: i32,
    pub point: i32,
    /// The point's type in the scene, which says what can grow on it.
    pub kind: i32,
    /// What lies there now, 0 for nothing.
    pub resource: i32,
    /// When an empty point grows again, Unix seconds.
    pub respawn_at: i64,
}

/// A letter in a character's mailbox, with what it carries. Its things are
/// kept apart from every character's own until they are taken.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Letter {
    pub id: i64,
    pub to: i64,
    /// 0 for a letter from the server.
    pub from: i64,
    pub from_name: String,
    pub subject: String,
    pub body: String,
    /// In hundredths, as character money.
    pub money: i64,
    /// Unix seconds.
    pub sent_at: i64,
    pub seen: bool,
    /// Bag and cell mean nothing here.
    pub items: Vec<ItemEntry>,
}

impl Letter {
    pub fn carries(&self) -> bool {
        self.money > 0 || !self.items.is_empty()
    }
}

#[async_trait]
pub trait Storage: Send + Sync {
    /// Finds the account for a login key, creating it the first time.
    async fn account_for(&self, key: &str) -> Result<i64>;

    async fn list_characters(&self, account: i64) -> Result<Vec<CharacterSummary>>;

    /// Every character of every account, for the web pages.
    async fn all_characters(&self) -> Result<Vec<CharacterSummary>>;

    /// Whether any character, on any account, has this name (case ignored).
    async fn name_taken(&self, name: &str) -> Result<bool>;

    /// Stores a new character and returns its id; `character.id` is ignored.
    async fn create_character(&self, character: &CharacterData) -> Result<i64>;

    async fn load_character(&self, id: i64) -> Result<Option<CharacterData>>;

    async fn save_character(&self, character: &CharacterData) -> Result<()>;

    /// An id for an item or fish, unique across all characters.
    async fn next_id(&self) -> Result<i64>;

    async fn load_gather_points(&self) -> Result<Vec<StoredGatherPoint>>;

    /// Replaces what is kept for this base.
    async fn save_gather_points(&self, base: i32, points: &[StoredGatherPoint]) -> Result<()>;

    async fn send_letter(&self, letter: &Letter) -> Result<()>;

    /// A character's letters, newest first.
    async fn letters_for(&self, character: i64) -> Result<Vec<Letter>>;

    async fn mark_letter_seen(&self, id: i64) -> Result<()>;

    /// What is left in a letter after some was taken.
    async fn set_letter_contents(&self, id: i64, money: i64, items: &[ItemEntry]) -> Result<()>;

    async fn delete_letter(&self, id: i64) -> Result<()>;
}
