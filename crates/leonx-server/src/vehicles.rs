//! Dégâts des véhicules, décidés par le serveur.
//!
//! - **Santé** : carrosserie et moteur, tenus par le serveur seul. Carrosserie
//!   à 0 : le véhicule est détruit et explose. Moteur à 0 : il n'avance plus
//!   qu'au pas (vitesse bornée par le serveur).
//! - **Tirs** : vérifiés comme ceux sur les joueurs (voir `combat`).
//! - **Chocs** : déduits par le serveur des positions du conducteur. Une
//!   perte de vitesse brutale (bien plus forte qu'un freinage) abîme le
//!   véhicule et blesse ses occupants. Le client n'annonce aucun dégât : un
//!   tricheur ne peut ni abîmer le véhicule d'un autre, ni réparer le sien.
//! - **Explosions** : seul le serveur en crée (véhicule détruit, script). Un
//!   client n'a aucun moyen d'en déclencher une.

use leonx_protocol::{Vec3, VehicleInfo};
use serde::Deserialize;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// Durée minimale d'un échantillon de vitesse (lisse la gigue du réseau).
const SAMPLE: Duration = Duration::from_millis(200);
/// Au-delà, les positions sont trop espacées (paquets perdus) : on repart de zéro.
const SAMPLE_MAX: Duration = Duration::from_millis(1000);
/// Durée pendant laquelle une vitesse sert de référence pour mesurer un choc.
const WINDOW: Duration = Duration::from_millis(700);

#[derive(Deserialize, Debug, Clone)]
#[serde(default, deny_unknown_fields)]
pub struct VehicleDamageConfig {
    pub enabled: bool,
    pub body_health: u16,
    pub engine_health: u16,
    /// Perte de vitesse (m/s) en moins de 0,7 s à partir de laquelle c'est un choc.
    pub crash_delta_v: f32,
    /// Dégâts au véhicule par m/s au-delà du seuil.
    pub crash_damage: f32,
    /// Seuil (m/s) à partir duquel les occupants sont blessés…
    pub occupant_delta_v: f32,
    /// …et dégâts par m/s au-delà.
    pub occupant_damage: f32,
    /// Vitesse max (m/s) d'un véhicule au moteur détruit.
    pub dead_engine_speed: f32,
    pub explosion_radius: f32,
    /// Dégâts au centre d'une explosion (décroissent jusqu'au bord).
    pub explosion_damage: u16,
    /// Les véhicules encaissent ce multiple des dégâts d'explosion.
    pub explosion_vehicle_factor: f32,
    /// Part des dégâts reçue par le moteur.
    pub engine_share: f32,
}

impl Default for VehicleDamageConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            body_health: 1000,
            engine_health: 1000,
            crash_delta_v: 10.0,
            crash_damage: 25.0,
            occupant_delta_v: 15.0,
            occupant_damage: 8.0,
            dead_engine_speed: 5.0,
            explosion_radius: 8.0,
            explosion_damage: 250,
            explosion_vehicle_factor: 3.0,
            engine_share: 0.5,
        }
    }
}

impl VehicleDamageConfig {
    /// Dégâts au véhicule d'un choc qui passe de `before` à `after` m/s
    /// au-delà du seuil : appliqués au fur et à mesure, et un choc mesuré en
    /// plusieurs fois fait exactement les mêmes dégâts qu'en une seule.
    pub fn crash(&self, before: f32, after: f32) -> u16 {
        let total = |over: f32| (over * self.crash_damage).max(0.0).round();
        (total(after) - total(before)).clamp(0.0, u16::MAX as f32) as u16
    }

    /// Dégâts aux occupants d'un choc complet de `over` m/s au-delà du seuil
    /// (appliqués une fois le choc terminé : un conducteur tué au début du
    /// choc ne doit pas en interrompre la mesure).
    pub fn crash_occupants(&self, over: f32) -> u16 {
        let d = (over + self.crash_delta_v - self.occupant_delta_v).max(0.0) * self.occupant_damage;
        d.round().clamp(0.0, u16::MAX as f32) as u16
    }

    /// Dégâts d'explosion à `distance` mètres du centre (0 au-delà du rayon).
    pub fn explosion_at(&self, radius: f32, damage: u16, distance: f32) -> u16 {
        if radius <= 0.0 || distance > radius {
            return 0;
        }
        (damage as f32 * (1.0 - distance / radius)).round() as u16
    }
}

/// Santé d'un véhicule et suivi de sa vitesse.
#[derive(Debug, Clone)]
pub struct VehicleState {
    pub body: u16,
    pub engine: u16,
    pub max_body: u16,
    pub max_engine: u16,
    pub destroyed: bool,
    /// Ne subit aucun dégât (garage, véhicule d'exposition…).
    pub invincible: bool,
    pub motion: Motion,
}

impl VehicleState {
    pub fn new(cfg: &VehicleDamageConfig) -> Self {
        let (body, engine) = (cfg.body_health.max(1), cfg.engine_health.max(1));
        Self {
            body,
            engine,
            max_body: body,
            max_engine: engine,
            destroyed: false,
            invincible: false,
            motion: Motion::default(),
        }
    }

