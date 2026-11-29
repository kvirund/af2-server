//! `<klevprop>` — what a thing does to the bite, in the client's own data.
//!
//! Thirty-three items carry it: hooks, floats, lines, feeders and sinkers,
//! some lures, and every groundbait. It is a list of triples
//! `вид/id/значение`, and the kind says what the id means:
//!
//! - 1 — a type of fish out of the client's `fishLang.txt` (`[TYPES]`: 1 Мирная,
//!   2 Хищная, 4 Карповая, 15 Мелкая, 20 Донная, 25 Верховодная, 30 Стайная and
//!   so on). «Гладь-20-0», the smallest hook, names Мелкая +1, Верховодная +2
//!   and Стайная +1; «Донное грузило 30» names Мелкая -1; «Тройник-15-2», a
//!   treble hook, names Мирная -2.
//! - 2 — one species: «Живцовый поплавок» names щука and судак, «Твистер
//!   Сиг-II» names сиг +3.
//! - 3 — one bait: the ready «Прикорм „Линь“» names «Кусочки моллюска», which
//!   a player saw in its tooltip as «+1 кусочки моллюска».
//!
//! The value is signed and small, from -2 to +3, and what one point is worth is
//! invented: `fishing.klevPropPercent` of the chance or of the species' share.
//! Which types a fish has is in `config/fish.json`, filled by
//! `tools/gen_fish_types.py` from the guide that lists them under every fish.

use crate::config::Species;

const FISH_TYPE: i32 = 1;
const SPECIES: i32 = 2;
const BAIT: i32 = 3;

/// What something pulls in: points by type of fish, by species and by bait.
#[derive(Debug, Default, PartialEq, Clone)]
pub struct Pull {
    types: Vec<(i32, i32)>,
    species: Vec<(i32, i32)>,
    baits: Vec<(i32, i32)>,
}

/// The triples of an item's description, `вид/id/значение` each.
fn triples(xml: &str) -> Vec<(i32, i32, i32)> {
    let Some(list) = xml.split_once("<klevprop>").and_then(|(_, rest)| rest.split_once("</klevprop>")) else {
        return Vec::new();
    };
    list.0
        .split(',')
        .filter_map(|triple| {
            let mut parts = triple.split('/').map(|part| part.trim().parse::<i32>().ok());
            Some((parts.next()??, parts.next()??, parts.next()??))
        })
        .collect()
}

impl Pull {
    /// Adds what one item's description names; anything else is passed over.
    pub fn add(&mut self, xml: &str) {
        for (kind, id, value) in triples(xml) {
            match kind {
                FISH_TYPE => self.types.push((id, value)),
                SPECIES => self.species.push((id, value)),
                BAIT => self.baits.push((id, value)),
                _ => {}
            }
        }
    }

    /// What one item alone names. The game reads a whole bag at a time
    /// (`fishing::tackle_pull`), so this is for the tests.
    #[cfg(test)]
    pub fn of(xml: &str) -> Self {
        let mut pull = Self::default();
        pull.add(xml);
        pull
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.types.is_empty() && self.species.is_empty() && self.baits.is_empty()
    }

    /// Points for one fish: everything that names a type it has, and everything
    /// that names the fish itself.
    pub fn points_for(&self, species: &Species) -> i32 {
        let by_type: i32 = self.types.iter().filter(|(id, _)| species.types.contains(id)).map(|(_, value)| value).sum();
        let by_species: i32 = self.species.iter().filter(|(id, _)| *id == species.id).map(|(_, value)| value).sum();
        by_type + by_species
    }

    /// Points for the bait on the hook.
    pub fn points_for_bait(&self, bait: Option<i32>) -> i32 {
        let Some(bait) = bait else {
            return 0;
        };
        self.baits.iter().filter(|(id, _)| *id == bait).map(|(_, value)| value).sum()
    }
}

/// What points come to: each one is `percent` of the chance or of the share.
/// Nothing goes below a tenth, however much is stacked against the fish.
pub fn factor(points: i32, percent: f64) -> f64 {
    (1.0 + f64::from(points) * percent / 100.0).max(0.1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn species(id: i32, types: Vec<i32>) -> Species {
        Species {
            id,
            name: String::new(),
            small_grams: 0,
            large_grams: 0,
            trophy_grams: 0,
            min_depth_cm: 0,
            max_depth_cm: 0,
            near_bottom: false,
            likes_depth: false,
            night_factor: 1.0,
            hardy: false,
            share: 1.0,
            types,
            baits: Vec::new(),
        }
    }

    #[test]
    fn the_smallest_hook_pulls_in_small_shoal_fish_near_the_top() {
        // «Гладь-20-0»: Мелкая +1, Верховодная +2, Стайная +1.
        let hook = Pull::of("<wpn_add><addoptions><klevprop>1/15/1,1/25/2,1/30/1</klevprop></addoptions></wpn_add>");
        // Уклейка is Мирная, Карповая, Мелкая.
        assert_eq!(hook.points_for(&species(90, vec![1, 4, 15])), 1);
        // A bleak that also shoals near the top would get all three.
        assert_eq!(hook.points_for(&species(90, vec![15, 25, 30])), 4);
        // Осетр, which is none of those.
        assert_eq!(hook.points_for(&species(69, vec![3, 14, 18, 20, 23, 24])), 0);
    }

    #[test]
    fn a_treble_hook_and_a_heavy_sinker_scare_fish_off() {
        // «Тройник-15-2»: Мирная -2. «Донное грузило 30»: Мелкая -1.
        let mut pull = Pull::of("<wpn_add><addoptions><klevprop>1/1/-2</klevprop></addoptions></wpn_add>");
        pull.add("<wpn_add><addoptions><klevprop>1/15/-1</klevprop></addoptions></wpn_add>");
        assert_eq!(pull.points_for(&species(90, vec![1, 4, 15])), -3);
        assert_eq!(factor(-3, 25.0), 0.25);
        // However much is stacked, something is left.
        assert_eq!(factor(-20, 25.0), 0.1);
    }

    #[test]
    fn a_species_and_a_bait_can_be_named_outright() {
        // «Живцовый поплавок»: Хищная +1, щука +1, судак +1.
        let float = Pull::of("<wpn_add><addoptions><klevprop>1/2/1,2/128/1,2/110/1</klevprop></addoptions></wpn_add>");
        assert_eq!(float.points_for(&species(128, vec![2])), 2);
        assert_eq!(float.points_for(&species(110, Vec::new())), 1);
        assert_eq!(float.points_for(&species(39, vec![1])), 0);

        let mix = Pull::of("<wpn_add><addoptions><klevprop>3/1052/1</klevprop></addoptions></wpn_add>");
        assert_eq!(mix.points_for_bait(Some(1052)), 1);
        assert_eq!(mix.points_for_bait(Some(1010)), 0);
        assert_eq!(mix.points_for_bait(None), 0);
        assert!(Pull::of("<wpn_add><base /></wpn_add>").is_empty());
    }
}
