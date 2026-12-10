//! Combat et armes, vérifiés par le serveur.
//!
//! Le client ne fait que dire « j'ai tiré sur X ». Le serveur sait quelles
//! armes le joueur possède (seul un script peut en donner), contrôle la
//! cadence, le chargeur, le rechargement, la portée et la position de la
//! cible, puis calcule lui-même les dégâts. Un client modifié ne peut donc
//! ni se donner d'arme, ni tirer plus vite, ni infliger plus de dégâts, ni
//! toucher quelqu'un hors de portée.

use leonx_protocol::{Vec3, WeaponSlot};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant};

/// Arme à mains nues : toujours possédée.
pub const UNARMED: &str = "unarmed";
/// Marge sur la cadence et le rechargement (latence, gigue réseau).
const TIMING_TOLERANCE: f64 = 0.75;
/// Fenêtre de comptage des tirs refusés.
const INVALID_WINDOW: Duration = Duration::from_secs(60);

/// Caractéristiques d'une arme.
#[derive(Deserialize, Serialize, Debug, Clone, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct WeaponDef {
    /// Dégâts d'un tir (avant tête et armure).
    pub damage: u16,
    /// Portée en mètres.
    pub range: f32,
    /// Délai minimal entre deux tirs, en millisecondes.
    pub fire_ms: u32,
    /// Taille du chargeur ; 0 = arme de mêlée (pas de munitions).
    #[serde(default)]
    pub clip: u16,
    #[serde(default)]
    pub reload_ms: u32,
    /// Multiplicateur des tirs à la tête.
    #[serde(default = "one")]
    pub headshot: f32,
}

fn one() -> f32 {
    1.0
}

impl WeaponDef {
    pub fn is_melee(&self) -> bool {
        self.clip == 0
    }

    pub fn damage(&self, headshot: bool) -> u16 {
        if headshot && !self.is_melee() {
            (self.damage as f32 * self.headshot.max(1.0)).round().min(u16::MAX as f32) as u16
        } else {
            self.damage
        }
    }
}

const fn def(damage: u16, range: f32, fire_ms: u32, clip: u16, reload_ms: u32, headshot: f32) -> WeaponDef {
    WeaponDef { damage, range, fire_ms, clip, reload_ms, headshot }
}

/// Armes connues par défaut (remplaçables dans `[combat.weapons]`).
pub fn default_weapons() -> BTreeMap<String, WeaponDef> {
    [
        (UNARMED, def(15, 2.0, 500, 0, 0, 1.0)),
        ("knife", def(40, 2.5, 600, 0, 0, 1.0)),
        ("bat", def(30, 2.5, 700, 0, 0, 1.0)),
        ("pistol", def(26, 50.0, 250, 12, 1500, 2.0)),
        ("smg", def(22, 60.0, 90, 30, 2000, 1.5)),
        ("carbine", def(32, 150.0, 120, 30, 2200, 2.0)),
        ("shotgun", def(80, 20.0, 900, 8, 3000, 1.2)),
        ("sniper", def(100, 500.0, 1500, 5, 3500, 3.0)),
    ]
    .into_iter()
    .map(|(n, d)| (n.to_string(), d))
    .collect()
}

#[derive(Deserialize, Debug, Clone)]
#[serde(default, deny_unknown_fields)]
pub struct CombatConfig {
    /// Les joueurs peuvent se blesser entre eux.
    pub pvp: bool,
    pub player_health: u16,
    pub max_armor: u16,
    /// Munitions de réserve maximales par arme.
    pub max_ammo: u32,
    /// Écart accepté (m) entre le point d'impact annoncé et la position de la
    /// cible connue du serveur, et en plus de la portée.
    pub hit_tolerance: f32,
    /// Tirs refusés (cadence, arme non possédée, hors de portée…) par minute
    /// avant expulsion.
    pub max_invalid_shots: u32,
    /// Alerte si la part de tirs à la tête dépasse ce ratio…
    pub headshot_alert_ratio: f32,
    /// …après au moins ce nombre de touches.
    pub headshot_alert_min_hits: u32,
    /// Armes ajoutées ou modifiées (s'ajoutent aux armes par défaut).
    pub weapons: BTreeMap<String, WeaponDef>,
}

