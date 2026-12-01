//! Enemy roster and running cooldowns.

use crate::cooldown::{self, Breakdown, CooldownRules, GameContext};
use crate::data::GameData;
use crate::live::{self, LiveSnapshot};
use std::collections::HashMap;
use std::time::Instant;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Slot {
    Spell1,
    Spell2,
    /// Top lane role quest Teleport (a third summoner spell for top laners who did not take Teleport).
    Quest,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ActiveCooldown {
    pub started_at: f64,
    pub ready_at: f64,
    /// Summoner spell haste the timer currently runs with; when it changes, the time left is rescaled.
    pub haste: f64,
}

impl ActiveCooldown {
    pub fn duration(&self) -> f64 { self.ready_at - self.started_at }
}

#[derive(Clone, Debug, Default)]
pub struct Enemy {
    pub champion_id: String,
    pub name: String,
    /// Short lane name used in chat: Top, Jg, Mid, ADC, Sup.
    pub role: Option<String>,
    pub level: i32,
    pub item_ids: Vec<i64>,
    pub spell1_id: Option<String>,
    pub spell2_id: Option<String>,
    /// Runs the Inspiration tree, so Cosmic Insight is possible (the API never shows minor runes).
    pub has_inspiration: bool,
    pub cosmic_insight: bool,
    /// Rune page read from the Riot API (when a key is saved): Cosmic Insight is known, not guessed.
    pub runes_known: bool,
    /// "Name#TAG", to match Riot API data.
    pub riot_id: String,
    pub extra_summoner_haste: i32,
    pub cooldowns: HashMap<Slot, ActiveCooldown>,
    /// Runs the Unsealed Spellbook keystone: summoner spells can be swapped mid-game.
    pub spellbook: bool,
    /// Spells swapped out (Unsealed Spellbook) whose timers keep running in the background: spell id -> timer.
    pub parked: HashMap<String, ActiveCooldown>,
}

impl Enemy {
    /// Top laners without Teleport get one from their role quest (2026): a third spell to track.
    pub fn has_quest_teleport(&self) -> bool {
        let tp = |id: &Option<String>| id.as_deref().is_some_and(|x| x.to_lowercase().contains("teleport"));
        self.role.as_deref() == Some("Top") && !tp(&self.spell1_id) && !tp(&self.spell2_id)
    }

    pub fn spell_id(&self, slot: Slot) -> Option<&str> {
        match slot {
            Slot::Spell1 => self.spell1_id.as_deref(),
            Slot::Spell2 => self.spell2_id.as_deref(),
            Slot::Quest => self.has_quest_teleport().then_some("SummonerTeleport"),
        }
    }
}

/// Game time while a match is live (re-anchored on every API poll), otherwise a local monotonic clock.
pub struct GameClock {
    start: Instant,
    anchor: f64,
    anchor_elapsed: f64,
    pub is_live: bool,
    /// A live game was seen this session (stays true after the game ends, until the next one).
    pub seen_live: bool,
}

impl Default for GameClock {
    fn default() -> Self { GameClock { start: Instant::now(), anchor: 0.0, anchor_elapsed: 0.0, is_live: false, seen_live: false } }
}

impl GameClock {
    fn elapsed(&self) -> f64 { self.start.elapsed().as_secs_f64() }
    pub fn now(&self) -> f64 { self.anchor + (self.elapsed() - self.anchor_elapsed) }
    pub fn sync_live(&mut self, game_time: f64) {
        self.anchor = game_time;
        self.anchor_elapsed = self.elapsed();
        self.is_live = true;
        self.seen_live = true;
    }
    pub fn go_offline(&mut self) {
        let now = self.now();
        self.sync_live(now);
        self.is_live = false;
    }
}

/// Owns the roster and cooldowns. The UI reads it every frame; `revision` changes on every edit.
#[derive(Default)]
pub struct Tracker {
    pub enemies: Vec<Enemy>,
    pub map_number: i32,
    /// Changes on any edit (roster, levels, items, cooldowns): redraw.
    pub revision: u64,
    /// Changes only when a cooldown is set, cleared, adjusted, undone, reset or recalculated: auto-copy.
    pub cooldown_revision: u64,
    undo: Vec<(usize, String, Slot, Option<ActiveCooldown>)>,
    last_game_time: Option<f64>,
    /// What the last register() worked out on its own (e.g. "Diana has Cosmic Insight"), for the UI.
    pub note: Option<String>,
}

impl Tracker {
    fn touch(&mut self) { self.revision += 1; }
    fn touch_cooldowns(&mut self) { self.revision += 1; self.cooldown_revision += 1; }

    pub fn context(&self, now: f64, is_live: bool) -> GameContext {
        GameContext { game_time: now, is_live, map_number: if self.map_number == 0 { 11 } else { self.map_number } }
    }

    /// The cooldown this ability would get if it were used now.
    pub fn preview(&self, i: usize, slot: Slot, ctx: GameContext, data: &GameData, rules: &CooldownRules) -> Option<Breakdown> {
        let e = self.enemies.get(i)?;
        let spell = data.find_spell(e.spell_id(slot))?;
        if spell.cooldown <= 0.0 { return None; }
        let mut b = cooldown::for_summoner(spell, e, ctx, data, rules);
        if slot == Slot::Quest {
            // the quest's Unleashed Teleport has its own fixed base cooldown; haste still applies
            b.ability_name = "Teleport (quest)".into();
            b.base = rules.quest_teleport_cooldown;
            b.cooldown = cooldown::apply_haste(b.base, b.haste);
            b.detail = if b.detail.is_empty() { "top lane role quest".into() } else { format!("top lane role quest, {}", b.detail) };
        }
        Some(b)
    }

    /// Records that the ability was used `seconds_ago` seconds before `now`. If it was used again before
    /// its timer ran out, and Cosmic Insight (+18 haste) explains the early return, the enemy is marked as
    /// having it and their running timers are corrected.
    pub fn register(&mut self, i: usize, slot: Slot, seconds_ago: f64, now: f64, is_live: bool, data: &GameData, rules: &CooldownRules) -> bool {
        self.note = None;
        let ctx = self.context(now, is_live);
        let Some(cd) = self.preview(i, slot, ctx, data, rules) else { return false };
        let start = now - seconds_ago.max(0.0) + cd.start_delay;
        if self.cosmic_insight_explains(i, slot, start, rules) {
            self.enemies[i].cosmic_insight = true;
            self.note = Some(format!("{} has Cosmic Insight (spell back early)", self.enemies[i].name));
            self.rescale(i, now, ctx, data, rules);
        }
        let Some(cd) = self.preview(i, slot, ctx, data, rules) else { return false };
        self.set(i, slot, Some(ActiveCooldown { started_at: start, ready_at: start + cd.cooldown, haste: cd.haste }));
        true
    }

    /// The spell is used again (its new cooldown starting at `new_start`) while its timer still runs, and
    /// would have been ready by then with Cosmic Insight's extra haste. Allows 5 s for chat and reaction timing.
    pub fn cosmic_insight_explains(&self, i: usize, slot: Slot, new_start: f64, rules: &CooldownRules) -> bool {
        let Some(e) = self.enemies.get(i) else { return false };
        let Some(prev) = e.cooldowns.get(&slot) else { return false };
        if e.cosmic_insight || e.runes_known || !e.has_inspiration || prev.ready_at - new_start <= 3.0 { return false; }
        let ci = rules.cosmic_insight_summoner_haste as f64;
        let ready_with_ci = prev.started_at + prev.duration() * (100.0 + prev.haste) / (100.0 + prev.haste + ci);
        new_start >= ready_with_ci - 5.0
    }

    /// Running timers follow haste changes the way the game does: the time left shrinks (or grows) by
    /// (100 + old haste) / (100 + new haste). Returns true if any timer changed.
    pub fn rescale(&mut self, i: usize, now: f64, ctx: GameContext, data: &GameData, rules: &CooldownRules) -> bool {
        let slots: Vec<Slot> = self.enemies[i].cooldowns.keys().copied().collect();
        let mut changed = false;
        for slot in slots {
            let Some(cd) = self.preview(i, slot, ctx, data, rules) else { continue };
            let cur = self.enemies[i].cooldowns[&slot];
            if (cd.haste - cur.haste).abs() < 0.01 || cur.ready_at <= now { continue; }
            let left = (cur.ready_at - now.max(cur.started_at)) * (100.0 + cur.haste) / (100.0 + cd.haste);
            let ready = now.max(cur.started_at) + left;
            self.enemies[i].cooldowns.insert(slot, ActiveCooldown { ready_at: ready, haste: cd.haste, ..cur });
            changed = true;
        }
        changed
    }

    pub fn clear(&mut self, i: usize, slot: Slot) {
        if self.enemies.get(i).is_some_and(|e| e.cooldowns.contains_key(&slot)) {
            self.set(i, slot, None);
        }
    }

    pub fn adjust(&mut self, i: usize, slot: Slot, delta: f64) {
        if let Some(cur) = self.enemies.get(i).and_then(|e| e.cooldowns.get(&slot)).copied() {
            self.set(i, slot, Some(ActiveCooldown { ready_at: cur.ready_at + delta, ..cur }));
        }
    }

    /// Applies a haste estimate change (Cosmic Insight ticked, manual haste) to the running timers.
    pub fn recalculate(&mut self, i: usize, now: f64, is_live: bool, data: &GameData, rules: &CooldownRules) {
        let ctx = self.context(now, is_live);
        self.rescale(i, now, ctx, data, rules);
        self.touch_cooldowns();
    }

    pub fn undo(&mut self) -> bool {
        while let Some((i, champ, slot, prev)) = self.undo.pop() {
            let Some(e) = self.enemies.get_mut(i).filter(|e| e.champion_id == champ) else { continue };
            match prev {
                Some(p) => { e.cooldowns.insert(slot, p); }
                None => { e.cooldowns.remove(&slot); }
            }
            self.touch_cooldowns();
            return true;
        }
        false
    }

    pub fn reset_cooldowns(&mut self) {
        for e in &mut self.enemies { e.cooldowns.clear(); }
        self.undo.clear();
        self.touch_cooldowns();
    }

    pub fn remaining(&self, i: usize, slot: Slot, now: f64) -> f64 {
        self.enemies.get(i).and_then(|e| e.cooldowns.get(&slot)).map(|c| (c.ready_at - now).max(0.0)).unwrap_or(0.0)
    }

    /// Drops expired cooldowns; true if anything changed.
    pub fn prune(&mut self, now: f64) -> bool {
        let mut removed = false;
        for e in &mut self.enemies {
            let before = e.cooldowns.len();
            e.cooldowns.retain(|_, c| c.ready_at > now);
            removed |= e.cooldowns.len() != before;
        }
        if removed { self.touch(); }
        removed
    }

    pub fn set_roster(&mut self, enemies: Vec<Enemy>) {
        self.enemies = enemies;
        self.undo.clear();
        self.touch();
    }

    /// Applies a Live Client snapshot: a different set of champions, or the timer running backwards,
    /// means a new match. Returns true if the roster was replaced.
    pub fn apply_live(&mut self, snap: &LiveSnapshot, data: &GameData, rules: &CooldownRules) -> bool {
        self.map_number = snap.map_number;
        let new_game = self.last_game_time.is_some_and(|t| snap.game_time < t - 30.0);
        self.last_game_time = Some(snap.game_time);

        let mut incoming: Vec<Enemy> = snap.enemies.iter().map(|p| live::to_enemy(p, data, &snap.game_mode)).collect();
        live::complete_roles(&mut incoming, data);
        sort_by_role(&mut incoming);
        let ids = |v: &[Enemy]| { let mut x: Vec<String> = v.iter().map(|e| e.champion_id.clone()).collect(); x.sort(); x };
        if !new_game && !self.enemies.is_empty() && incoming.len() > self.enemies.len()
            && self.enemies.iter().all(|e| incoming.iter().any(|x| x.champion_id == e.champion_id)) {
            // the API briefly lost track of your team and listed all ten players: keep the current enemies
            incoming.retain(|x| self.enemies.iter().any(|e| e.champion_id == x.champion_id));
        }
        if new_game || ids(&incoming) != ids(&self.enemies) {
            if !new_game {
                // same match, roster changed (a champion resolved late, Viego possessing someone and back):
                // it's still the same player, so their timers and rune state follow them
                let unmatched_old: Vec<usize> = (0..self.enemies.len()).filter(|&o| !incoming.iter().any(|x| x.champion_id == self.enemies[o].champion_id)).collect();
                let unmatched_new: Vec<usize> = (0..incoming.len()).filter(|&n| !self.enemies.iter().any(|o| o.champion_id == incoming[n].champion_id)).collect();
                for (n, e) in incoming.iter_mut().enumerate() {
                    let same_champ = self.enemies.iter().find(|o| o.champion_id == e.champion_id);
                    let same_player = || {
                        // by Riot ID, or the only champion that changed (no Riot ID in some modes)
                        unmatched_old.iter().map(|&o| &self.enemies[o]).find(|o| !o.riot_id.is_empty() && o.riot_id == e.riot_id)
                            .or_else(|| (unmatched_old.len() == 1 && unmatched_new == [n]).then(|| &self.enemies[unmatched_old[0]]))
                    };
                    let Some(old) = same_champ.or_else(|| { let o = same_player(); if let Some(o) = o { e.role = o.role.clone(); } o }) else { continue };
                    e.cooldowns = old.cooldowns.clone();
                    e.cosmic_insight = old.cosmic_insight;
                    e.runes_known = old.runes_known;
                    if old.runes_known { e.has_inspiration = old.has_inspiration; }
                    e.extra_summoner_haste = old.extra_summoner_haste;
                    e.parked = old.parked.clone();
                }
                sort_by_role(&mut incoming);
            }
            self.set_roster(incoming);
            return true;
        }
        let mut changed = false;
        let mut items_changed = Vec::new();
        let mut swapped: Vec<(String, Slot)> = Vec::new();
        for fresh in incoming {
            if let Some(cur) = self.enemies.iter_mut().find(|e| e.champion_id == fresh.champion_id) {
                changed |= cur.level != fresh.level || cur.item_ids != fresh.item_ids || cur.role != fresh.role;
                if cur.item_ids != fresh.item_ids { items_changed.push(fresh.champion_id.clone()); }
                cur.level = fresh.level;
                cur.item_ids = fresh.item_ids;
                cur.spellbook = fresh.spellbook;
                for (slot, new) in [(Slot::Spell1, fresh.spell1_id), (Slot::Spell2, fresh.spell2_id)] {
                    if new.is_none() || cur.spell_id(slot) == new.as_deref() { continue; }
                    if let Some(note) = swap_spell(cur, slot, new.unwrap(), snap.game_time, data) {
                        swapped.push((cur.champion_id.clone(), slot));
                        self.note = Some(note);
                    }
                }
                if !cur.runes_known { cur.has_inspiration = fresh.has_inspiration; }
                cur.riot_id = fresh.riot_id;
                cur.role = fresh.role;
            }
        }
        // a role can arrive a moment after the champion: keep rows in lane order
        let before: Vec<String> = self.enemies.iter().map(|e| e.champion_id.clone()).collect();
        sort_by_role(&mut self.enemies);
        if self.enemies.iter().map(|e| &e.champion_id).ne(before.iter()) { self.undo.clear(); changed = true; }
        if !swapped.is_empty() {
            // an undo must not put the old spell's timer on the new spell
            self.undo.retain(|(_, champ, slot, _)| !swapped.iter().any(|(c, s)| c == champ && s == slot));
            self.touch_cooldowns();
        }
        // boots bought (or sold) while a spell is cooling down change the time left on it
        let ctx = GameContext { game_time: snap.game_time, is_live: true, map_number: if snap.map_number == 0 { 11 } else { snap.map_number } };
        let mut timers = false;
        for id in items_changed {
            if let Some(i) = self.enemies.iter().position(|e| e.champion_id == id) { timers |= self.rescale(i, snap.game_time, ctx, data, rules); }
        }
        if timers { self.touch_cooldowns(); } else if changed { self.touch(); }
        false
    }

    fn set(&mut self, i: usize, slot: Slot, value: Option<ActiveCooldown>) {
        let e = &mut self.enemies[i];
        let prev = e.cooldowns.get(&slot).copied();
        self.undo.push((i, e.champion_id.clone(), slot, prev));
        if self.undo.len() > 100 { self.undo.remove(0); }
        match value {
            Some(v) => { e.cooldowns.insert(slot, v); }
            None => { e.cooldowns.remove(&slot); }
        }
        self.touch_cooldowns();
    }
}

/// The spell in `slot` changed mid-game (Unsealed Spellbook). The outgoing spell's timer keeps running in
/// the background, as it does in game; the incoming spell starts ready (the game gives it 5 s) or gets its
/// own running timer back. When a swapped-in spell was just used, the slot returns to its original spell
/// with at least 10 s left. Returns a note for the UI.
pub fn swap_spell(e: &mut Enemy, slot: Slot, new: String, now: f64, data: &GameData) -> Option<String> {
    let old = e.spell_id(slot).map(str::to_string);
    if old.as_deref() == Some(new.as_str()) || slot == Slot::Quest { return None; }
    let outgoing = e.cooldowns.remove(&slot);
    let just_used = outgoing.is_some_and(|c| c.ready_at > now && now - c.started_at < 15.0);
    if let (Some(id), Some(c)) = (&old, outgoing) {
        if c.ready_at > now { e.parked.insert(id.clone(), c); }
    }
    e.parked.retain(|_, c| c.ready_at > now);
    if let Some(mut c) = e.parked.remove(&new) {
        if just_used && c.ready_at < now + 10.0 { c.ready_at = now + 10.0; }
        e.cooldowns.insert(slot, c);
    }
    match slot { Slot::Spell1 => e.spell1_id = Some(new.clone()), _ => e.spell2_id = Some(new.clone()) }
    let name = |id: &str| data.find_spell(Some(id)).map(|s| s.name.clone()).unwrap_or_else(|| id.to_string());
    Some(match old {
        Some(o) => format!("{} swapped {} for {}", e.name, name(&o), name(&new)),
        None => format!("{} now has {}", e.name, name(&new)),
    })
}

/// Lane order for the overlay rows: Top, Jg, Mid, ADC, Sup; enemies without a known role keep their order at the end.
pub fn sort_by_role(enemies: &mut [Enemy]) {
    const ORDER: [&str; 5] = ["Top", "Jg", "Mid", "ADC", "Sup"];
    enemies.sort_by_key(|e| e.role.as_deref().and_then(|r| ORDER.iter().position(|o| *o == r)).unwrap_or(ORDER.len()));
}

#[cfg(test)]
pub fn test_enemy(champ: &str, level: i32, items: &[i64]) -> Enemy {
    let d = crate::data::GameData::embedded();
    Enemy {
        champion_id: champ.to_string(),
        name: d.find_champion(champ).map(|c| c.name.clone()).unwrap_or_else(|| champ.to_string()),
        level,
        item_ids: items.to_vec(),
        spell1_id: Some("SummonerFlash".into()),
        spell2_id: Some("SummonerBarrier".into()),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spellbook_swaps_keep_each_spells_own_timer() {
        let d = GameData::embedded();
        let r = CooldownRules::default();
        let mut t = Tracker::default();
        let mut lucian = test_enemy("Lucian", 9, &[]);
        lucian.spellbook = true; // Flash + Barrier
        t.set_roster(vec![lucian]);
        assert!(t.register(0, Slot::Spell2, 0.0, 600.0, true, &d, &r)); // Barrier used at 10:00
        let barrier_ready = t.enemies[0].cooldowns[&Slot::Spell2].ready_at;
        // swaps Barrier for Ghost at 10:30: Ghost starts ready, Barrier keeps cooling down in the background
        let note = swap_spell(&mut t.enemies[0], Slot::Spell2, "SummonerHaste".into(), 630.0, &d).unwrap();
        assert!(note.contains("Barrier") && note.contains("Ghost"), "{note}");
        assert_eq!(t.enemies[0].spell2_id.as_deref(), Some("SummonerHaste"));
        assert!(!t.enemies[0].cooldowns.contains_key(&Slot::Spell2));
        assert_eq!(t.enemies[0].parked["SummonerBarrier"].ready_at, barrier_ready);
        // Ghost used at 11:00; the slot goes back to Barrier with its own timer
        assert!(t.register(0, Slot::Spell2, 0.0, 660.0, true, &d, &r));
        swap_spell(&mut t.enemies[0], Slot::Spell2, "SummonerBarrier".into(), 662.0, &d).unwrap();
        assert_eq!(t.enemies[0].cooldowns[&Slot::Spell2].ready_at, barrier_ready);
        assert!(!t.enemies[0].parked.contains_key("SummonerBarrier"));
        // Flash's timer is untouched, and a swap back after Barrier is up again gives it at least 10 s
        let mut naut = test_enemy("Nautilus", 9, &[]);
        naut.spellbook = true;
        t.set_roster(vec![naut]);
        t.register(0, Slot::Spell2, 0.0, 600.0, true, &d, &r);
        swap_spell(&mut t.enemies[0], Slot::Spell2, "SummonerDot".into(), 610.0, &d);
        t.register(0, Slot::Spell2, 0.0, 1000.0, true, &d, &r); // Ignite used long after Barrier came back
        swap_spell(&mut t.enemies[0], Slot::Spell2, "SummonerBarrier".into(), 1001.0, &d);
        assert!(t.enemies[0].cooldowns.get(&Slot::Spell2).is_none(), "Barrier was ready before the swap back");
        assert!(swap_spell(&mut t.enemies[0], Slot::Spell2, "SummonerBarrier".into(), 1002.0, &d).is_none());
    }

    #[test]
    fn live_data_picks_up_a_swap() {
        let d = GameData::embedded();
        let r = CooldownRules::default();
        let mut t = Tracker::default();
        let player = |s2: &str| crate::live::LivePlayer {
            champion_raw: "game_character_displayname_Lucian".into(), champion_name: "Lucian".into(), team: "CHAOS".into(),
            riot_id: "Foe#NA1".into(), position: "BOTTOM".into(), level: 9, item_ids: vec![],
            spell1_raw: "GeneratedTip_SummonerSpell_SummonerFlash_DisplayName".into(), spell1_name: "Flash".into(),
            spell2_raw: format!("GeneratedTip_SummonerSpell_{s2}_DisplayName"), spell2_name: String::new(),
            has_inspiration: true, keystone: 8360,
        };
        let snap = |time: f64, s2: &str| LiveSnapshot { game_time: time, game_mode: "CLASSIC".into(), map_number: 11, enemies: vec![player(s2)], me: String::new() };
        t.apply_live(&snap(600.0, "SummonerBarrier"), &d, &r);
        assert!(t.enemies[0].spellbook);
        t.register(0, Slot::Spell2, 0.0, 600.0, true, &d, &r);
        let rev = t.cooldown_revision;
        assert!(!t.apply_live(&snap(630.0, "SummonerHaste"), &d, &r));
        assert_eq!(t.enemies[0].spell2_id.as_deref(), Some("SummonerHaste"));
        assert!(t.enemies[0].cooldowns.get(&Slot::Spell2).is_none());
        assert!(t.note.as_deref().is_some_and(|n| n.contains("Ghost")));
        assert!(t.cooldown_revision > rev);
    }

    #[test]
    fn only_cooldown_edits_trigger_auto_copy() {
        let d = GameData::embedded();
        let r = CooldownRules::default();
        let mut t = Tracker::default();
        t.set_roster(vec![test_enemy("Lucian", 6, &[])]);
        let start = t.cooldown_revision;
        // live data refresh (level up, new item) and timers running out must not overwrite the clipboard
        t.enemies[0].level = 7;
        t.touch();
        t.register(0, Slot::Spell1, 0.0, 100.0, true, &d, &r);
        let after_register = t.cooldown_revision;
        assert_eq!(after_register, start + 1);
        assert!(t.prune(1000.0));
        assert_eq!(t.cooldown_revision, after_register);
        t.register(0, Slot::Spell1, 0.0, 1000.0, true, &d, &r);
        t.undo();
        t.reset_cooldowns();
        assert_eq!(t.cooldown_revision, after_register + 3);
    }

    #[test]
    fn rows_are_in_lane_order() {
        let mut v: Vec<Enemy> = [("Vi", Some("Jg")), ("KogMaw", Some("ADC")), ("Maokai", Some("Top")), ("Malphite", Some("Mid")), ("Milio", Some("Sup")), ("Teemo", None)]
            .into_iter().map(|(c, r)| { let mut e = test_enemy(c, 1, &[]); e.role = r.map(String::from); e }).collect();
        v.rotate_left(5); // unknown role first
        sort_by_role(&mut v);
        let order: Vec<&str> = v.iter().map(|e| e.champion_id.as_str()).collect();
        assert_eq!(order, ["Maokai", "Vi", "Malphite", "KogMaw", "Milio", "Teemo"]);
    }

    #[test]
    fn register_undo_adjust_recalculate() {
        let d = GameData::embedded();
        let r = CooldownRules::default();
        let mut t = Tracker::default();
        t.set_roster(vec![test_enemy("Lucian", 6, &[])]);
        let now = 600.0;
        assert!(t.register(0, Slot::Spell1, 0.0, now, true, &d, &r));
        assert!((t.remaining(0, Slot::Spell1, now) - 300.0).abs() < 0.01);
        t.adjust(0, Slot::Spell1, -5.0);
        assert!((t.remaining(0, Slot::Spell1, now) - 295.0).abs() < 0.01);
        assert!(t.undo());
        assert!((t.remaining(0, Slot::Spell1, now) - 300.0).abs() < 0.01);
        t.enemies[0].cosmic_insight = true;
        t.recalculate(0, now, true, &d, &r);
        assert!((t.remaining(0, Slot::Spell1, now) - 254.24).abs() < 0.01);
        t.clear(0, Slot::Spell1);
        assert_eq!(t.remaining(0, Slot::Spell1, now), 0.0);
        assert!(t.undo());
        assert!(t.remaining(0, Slot::Spell1, now) > 0.0);
        assert!(t.register(0, Slot::Spell1, 10.0, now + 10.0, true, &d, &r));
        assert!((t.remaining(0, Slot::Spell1, now + 10.0) - 244.24).abs() < 0.01);
        assert!(t.prune(now + 400.0));
        assert!(t.enemies[0].cooldowns.is_empty());
    }

    #[test]
    fn a_glitched_poll_does_not_clear_cooldowns() {
        let d = GameData::embedded();
        let r = CooldownRules::default();
        let p = |c: &str, team: &str| live::LivePlayer { champion_raw: format!("game_character_displayname_{c}"), champion_name: c.into(), team: team.into(),
            position: String::new(), level: 6, item_ids: vec![], spell1_raw: String::new(), spell1_name: "Flash".into(), spell2_raw: String::new(),
            spell2_name: "Heal".into(), has_inspiration: false, keystone: 0, riot_id: String::new() };
        let snap = |enemies: Vec<live::LivePlayer>, t: f64| LiveSnapshot { game_time: t, game_mode: "CLASSIC".into(), map_number: 11, enemies, me: String::new() };
        let mut t = Tracker::default();
        t.apply_live_default(&snap(vec![p("Diana", "CHAOS"), p("Vayne", "CHAOS")], 1000.0), &d);
        assert!(t.register(0, Slot::Spell1, 0.0, 1000.0, true, &d, &r));
        assert!(t.register(1, Slot::Spell1, 0.0, 1010.0, true, &d, &r));
        // one poll lists everyone (your team not found)
        t.apply_live_default(&snap(vec![p("Diana", "CHAOS"), p("Vayne", "CHAOS"), p("Ahri", "ORDER"), p("Jinx", "ORDER")], 1012.0), &d);
        assert_eq!(t.enemies.len(), 2);
        // a late champion change in the same game keeps the others' timers
        t.apply_live_default(&snap(vec![p("Diana", "CHAOS"), p("Garen", "CHAOS")], 1014.0), &d);
        let diana = t.enemies.iter().position(|e| e.champion_id == "Diana").unwrap();
        assert!(t.remaining(diana, Slot::Spell1, 1014.0) > 200.0);
    }

    #[test]
    fn viego_possession_keeps_the_timer() {
        // the Live Client API lists Viego as the champion he's possessing, then as Viego again
        let d = GameData::embedded();
        let r = CooldownRules::default();
        let p = |c: &str, id: &str| live::LivePlayer { champion_raw: format!("game_character_displayname_{c}"), champion_name: c.into(), team: "CHAOS".into(),
            position: String::new(), level: 9, item_ids: vec![], spell1_raw: String::new(), spell1_name: "Flash".into(), spell2_raw: String::new(),
            spell2_name: "Smite".into(), has_inspiration: false, keystone: 0, riot_id: id.into() };
        let snap = |enemies: Vec<live::LivePlayer>, t: f64| LiveSnapshot { game_time: t, game_mode: "CLASSIC".into(), map_number: 11, enemies, me: String::new() };
        for ids in [("V#1", "L#1"), ("", "")] {
            let mut t = Tracker::default();
            t.apply_live_default(&snap(vec![p("Lux", ids.1), p("Viego", ids.0)], 800.0), &d);
            t.apply_live_default(&snap(vec![p("Lux", ids.1), p("Morgana", ids.0)], 874.0), &d);
            // "Morgana used Flash" while possessed
            let m = t.enemies.iter().position(|e| e.champion_id == "Morgana").unwrap();
            assert!(t.register(m, Slot::Spell1, 0.0, 875.0, true, &d, &r));
            t.apply_live_default(&snap(vec![p("Lux", ids.1), p("Viego", ids.0)], 879.0), &d);
            let v = t.enemies.iter().position(|e| e.champion_id == "Viego").unwrap();
            assert!((t.remaining(v, Slot::Spell1, 879.0) - 296.0).abs() < 0.5, "riot ids {ids:?}");
        }
    }

    impl Tracker {
        fn apply_live_default(&mut self, snap: &LiveSnapshot, data: &GameData) -> bool { self.apply_live(snap, data, &CooldownRules::default()) }
    }

    #[test]
    fn early_repeat_flash_means_cosmic_insight() {
        let d = GameData::embedded();
        let r = CooldownRules::default();
        let mut t = Tracker::default();
        let mut e = test_enemy("Diana", 9, &[]);
        e.has_inspiration = true;
        t.set_roster(vec![e]);
        assert!(t.register(0, Slot::Spell1, 0.0, 100.0, true, &d, &r)); // Flash, 300 s
        // used again 256 s later: impossible without haste, matches 300 * 100 / 118 = 254 s
        assert!(t.register(0, Slot::Spell1, 0.0, 356.0, true, &d, &r));
        assert!(t.enemies[0].cosmic_insight);
        assert!(t.note.is_some());
        assert!((t.remaining(0, Slot::Spell1, 356.0) - 254.24).abs() < 0.05);

        // far too early (a misclick or a missed use): no guess
        let mut t2 = Tracker::default();
        let mut e2 = test_enemy("Diana", 9, &[]);
        e2.has_inspiration = true;
        t2.set_roster(vec![e2]);
        t2.register(0, Slot::Spell1, 0.0, 100.0, true, &d, &r);
        t2.register(0, Slot::Spell1, 0.0, 200.0, true, &d, &r);
        assert!(!t2.enemies[0].cosmic_insight);

        // no Inspiration tree: Cosmic Insight is impossible
        let mut t3 = Tracker::default();
        t3.set_roster(vec![test_enemy("Diana", 9, &[])]);
        t3.register(0, Slot::Spell1, 0.0, 100.0, true, &d, &r);
        t3.register(0, Slot::Spell1, 0.0, 356.0, true, &d, &r);
        assert!(!t3.enemies[0].cosmic_insight);
    }

    #[test]
    fn a_repeat_ping_mid_cooldown_is_not_cosmic_insight() {
        // Flash pinged at the start of a fight, pinged again ~2 minutes later (after a death, before a respawn):
        // far too soon for any haste, so no Cosmic Insight, and the chat filter keeps the first timer
        let d = GameData::embedded();
        let r = CooldownRules::default();
        let mut t = Tracker::default();
        let mut e = test_enemy("Diana", 9, &[]);
        e.has_inspiration = true;
        t.set_roster(vec![e]);
        t.register(0, Slot::Spell1, 7.0, 600.0, true, &d, &r); // ready at 893
        for later in [60.0, 120.0, 150.0, 200.0, 240.0] {
            assert!(!t.cosmic_insight_explains(0, Slot::Spell1, 600.0 + later, &r), "{later}");
            assert!(t.remaining(0, Slot::Spell1, 600.0 + later) > 15.0, "{later}"); // so chat rejects it
        }
        // only a use that Cosmic Insight's 254 s cooldown allows counts as one
        assert!(t.cosmic_insight_explains(0, Slot::Spell1, 593.0 + 254.0, &r));
        assert!(!t.enemies[0].cosmic_insight);
    }
    #[test]
    fn boots_bought_mid_cooldown_shorten_it() {
        let d = GameData::embedded();
        let r = CooldownRules::default();
        let p = |items: Vec<i64>| live::LivePlayer { champion_raw: "game_character_displayname_Diana".into(), champion_name: "Diana".into(), team: "CHAOS".into(),
            position: String::new(), level: 9, item_ids: items, spell1_raw: String::new(), spell1_name: "Flash".into(), spell2_raw: String::new(),
            spell2_name: "Ignite".into(), has_inspiration: false, keystone: 0, riot_id: String::new() };
        let snap = |items: Vec<i64>, t: f64| LiveSnapshot { game_time: t, game_mode: "CLASSIC".into(), map_number: 11, enemies: vec![p(items)], me: String::new() };
        let mut t = Tracker::default();
        t.apply_live(&snap(vec![], 100.0), &d, &r);
        t.register(0, Slot::Spell1, 0.0, 100.0, true, &d, &r); // 300 s, ready at 400
        // Ionian Boots (+10 haste) at 200: 200 s left becomes 200 * 100 / 110 = 181.8 s
        t.apply_live(&snap(vec![3158], 200.0), &d, &r);
        assert!((t.remaining(0, Slot::Spell1, 200.0) - 181.82).abs() < 0.05);
        // the next Flash gets the boots from the start
        t.register(0, Slot::Spell1, 0.0, 400.0, true, &d, &r);
        assert!((t.remaining(0, Slot::Spell1, 400.0) - 272.73).abs() < 0.05);
    }

    #[test]
    fn top_laners_without_teleport_get_a_quest_teleport() {
        let d = GameData::embedded();
        let r = CooldownRules::default();
        let mut garen = test_enemy("Garen", 9, &[]);
        garen.role = Some("Top".into());
        garen.spell2_id = Some("SummonerDot".into());
        let mut shen = test_enemy("Shen", 9, &[]);
        shen.role = Some("Top".into());
        shen.spell2_id = Some("SummonerTeleport".into());
        let mut mid = test_enemy("Ahri", 9, &[]);
        mid.role = Some("Mid".into());
        assert!(garen.has_quest_teleport() && !shen.has_quest_teleport() && !mid.has_quest_teleport());
        let mut t = Tracker::default();
        t.set_roster(vec![garen, shen]);
        assert!(t.register(0, Slot::Quest, 0.0, 900.0, true, &d, &r));
        assert!((t.remaining(0, Slot::Quest, 900.0) - (420.0 + r.teleport_start_delay)).abs() < 0.01);
        assert!(!t.register(1, Slot::Quest, 0.0, 900.0, true, &d, &r));
    }
}
