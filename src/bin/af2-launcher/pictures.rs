//! Pictures the client never got.
//!
//! A few things in the game's own data have a name, a price and a description
//! but no `<номер>.png` in `AFCGame_Data/StreamingAssets/Textures/Weapons`, so
//! the client draws a purple square where their icon should be — «Дон-MD» and
//! «Долайн-MD» among them (ticket #14). Nothing the server sends can mend that:
//! the picture is a file of the game's.
//!
//! So the launcher lends them one. For each such thing `config/launcher.json`
//! names a near relative whose picture the client does have, and the file is
//! copied under the missing name. A picture the game has is never written over,
//! and a copy that is already there is left alone, so this costs nothing from
//! the second run on.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

/// Where the client keeps a thing's picture.
fn picture_of(game: &Path, item: i32) -> PathBuf {
    game.join("AFCGame_Data").join("StreamingAssets").join("Textures").join("Weapons").join(format!("{item}.png"))
}

/// Lends every thing on the list the picture of its relative. Returns how many
/// were copied this time.
pub fn lend(game: &Path, stand_ins: &BTreeMap<i32, i32>) -> Result<usize> {
    let mut lent = 0;
    for (&item, &relative) in stand_ins {
        let missing = picture_of(game, item);
        if missing.exists() {
            continue;
        }
        let from = picture_of(game, relative);
        if !from.exists() {
            // The relative has no picture either: nothing to lend, and nothing
            // worth stopping the launch over.
            continue;
        }
        fs::copy(&from, &missing).with_context(|| format!("{} -> {}", from.display(), missing.display()))?;
        lent += 1;
    }
    Ok(lent)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn weapons(game: &Path) -> PathBuf {
        game.join("AFCGame_Data").join("StreamingAssets").join("Textures").join("Weapons")
    }

    #[test]
    fn a_thing_with_no_picture_borrows_one_and_a_thing_with_its_own_keeps_it() {
        let game = std::env::temp_dir().join(format!("af2-pictures-{}", std::process::id()));
        let folder = weapons(&game);
        fs::create_dir_all(&folder).expect("the client's folder");
        fs::write(folder.join("1502.png"), b"the reel before it").expect("the relative");
        fs::write(folder.join("1500.png"), b"its own").expect("a picture of its own");

        let stand_ins = BTreeMap::from([(1544, 1502), (1500, 1502), (1539, 1505)]);
        assert_eq!(lend(&game, &stand_ins).expect("lending"), 1, "only the one that has none");
        assert_eq!(fs::read(folder.join("1544.png")).expect("the borrowed one"), b"the reel before it");
        assert_eq!(fs::read(folder.join("1500.png")).expect("its own"), b"its own");
        assert!(!folder.join("1539.png").exists(), "the relative has no picture either");

        // A second run finds everything in place and copies nothing.
        assert_eq!(lend(&game, &stand_ins).expect("lending"), 0);
        fs::remove_dir_all(&game).ok();
    }
}