impl Default for CombatConfig {
    fn default() -> Self {
        Self {
            pvp: true,
            player_health: 200,
            max_armor: 100,
            max_ammo: 999,
            hit_tolerance: 3.0,
            max_invalid_shots: 30,
            headshot_alert_ratio: 0.8,
            headshot_alert_min_hits: 20,
            weapons: BTreeMap::new(),
        }
    }
}

impl CombatConfig {
    pub fn weapon(&self, name: &str) -> Option<WeaponDef> {
        self.weapons.get(name).cloned().or_else(|| default_weapons().remove(name))
    }

    pub fn weapon_names(&self) -> Vec<String> {
        let mut all = default_weapons();
        all.extend(self.weapons.clone());
        all.into_keys().collect()
    }
}

/// Pourquoi un tir est refusé.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FireError {
    Dead,
    NotOwned,
    TooFast,
    Reloading,
    Empty,
}

impl FireError {
    /// Refus qu'un client honnête ne provoque pas (ou très rarement).
    pub fn suspicious(self) -> bool {
        matches!(self, FireError::NotOwned | FireError::TooFast | FireError::Reloading)
    }

    pub fn describe(self) -> &'static str {
        match self {
            FireError::Dead => "joueur mort",
            FireError::NotOwned => "arme non possédée",
            FireError::TooFast => "cadence de tir impossible",
            FireError::Reloading => "rechargement en cours",
            FireError::Empty => "chargeur vide",
        }
    }
}

/// Armes d'un joueur, et ce qui sert à repérer la triche.
#[derive(Debug, Clone)]
pub struct Loadout {
    weapons: BTreeMap<String, (u16, u32)>, // nom → (chargeur, réserve)
    current: String,
    last_shot: Option<Instant>,
    reload_until: Option<Instant>,
    invalid: VecDeque<Instant>,
    hits: u32,
    headshots: u32,
    alerted: bool,
}

impl Default for Loadout {
    fn default() -> Self {
        Self {
            weapons: BTreeMap::from([(UNARMED.to_string(), (0, 0))]),
            current: UNARMED.into(),
            last_shot: None,
            reload_until: None,
            invalid: VecDeque::new(),
            hits: 0,
            headshots: 0,
            alerted: false,
        }
    }
}

impl Loadout {
    pub fn current(&self) -> &str {
        &self.current
    }

    pub fn has(&self, name: &str) -> bool {
        self.weapons.contains_key(name)
    }

    pub fn slots(&self) -> Vec<WeaponSlot> {
        self.weapons.iter().map(|(n, &(clip, ammo))| WeaponSlot { name: n.clone(), clip, ammo }).collect()
    }

    /// Donne une arme (ou des munitions pour une arme déjà possédée). Le
    /// chargeur se remplit d'abord.
    pub fn give(&mut self, name: &str, def: &WeaponDef, ammo: u32, max_ammo: u32) {
        let slot = self.weapons.entry(name.to_string()).or_insert((0, 0));
        if def.is_melee() {
            return;
        }
        let total = (slot.0 as u64 + slot.1 as u64 + ammo as u64).min(max_ammo as u64 + def.clip as u64);
        let clip = total.min(def.clip as u64);
        *slot = (clip as u16, (total - clip) as u32);
    }

    /// Retire une arme ; renvoie `true` si le joueur l'avait.
    pub fn remove(&mut self, name: &str) -> bool {
        if name == UNARMED {
            return false;
        }
        let had = self.weapons.remove(name).is_some();
        if self.current == name {
            self.current = UNARMED.into();
            self.reload_until = None;
        }
        had
    }

    pub fn clear(&mut self) {
        self.weapons.retain(|n, _| n == UNARMED);
        self.current = UNARMED.into();
        self.reload_until = None;
    }

    pub fn select(&mut self, name: &str) -> bool {
        if !self.has(name) {
            return false;
        }
        if self.current != name {
            self.current = name.to_string();
            self.reload_until = None;
        }
        true
    }

