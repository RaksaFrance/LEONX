//! PNJ : tâches, simulation et contrôle des déplacements.
//!
//! Le serveur donne une **tâche** à chaque PNJ (rester sur place, aller à un
//! point, se promener dans une zone, suivre un joueur). Le joueur propriétaire
//! (le plus proche) la simule avec [`step`] et envoie les positions ; quand
//! personne n'est à portée, c'est le serveur qui la simule, avec la même
//! fonction : un PNJ ne se fige pas faute de joueur à côté.
//!
//! Le serveur vérifie chaque position reçue avec [`allows`] : un tricheur
//! propriétaire d'un PNJ ne peut pas l'emmener loin de ce que sa tâche permet
//! (un vendeur reste à son comptoir, un passant dans sa zone).

use crate::{PlayerId, Vec3};
use serde::{Deserialize, Serialize};

/// Distance à laquelle un `GoTo` est considéré comme atteint.
pub const ARRIVE_DISTANCE: f32 = 1.0;
/// Marche, course : vitesses par défaut (m/s).
pub const WALK_SPEED: f32 = 1.4;
pub const RUN_SPEED: f32 = 4.0;
/// Écart toléré autour de ce que la tâche permet (latence, arrondis).
const IDLE_LEASH: f32 = 3.0;
const MARGIN: f32 = 5.0;

/// Tâche d'un PNJ (format réseau).
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum PedTask {
    /// Reste sur place.
    Idle,
    GoTo { target: Vec3, speed: f32 },
    /// Se promène au hasard à moins de `radius` mètres de `center`.
    Wander { center: Vec3, radius: f32, speed: f32 },
    /// Reste à `distance` mètres du joueur.
    FollowPlayer { player: PlayerId, distance: f32, speed: f32 },
}

/// État d'un PNJ répliqué aux joueurs.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct PedInfo {
    pub health: u16,
    pub max_health: u16,
    pub task: PedTask,
}

impl PedInfo {
    pub fn is_dead(&self) -> bool {
        self.health == 0
    }
}

/// Tâche au format JSON des scripts : `{"type": "go_to", "target": …}`.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum TaskJson {
    Idle,
    GoTo {
        target: Vec3,
        #[serde(default)]
        speed: Option<f32>,
    },
    Wander {
        /// Par défaut : la position actuelle du PNJ.
        #[serde(default)]
        center: Option<Vec3>,
        radius: f32,
        #[serde(default)]
        speed: Option<f32>,
    },
    FollowPlayer {
        player: PlayerId,
        #[serde(default)]
        distance: Option<f32>,
        #[serde(default)]
        speed: Option<f32>,
    },
}

impl TaskJson {
    /// Tâche validée : valeurs finies, vitesses et distances bornées.
    pub fn into_task(self, current: Vec3, max_speed: f32) -> Result<PedTask, String> {
        let speed = |s: Option<f32>, default: f32| -> Result<f32, String> {
            let s = s.unwrap_or(default);
            if !s.is_finite() || s <= 0.0 {
                return Err("vitesse invalide".into());
            }
            Ok(s.min(max_speed))
        };
        let point = |p: Vec3| if p.is_finite() { Ok(p) } else { Err("position invalide".to_string()) };
        Ok(match self {
            TaskJson::Idle => PedTask::Idle,
            TaskJson::GoTo { target, speed: s } => PedTask::GoTo { target: point(target)?, speed: speed(s, WALK_SPEED)? },
            TaskJson::Wander { center, radius, speed: s } => {
                if !radius.is_finite() || !(1.0..=1000.0).contains(&radius) {
                    return Err("rayon invalide (1 à 1000 m)".into());
                }
                PedTask::Wander { center: point(center.unwrap_or(current))?, radius, speed: speed(s, WALK_SPEED)? }
            }
            TaskJson::FollowPlayer { player, distance, speed: s } => {
                let distance = distance.unwrap_or(2.0);
                if !distance.is_finite() || !(0.5..=50.0).contains(&distance) {
                    return Err("distance invalide (0,5 à 50 m)".into());
                }
                PedTask::FollowPlayer { player, distance, speed: speed(s, RUN_SPEED)? }
            }
        })
    }
}