    pub fn info(&self) -> VehicleInfo {
        VehicleInfo { body: self.body, engine: self.engine, destroyed: self.destroyed }
    }

    pub fn engine_dead(&self) -> bool {
        self.engine == 0
    }

    /// Applique des dégâts. Renvoie `true` si le véhicule vient d'être détruit.
    pub fn damage(&mut self, amount: u16, engine_share: f32) -> bool {
        if self.destroyed || self.invincible || amount == 0 {
            return false;
        }
        self.body = self.body.saturating_sub(amount);
        let to_engine = (amount as f32 * engine_share.clamp(0.0, 1.0)).round() as u16;
        self.engine = self.engine.saturating_sub(to_engine);
        if self.body == 0 {
            self.destroyed = true;
            self.engine = 0;
        }
        self.destroyed
    }

    /// Fixe la santé (script). Carrosserie à 0 : détruit ; au-dessus, réparé.
    /// Renvoie `true` si le véhicule vient d'être détruit.
    pub fn set(&mut self, body: Option<u16>, engine: Option<u16>) -> bool {
        let was = self.destroyed;
        if let Some(b) = body {
            self.body = b.min(self.max_body);
            self.destroyed = self.body == 0;
        }
        if let Some(e) = engine {
            self.engine = e.min(self.max_engine);
        }
        if self.destroyed {
            self.engine = 0;
        }
        self.motion = Motion::default();
        self.destroyed && !was
    }

    pub fn repair(&mut self) {
        self.set(Some(self.max_body), Some(self.max_engine));
    }
}

/// Vitesse d'un véhicule mesurée sur ses positions, pour repérer les chocs.
#[derive(Debug, Clone, Default)]
pub struct Motion {
    reference: Option<(Vec3, Instant)>,
    /// Vitesses récentes (fin de l'échantillon, vitesse).
    samples: VecDeque<(Instant, Vec3)>,
    /// Choc en cours : jusqu'à quand, et perte déjà comptée (un même choc
    /// s'étale sur plusieurs échantillons).
    charged: Option<(Instant, f32)>,
    /// Le choc en cours a déjà été déclaré terminé (voir [`Motion::settled`]).
    settled: bool,
    /// Le dernier échantillon n'a rien ajouté au choc en cours.
    quiet: bool,
}

impl Motion {
    /// Repart de zéro (téléportation, réparation).
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Perte totale (au-delà du seuil) du choc en cours, déjà comptée.
    pub fn episode(&self) -> f32 {
        self.charged.map_or(0.0, |(_, c)| c)
    }

    /// Le choc en cours vient de se terminer (un échantillon n'y a plus rien
    /// ajouté) : renvoie sa perte totale, une seule fois par choc.
    pub fn settled(&mut self) -> Option<f32> {
        match self.charged {
            Some((_, total)) if self.quiet && !self.settled => {
                self.settled = true;
                Some(total)
            }
            _ => None,
        }
    }