    /// Tir avec l'arme en main : vérifie la cadence et les munitions, puis en consomme une.
    pub fn try_fire(&mut self, def: &WeaponDef, now: Instant) -> Result<(), FireError> {
        let slot = self.weapons.get_mut(&self.current).ok_or(FireError::NotOwned)?;
        if let Some(until) = self.reload_until {
            let started = until - Duration::from_millis(def.reload_ms as u64);
            let min = Duration::from_secs_f64(def.reload_ms as f64 / 1000.0 * TIMING_TOLERANCE);
            if now < started + min {
                return Err(FireError::Reloading);
            }
            self.reload_until = None;
        }
        if let Some(last) = self.last_shot {
            let min = Duration::from_secs_f64(def.fire_ms as f64 / 1000.0 * TIMING_TOLERANCE);
            if now.saturating_duration_since(last) < min {
                return Err(FireError::TooFast);
            }
        }
        if !def.is_melee() {
            if slot.0 == 0 {
                return Err(FireError::Empty);
            }
            slot.0 -= 1;
        }
        self.last_shot = Some(now);
        Ok(())
    }

    /// Recharge l'arme en main. Renvoie `false` s'il n'y a rien à faire.
    pub fn reload(&mut self, def: &WeaponDef, now: Instant) -> bool {
        let Some(slot) = self.weapons.get_mut(&self.current) else { return false };
        if def.is_melee() || slot.0 >= def.clip || slot.1 == 0 || self.reload_until.is_some_and(|t| now < t) {
            return false;
        }
        let moved = (def.clip - slot.0).min(slot.1.min(u16::MAX as u32) as u16);
        slot.0 += moved;
        slot.1 -= moved as u32;
        self.reload_until = Some(now + Duration::from_millis(def.reload_ms as u64));
        true
    }

    /// Note un tir refusé ; renvoie le nombre de refus sur la dernière minute.
    pub fn record_invalid(&mut self, now: Instant) -> u32 {
        while self.invalid.front().is_some_and(|&t| now.saturating_duration_since(t) > INVALID_WINDOW) {
            self.invalid.pop_front();
        }
        self.invalid.push_back(now);
        self.invalid.len() as u32
    }

    /// Note une touche ; renvoie `Some(ratio)` la première fois que la part
    /// de tirs à la tête devient suspecte.
    pub fn record_hit(&mut self, headshot: bool, cfg: &CombatConfig) -> Option<f32> {
        self.hits += 1;
        if headshot {
            self.headshots += 1;
        }
        let ratio = self.headshots as f32 / self.hits as f32;
        if !self.alerted && self.hits >= cfg.headshot_alert_min_hits && ratio >= cfg.headshot_alert_ratio {
            self.alerted = true;
            return Some(ratio);
        }
        None
    }
}

/// Un tir peut-il avoir touché une cible dont le serveur connaît la position ?
pub fn validate_hit(def: &WeaponDef, shooter: Vec3, target: Vec3, hit: Vec3, tolerance: f32) -> Result<(), String> {
    if !hit.is_finite() {
        return Err("point d'impact invalide".into());
    }
    let dist = shooter.distance(target);
    if dist > def.range + tolerance {
        return Err(format!("cible hors de portée ({dist:.0} m, portée {:.0} m)", def.range));
    }
    let off = hit.distance(target);
    if off > tolerance {
        return Err(format!("impact à {off:.1} m de la cible"));
    }
    Ok(())
}