impl From<&PedTask> for TaskJson {
    fn from(t: &PedTask) -> Self {
        match *t {
            PedTask::Idle => TaskJson::Idle,
            PedTask::GoTo { target, speed } => TaskJson::GoTo { target, speed: Some(speed) },
            PedTask::Wander { center, radius, speed } => TaskJson::Wander { center: Some(center), radius, speed: Some(speed) },
            PedTask::FollowPlayer { player, distance, speed } => {
                TaskJson::FollowPlayer { player, distance: Some(distance), speed: Some(speed) }
            }
        }
    }
}

/// Mémoire de simulation d'un PNJ (point de promenade en cours, hasard).
#[derive(Debug, Clone)]
pub struct Brain {
    waypoint: Option<Vec3>,
    rng: u64,
}

impl Brain {
    pub fn new(seed: u64) -> Self {
        Self { waypoint: None, rng: seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1 }
    }

    /// Nombre pseudo-aléatoire dans [0, 1) (xorshift : assez pour une promenade).
    fn next(&mut self) -> f32 {
        self.rng ^= self.rng << 13;
        self.rng ^= self.rng >> 7;
        self.rng ^= self.rng << 17;
        (self.rng >> 40) as f32 / (1u64 << 24) as f32
    }
}

/// Cap (degrés, 0 = nord, sens de GTA) pour aller de `from` vers `to`.
pub fn heading_towards(from: Vec3, to: Vec3, current: f32) -> f32 {
    let (dx, dy) = (to.x - from.x, to.y - from.y);
    if dx.abs() < 1e-4 && dy.abs() < 1e-4 {
        return current;
    }
    (-dx).atan2(dy).to_degrees().rem_euclid(360.0)
}

/// Avance de `max_step` mètres vers `to` (sans le dépasser).
fn move_towards(from: Vec3, to: Vec3, max_step: f32) -> Vec3 {
    let d = from.distance(to);
    if d <= max_step || d < 1e-6 {
        return to;
    }
    let k = max_step / d;
    Vec3::new(from.x + (to.x - from.x) * k, from.y + (to.y - from.y) * k, from.z + (to.z - from.z) * k)
}

/// Avance la simulation de `dt` secondes. `follow` : position du joueur suivi
/// (si la tâche en suit un et qu'il est connu). Renvoie position et cap.
pub fn step(task: &PedTask, brain: &mut Brain, pos: Vec3, heading: f32, dt: f32, follow: Option<Vec3>) -> (Vec3, f32) {
    let dt = dt.clamp(0.0, 1.0);
    let target = match *task {
        PedTask::Idle => return (pos, heading),
        PedTask::GoTo { target, speed } => Some((target, speed)),
        PedTask::Wander { center, radius, speed } => {
            let reached = brain.waypoint.is_none_or(|w| w.distance(pos) < 0.5);
            if reached {
                // Point au hasard dans le disque (racine : répartition uniforme).
                let angle = brain.next() * std::f32::consts::TAU;
                let r = brain.next().sqrt() * radius;
                brain.waypoint = Some(Vec3::new(center.x + angle.cos() * r, center.y + angle.sin() * r, center.z));
            }
            brain.waypoint.map(|w| (w, speed))
        }
        PedTask::FollowPlayer { distance, speed, .. } => follow.and_then(|f| {
            let d = pos.distance(f);
            // S'arrête à `distance` du joueur, sur la ligne qui les relie.
            (d > distance).then(|| (move_towards(f, pos, distance), speed))
        }),
    };
    match target {
        Some((to, speed)) => {
            let next = move_towards(pos, to, speed * dt);
            (next, heading_towards(pos, to, heading))
        }
        None => (pos, heading),
    }
}

/// La tâche `GoTo` est terminée.
pub fn arrived(task: &PedTask, pos: Vec3) -> bool {
    matches!(*task, PedTask::GoTo { target, .. } if target.distance(pos) <= ARRIVE_DISTANCE)
}