    /// Nouvelle position acceptée. Renvoie la perte de vitesse au-delà du
    /// seuil qui n'a pas encore été comptée (0 sans choc).
    pub fn observe(&mut self, pos: Vec3, now: Instant, threshold: f32) -> f32 {
        let Some((ref_pos, ref_time)) = self.reference else {
            self.reference = Some((pos, now));
            return 0.0;
        };
        let elapsed = now.saturating_duration_since(ref_time);
        if elapsed < SAMPLE {
            return 0.0;
        }
        self.reference = Some((pos, now));
        self.quiet = true;
        if self.charged.is_some_and(|(until, _)| now > until) {
            self.charged = None; // choc terminé depuis longtemps
        }
        if elapsed > SAMPLE_MAX {
            self.samples.clear();
            return 0.0;
        }
        let dt = elapsed.as_secs_f32();
        let v = Vec3::new((pos.x - ref_pos.x) / dt, (pos.y - ref_pos.y) / dt, (pos.z - ref_pos.z) / dt);
        while self.samples.front().is_some_and(|(t, _)| now.saturating_duration_since(*t) > WINDOW) {
            self.samples.pop_front();
        }
        // Vitesse la plus élevée de la fenêtre : la perte se mesure à partir d'elle.
        let speed = |v: Vec3| v.distance(Vec3::default());
        let peak = self.samples.iter().copied().max_by(|a, b| speed(a.1).total_cmp(&speed(b.1)));
        self.samples.push_back((now, v));
        let Some((_, peak_v)) = peak else { return 0.0 };
        if speed(v) > speed(peak_v) + 1.0 {
            return 0.0; // accélération : pas un choc
        }
        let over = (v.distance(peak_v) - threshold).max(0.0);
        if over <= 0.0 {
            return 0.0;
        }
        let already = match self.charged {
            Some((_, c)) => c,
            None => {
                self.settled = false; // nouveau choc
                0.0
            }
        };
        // Le choc continue tant que la perte reste mesurable.
        self.charged = Some((now + WINDOW, over.max(already)));
        if over > already {
            self.quiet = false;
            over - already
        } else {
            0.0
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Fait rouler un véhicule à `speeds` (m/s, une valeur par 50 ms, en x).
    /// Renvoie la perte comptée au fil de l'eau et les chocs déclarés terminés.
    fn drive_full(m: &mut Motion, start: Instant, speeds: &[f32]) -> (f32, Vec<f32>) {
        let mut x = 0.0;
        let mut total = 0.0;
        let mut settled = Vec::new();
        for (i, v) in speeds.iter().enumerate() {
            x += v * 0.05;
            total += m.observe(Vec3::new(x, 0.0, 0.0), start + Duration::from_millis(50 * i as u64), 10.0);
            settled.extend(m.settled());
        }
        (total, settled)
    }

    fn drive(m: &mut Motion, start: Instant, speeds: &[f32]) -> f32 {
        drive_full(m, start, speeds).0
    }

    #[test]
    fn crashes_are_detected_but_not_braking() {
        let start = Instant::now();
        // 30 m/s puis arrêt net : un choc de 30 m/s, soit 20 au-delà du seuil,
        // compté une seule fois même s'il tombe au milieu d'un échantillon.
        let mut speeds = vec![30.0; 40];
        speeds.extend(vec![0.0; 30]);
        let (over, settled) = drive_full(&mut Motion::default(), start, &speeds);
        assert!((over - 20.0).abs() < 1.5, "choc mesuré : {over}");
        assert_eq!(settled.len(), 1, "un seul choc terminé");
        assert!((settled[0] - over).abs() < 0.01);

        // Freinage fort (8 m/s²) de 30 à 0 : aucun choc.
        let mut speeds = vec![30.0; 40];
        let mut v: f32 = 30.0;
        while v > 0.0 {
            v = (v - 0.4).max(0.0);
            speeds.push(v);
        }
        speeds.extend(vec![0.0; 20]);
        assert_eq!(drive(&mut Motion::default(), start, &speeds), 0.0);

        // Démarrage brutal : pas un choc.
        let mut speeds = vec![0.0; 20];
        speeds.extend(vec![40.0; 20]);
        assert_eq!(drive(&mut Motion::default(), start, &speeds), 0.0);
    }

    #[test]
    fn packet_loss_resets_the_measure() {
        let start = Instant::now();
        let mut m = Motion::default();
        let mut x = 0.0;
        for i in 0..20 {
            x += 1.5;
            m.observe(Vec3::new(x, 0.0, 0.0), start + Duration::from_millis(50 * i), 10.0);
        }
        // 2 s sans nouvelles, puis le véhicule est à l'arrêt plus loin : rien.
        let later = start + Duration::from_millis(3000);
        assert_eq!(m.observe(Vec3::new(x + 5.0, 0.0, 0.0), later, 10.0), 0.0);
        assert_eq!(m.observe(Vec3::new(x + 5.0, 0.0, 0.0), later + Duration::from_millis(250), 10.0), 0.0);
    }

    #[test]
    fn damage_engine_and_destruction() {
        let cfg = VehicleDamageConfig::default();
        let mut v = VehicleState::new(&cfg);
        assert!(!v.damage(400, cfg.engine_share));
        assert_eq!((v.body, v.engine), (600, 800));
        v.invincible = true;
        assert!(!v.damage(5000, cfg.engine_share));
        v.invincible = false;
        assert!(v.damage(700, cfg.engine_share), "détruit");
        assert!(v.destroyed && v.engine_dead());
        assert!(!v.damage(10, cfg.engine_share), "déjà détruit");
        v.repair();
        assert_eq!(v.info(), VehicleInfo { body: 1000, engine: 1000, destroyed: false });
        assert!(!v.set(None, Some(0)));
        assert!(v.engine_dead() && !v.destroyed);
        assert!(v.set(Some(0), None));
    }

    #[test]
    fn crash_and_explosion_formulas() {
        let cfg = VehicleDamageConfig::default();
        assert_eq!((cfg.crash(0.0, 20.0), cfg.crash_occupants(20.0)), (500, 120), "30 m/s → 0");
        assert_eq!((cfg.crash(0.0, 3.0), cfg.crash_occupants(3.0)), (75, 0), "petit choc : occupants indemnes");
        // Le même choc mesuré en deux fois : mêmes dégâts au total.
        assert_eq!(cfg.crash(0.0, 5.33) + cfg.crash(5.33, 40.0), cfg.crash(0.0, 40.0));
        assert_eq!((cfg.crash(0.0, 40.0), cfg.crash_occupants(40.0)), (1000, 280));
        assert_eq!(cfg.explosion_at(8.0, 250, 0.0), 250);
        assert_eq!(cfg.explosion_at(8.0, 250, 4.0), 125);
        assert_eq!(cfg.explosion_at(8.0, 250, 9.0), 0);
    }
}