/// Applique des dégâts : l'armure encaisse d'abord. Renvoie (santé, armure).
pub fn apply_damage(health: u16, armor: u16, damage: u16) -> (u16, u16) {
    let absorbed = armor.min(damage);
    (health.saturating_sub(damage - absorbed), armor - absorbed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pistol() -> WeaponDef {
        default_weapons().remove("pistol").unwrap()
    }

    #[test]
    fn weapons_must_be_given_and_respect_fire_rate() {
        let now = Instant::now();
        let mut l = Loadout::default();
        assert!(!l.select("pistol"), "arme jamais donnée");
        assert_eq!(l.current(), UNARMED);
        l.give("pistol", &pistol(), 20, 999);
        assert!(l.select("pistol"));
        assert_eq!(l.slots().iter().find(|s| s.name == "pistol").map(|s| (s.clip, s.ammo)), Some((12, 8)));

        assert_eq!(l.try_fire(&pistol(), now), Ok(()));
        assert_eq!(l.try_fire(&pistol(), now + Duration::from_millis(50)), Err(FireError::TooFast));
        assert_eq!(l.try_fire(&pistol(), now + Duration::from_millis(200)), Ok(()), "tolérance de 25 %");
        assert!(FireError::TooFast.suspicious() && !FireError::Empty.suspicious());
    }

    #[test]
    fn ammo_and_reload() {
        let mut now = Instant::now();
        let mut l = Loadout::default();
        l.give("pistol", &pistol(), 14, 999);
        l.select("pistol");
        for _ in 0..12 {
            assert_eq!(l.try_fire(&pistol(), now), Ok(()));
            now += Duration::from_millis(300);
        }
        assert_eq!(l.try_fire(&pistol(), now), Err(FireError::Empty));
        assert!(l.reload(&pistol(), now));
        assert!(!l.reload(&pistol(), now), "déjà en cours");
        assert_eq!(l.try_fire(&pistol(), now + Duration::from_millis(500)), Err(FireError::Reloading));
        now += Duration::from_millis(1500);
        assert_eq!(l.try_fire(&pistol(), now), Ok(()));
        assert_eq!(l.slots().iter().find(|s| s.name == "pistol").map(|s| (s.clip, s.ammo)), Some((1, 0)));

        // Plafond de munitions, mêlée sans munitions, retrait.
        l.give("pistol", &pistol(), 100_000, 50);
        assert_eq!(l.slots().iter().find(|s| s.name == "pistol").map(|s| s.ammo), Some(50));
        let knife = default_weapons().remove("knife").unwrap();
        l.give("knife", &knife, 30, 999);
        assert!(l.select("knife"));
        assert_eq!(l.try_fire(&knife, now + Duration::from_secs(1)), Ok(()));
        assert!(l.remove("knife"));
        assert_eq!(l.current(), UNARMED);
        assert!(!l.remove(UNARMED));
    }

    #[test]
    fn hits_are_checked_against_server_positions() {
        let p = pistol();
        let me = Vec3::default();
        let target = Vec3::new(30.0, 0.0, 0.0);
        assert!(validate_hit(&p, me, target, Vec3::new(30.5, 0.2, 0.8), 3.0).is_ok());
        assert!(validate_hit(&p, me, Vec3::new(80.0, 0.0, 0.0), Vec3::new(80.0, 0.0, 0.0), 3.0).is_err(), "portée");
        assert!(validate_hit(&p, me, target, Vec3::new(10.0, 0.0, 0.0), 3.0).is_err(), "impact ailleurs");
        assert!(validate_hit(&p, me, target, Vec3::new(f32::NAN, 0.0, 0.0), 3.0).is_err());
    }

    #[test]
    fn damage_armor_and_headshots() {
        assert_eq!(pistol().damage(true), 52);
        assert_eq!(default_weapons()["knife"].damage(true), 40, "pas de tête en mêlée");
        assert_eq!(apply_damage(200, 30, 52), (178, 0));
        assert_eq!(apply_damage(200, 100, 52), (200, 48));
        assert_eq!(apply_damage(10, 0, 52), (0, 0));

        let cfg = CombatConfig::default();
        let mut l = Loadout::default();
        let mut alert = None;
        for _ in 0..25 {
            alert = alert.or(l.record_hit(true, &cfg));
        }
        assert_eq!(alert, Some(1.0));
        assert_eq!(l.record_hit(true, &cfg), None, "une seule alerte");

        let now = Instant::now();
        assert_eq!(l.record_invalid(now), 1);
        assert_eq!(l.record_invalid(now + Duration::from_secs(61)), 1, "fenêtre d'une minute");
    }

    #[test]
    fn config_overrides_weapons() {
        let cfg: CombatConfig = toml::from_str(
            "pvp = false\n[weapons.pistol]\ndamage = 10\nrange = 5\nfire_ms = 100\nclip = 6\n[weapons.taser]\ndamage = 1\nrange = 8\nfire_ms = 2000\nclip = 1\nreload_ms = 1000\n",
        )
        .unwrap();
        assert!(!cfg.pvp);
        assert_eq!(cfg.weapon("pistol").unwrap().damage, 10);
        assert_eq!(cfg.weapon("pistol").unwrap().headshot, 1.0);
        assert!(cfg.weapon("taser").is_some() && cfg.weapon("sniper").is_some() && cfg.weapon("rpg").is_none());
        assert!(cfg.weapon_names().contains(&"taser".to_string()));
    }
}
