//! A session a test can drive and read back.
//!
//! The game's own [`Conn`] and [`Session`], with the frames that would go down
//! the socket going into a channel instead, a database in memory and the
//! settings the server ships underneath. Nothing here stands in for the game's
//! code: handlers run as they do in play, through [`super::handle`], so a test
//! sees the very messages the client would get.

use std::sync::Arc;

use tokio::sync::{Notify, mpsc};

use super::{Account, Conn, Outcome, Session};
use crate::afc::{AfcMessage, AfcWriter};
use crate::config::{Catalog, CatalogItem, FishTable, Settings};
use crate::photon::{self, Value};
use crate::storage::{CharacterData, SqliteStorage, Storage};
use crate::world::{AdminJob, Log, World, Worlds};

const OUTGOING_QUEUE: usize = 256;
const ADMIN_QUEUE: usize = 8;

/// The settings the release ships, read at the path they live at in the
/// repository, so a test is held to the same numbers as a player.
fn shipped_settings() -> Settings {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/config/settings.json");
    af2_server::files::read_commented(std::path::Path::new(path)).expect("config/settings.json")
}

pub struct Probe {
    pub session: Session,
    frames: mpsc::Receiver<Vec<u8>>,
    /// Held so the session's admin channel stays open, as the web side holds it.
    _admin: mpsc::Receiver<AdminJob>,
}

impl Probe {
    /// A logged-in session with an empty world: no items in the catalogue and
    /// no fish, which is all most tests need beside the bases.
    pub async fn new() -> Self {
        Self::with_catalog(Vec::new()).await
    }

    /// The same with these items in the catalogue, for a test that uses one.
    pub async fn with_catalog(items: Vec<CatalogItem>) -> Self {
        Self::with_world(items, FishTable::for_tests(Vec::new(), 0)).await
    }

    /// The same with fish in the water as well, for a test about the bite.
    pub async fn with_world(items: Vec<CatalogItem>, fish: FishTable) -> Self {
        Self::tuned(items, fish, |_| ()).await
    }

    /// The same with the shipped settings changed first, for a test about a
    /// rule that lives in another file — the quest chains of `quests.json`,
    /// which the server merges in at startup and this harness does not read.
    pub async fn tuned(items: Vec<CatalogItem>, fish: FishTable, tune: impl FnOnce(&mut Settings)) -> Self {
        let mut settings = shipped_settings();
        tune(&mut settings);
        let store = SqliteStorage::in_memory().await.expect("a database in memory");
        let account = store.account_for("probe").await.expect("an account");
        let world = World::new(
            settings,
            fish,
            Catalog::new(items),
            Vec::new(),
            Arc::new(store),
            Arc::new(Log::new(None)),
        );
        let (frames, receiver) = mpsc::channel(OUTGOING_QUEUE);
        let (admin, admin_jobs) = mpsc::channel(ADMIN_QUEUE);
        let conn = Conn::new(1, frames, Arc::new(Worlds::new(world)));
        let mut session = Session::new(conn, Arc::new(Notify::new()), admin);
        session.account = Some(Account { id: account });
        Self { session, frames: receiver, _admin: admin_jobs }
    }

    /// Stores a character on the session's account and returns its id.
    pub async fn add(&self, mut character: CharacterData) -> i64 {
        character.account = self.session.account.as_ref().expect("logged in").id;
        self.session.conn.world.store.create_character(&character).await.expect("a character")
    }

    /// Hands the session one client message, as the connection's reader does.
    pub async fn client(&mut self, id: i32, payload: Vec<u8>) -> Outcome {
        let message = AfcMessage { op: 1, id, counter: 0, checksum: 0, payload };
        super::handle(&mut self.session, &message).await.expect("the message was handled")
    }

    /// Enters the world with a stored character, as the «В игру» button does.
    pub async fn enter(&mut self, character: CharacterData) -> Outcome {
        let id = self.add(character).await;
        let mut w = AfcWriter::new();
        w.int64(id);
        self.client(crate::messages::GO_TO_GAME, w.finish()).await
    }

    /// Everything the server has sent since this was last called: message id
    /// and payload, in the order the client would read them.
    pub fn sent(&mut self) -> Vec<(i32, Vec<u8>)> {
        let mut out = Vec::new();
        while let Ok(frame) = self.frames.try_recv() {
            let (_, params) = photon::parse_event(&frame).expect("a frame the client could read");
            let message = AfcMessage::parse(1, &params).expect("a server message");
            assert!(matches!(params.get(&3), Some(Value::Bytes(_))), "a message without a payload");
            out.push((message.id, message.payload));
        }
        out
    }
}

/// The message ids out of [`Probe::sent`], for a test that only cares about the order.
pub fn ids(sent: &[(i32, Vec<u8>)]) -> Vec<i32> {
    sent.iter().map(|(id, _)| *id).collect()
}

/// The first `count` ints of the last message with this id, as the client
/// reads them.
pub fn ints(sent: &[(i32, Vec<u8>)], id: i32, count: usize) -> Vec<i32> {
    let payload = last(sent, id);
    let mut r = crate::afc::AfcReader::new(&payload);
    (0..count).map(|_| r.int32().expect("another int in the payload")).collect()
}

/// The first `count` floats of the last message with this id.
pub fn singles(sent: &[(i32, Vec<u8>)], id: i32, count: usize) -> Vec<f32> {
    let payload = last(sent, id);
    let mut r = crate::afc::AfcReader::new(&payload);
    (0..count).map(|_| r.single().expect("another float in the payload")).collect()
}

/// The payload of the last message with this id.
pub fn last(sent: &[(i32, Vec<u8>)], id: i32) -> Vec<u8> {
    sent.iter().rev().find(|(sent, _)| *sent == id).map(|(_, payload)| payload.clone()).unwrap_or_else(|| panic!("nothing sent with id {id}"))
}