/// La position est compatible avec la tâche. `anchor` : position du PNJ quand
/// la tâche lui a été donnée.
pub fn allows(task: &PedTask, anchor: Vec3, pos: Vec3, follow: Option<Vec3>) -> bool {
    match *task {
        PedTask::Idle => pos.distance(anchor) <= IDLE_LEASH,
        // Ne s'éloigne pas de sa destination plus qu'au départ.
        PedTask::GoTo { target, .. } => pos.distance(target) <= anchor.distance(target) + MARGIN,
        PedTask::Wander { center, radius, .. } => {
            // Le PNJ a pu recevoir la tâche loin de la zone : il a le droit d'y aller.
            pos.distance(center) <= radius.max(anchor.distance(center)) + MARGIN
        }
        PedTask::FollowPlayer { distance, .. } => match follow {
            Some(f) => pos.distance(f) <= distance + 25.0 || pos.distance(anchor) <= MARGIN,
            None => pos.distance(anchor) <= IDLE_LEASH,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn go_to_arrives_at_its_speed() {
        let task = PedTask::GoTo { target: Vec3::new(10.0, 0.0, 0.0), speed: 2.0 };
        let mut b = Brain::new(1);
        let (mut pos, mut h) = (Vec3::default(), 0.0);
        let mut steps = 0;
        while !arrived(&task, pos) {
            (pos, h) = step(&task, &mut b, pos, h, 0.5, None);
            steps += 1;
            assert!(steps < 100);
        }
        // 9 m à 2 m/s par pas de 0,5 s : 9 pas.
        assert_eq!(steps, 9);
        // Vers l'est : cap 270 dans le repère de GTA.
        assert!((h - 270.0).abs() < 0.01, "{h}");
    }

    #[test]
    fn wander_stays_in_its_area() {
        let center = Vec3::new(100.0, 100.0, 0.0);
        let task = PedTask::Wander { center, radius: 15.0, speed: 3.0 };
        let mut b = Brain::new(42);
        let mut pos = center;
        let mut moved = 0.0;
        for _ in 0..2000 {
            let (next, _) = step(&task, &mut b, pos, 0.0, 0.1, None);
            moved += next.distance(pos);
            pos = next;
            assert!(pos.distance(center) <= 15.0 + 1e-3);
            assert!(allows(&task, center, pos, None));
        }
        assert!(moved > 100.0, "le PNJ doit se promener ({moved} m)");
    }

    #[test]
    fn follow_keeps_distance() {
        let task = PedTask::FollowPlayer { player: 1, distance: 2.0, speed: 4.0 };
        let mut b = Brain::new(3);
        let player = Vec3::new(20.0, 0.0, 0.0);
        let mut pos = Vec3::default();
        for _ in 0..100 {
            pos = step(&task, &mut b, pos, 0.0, 0.1, Some(player)).0;
        }
        assert!((pos.distance(player) - 2.0).abs() < 0.01);
        // Sans joueur connu, il attend.
        assert_eq!(step(&task, &mut b, pos, 5.0, 0.1, None), (pos, 5.0));
    }

    #[test]
    fn leash_refuses_dragged_peds() {
        let o = Vec3::default();
        assert!(allows(&PedTask::Idle, o, Vec3::new(1.0, 1.0, 0.0), None));
        assert!(!allows(&PedTask::Idle, o, Vec3::new(30.0, 0.0, 0.0), None));
        let go = PedTask::GoTo { target: Vec3::new(10.0, 0.0, 0.0), speed: 1.0 };
        assert!(allows(&go, o, Vec3::new(5.0, 0.0, 0.0), None));
        assert!(!allows(&go, o, Vec3::new(-20.0, 0.0, 0.0), None));
        let wander = PedTask::Wander { center: o, radius: 10.0, speed: 1.0 };
        assert!(!allows(&wander, o, Vec3::new(40.0, 0.0, 0.0), None));
    }

    #[test]
    fn json_tasks_are_validated() {
        let here = Vec3::new(1.0, 2.0, 3.0);
        let t: TaskJson = serde_json::from_str(r#"{"type":"wander","radius":20}"#).unwrap();
        assert_eq!(t.into_task(here, 10.0), Ok(PedTask::Wander { center: here, radius: 20.0, speed: WALK_SPEED }));
        let fast: TaskJson = serde_json::from_str(r#"{"type":"go_to","target":{"x":0,"y":0,"z":0},"speed":500}"#).unwrap();
        assert!(matches!(fast.into_task(here, 10.0), Ok(PedTask::GoTo { speed, .. }) if speed == 10.0));
        let bad: TaskJson = serde_json::from_str(r#"{"type":"wander","radius":-1}"#).unwrap();
        assert!(bad.into_task(here, 10.0).is_err());
        assert!(serde_json::from_str::<TaskJson>(r#"{"type":"voler"}"#).is_err());
        let back = TaskJson::from(&PedTask::FollowPlayer { player: 3, distance: 2.0, speed: 4.0 });
        assert_eq!(serde_json::to_value(&back).unwrap()["type"], "follow_player");
    }
}
