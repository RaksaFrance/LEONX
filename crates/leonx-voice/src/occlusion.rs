//! Occlusion de la voix : un mur entre deux joueurs l'étouffe.
//!
//! Le client teste la ligne droite entre l'auditeur et l'orateur contre une
//! géométrie simple : des **boîtes** (centre, taille, cap), chacune d'une
//! matière. Une boîte se lit de deux façons, avec la même règle :
//!
//! - un **mur** (boîte fine) : la ligne le traverse, la voix est étouffée ;
//! - un **volume fermé** (pièce, bâtiment, garage) : l'un dedans et l'autre
//!   dehors, la voix est étouffée ; tous deux dedans, elle ne l'est pas.
//!
//! Chaque traversée baisse le volume (dB) et coupe les aigus (passe-bas),
//! selon la matière ; elles s'additionnent (deux murs, plus sourd encore).
//!
//! D'où vient la géométrie : tant que le client GTA VI n'existe pas, des
//! resources la décrivent (fichier streamé, natives `AddVoiceWall`), comme
//! on décrit un intérieur personnalisé. Le jeu pourra plus tard fournir ses
//! propres collisions : [`World::between`] est le seul point à brancher.
//!
//! Les murs sont rangés dans une grille de 16 m : une voix ne teste que les
//! murs proches de sa ligne, quel que soit le nombre de murs de la carte.

use crate::fx::{Biquad, OPEN};
use crate::reverb::Acoustics;
use std::collections::{BTreeMap, HashMap};

/// Murs au plus (toutes resources confondues).
pub const MAX_WALLS: usize = 20_000;
/// Pièces (zones de réverbération) au plus.
pub const MAX_ROOMS: usize = 4_000;
/// Demi-taille maximale d'une boîte, en mètres.
pub const MAX_HALF: f32 = 500.0;
/// Atténuation maximale cumulée, en dB : au-delà, inutile de calculer.
pub const MIN_DB: f32 = -40.0;
/// Fréquence de coupure minimale (une voix reste un son, pas un grondement).
pub const MIN_CUTOFF: f32 = 200.0;
/// Au-delà, aucune occlusion n'est cherchée (aucune voix de proximité ne
/// porte si loin).
const MAX_SEGMENT: f32 = 200.0;
const CELL: f32 = 16.0;
/// Une boîte qui couvrirait plus de cases est rangée à part (testée à
/// chaque fois) : il y en a peu (bâtiments entiers).
const MAX_CELLS: i64 = 64;

/// Ce que subit une voix : baisse de volume et coupure des aigus.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Muffle {
    /// En dB, 0 ou moins.
    pub db: f32,
    /// Fréquence de coupure du passe-bas, en Hz.
    pub cutoff: f32,
}

impl Muffle {
    pub const CLEAR: Muffle = Muffle { db: 0.0, cutoff: OPEN };

    pub fn is_clear(&self) -> bool {
        self.db >= -0.01 && self.cutoff >= OPEN
    }

    /// Ajoute une traversée : les dB s'additionnent, et chaque obstacle de
    /// plus coupe encore un peu les aigus.
    pub fn add(&mut self, m: Muffle) {
        if m.is_clear() {
            return;
        }
        let cutoff = if self.is_clear() { m.cutoff } else { self.cutoff.min(m.cutoff) * 0.7 };
        self.db = (self.db + m.db).max(MIN_DB);
        self.cutoff = cutoff.max(MIN_CUTOFF);
    }
}

/// Matière d'un mur.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Material {
    /// Vitre : un peu étouffé.
    Glass,
    /// Habitacle de véhicule fermé.
    Vehicle,
    /// Bois, porte.
    Wood,
    /// Cloison (plaque de plâtre).
    Drywall,
    /// Béton, brique, mur porteur.
    Concrete,
    /// Valeurs choisies par le script.
    Custom(Muffle),
}

impl Material {
    pub fn muffle(self) -> Muffle {
        let (db, cutoff) = match self {
            Material::Glass => (-4.0, 5_000.0),
            Material::Vehicle => (-6.0, 2_500.0),
            Material::Wood => (-9.0, 1_800.0),
            Material::Drywall => (-13.0, 1_100.0),
            Material::Concrete => (-22.0, 500.0),
            Material::Custom(m) => return m,
        };
        Muffle { db, cutoff }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "verre" | "glass" => Material::Glass,
            "vehicule" | "véhicule" | "vehicle" => Material::Vehicle,
            "bois" | "porte" | "wood" | "door" => Material::Wood,
            "placo" | "cloison" | "drywall" => Material::Drywall,
            "beton" | "béton" | "brique" | "concrete" | "brick" => Material::Concrete,
            _ => return None,
        })
    }

    /// Matière sur mesure : atténuation (-60 à 0 dB) et coupure (100 à 16 000 Hz).
    pub fn custom(db: f32, cutoff: f32) -> Result<Self, String> {
        if !(db.is_finite() && cutoff.is_finite()) || !(-60.0..=0.0).contains(&db) || !(100.0..=OPEN).contains(&cutoff) {
            return Err("matière invalide : dB de -60 à 0, coupure de 100 à 16000 Hz".into());
        }
        Ok(Material::Custom(Muffle { db, cutoff }))
    }

    pub fn name(self) -> String {
        match self {
            Material::Glass => "verre".into(),
            Material::Vehicle => "vehicule".into(),
            Material::Wood => "bois".into(),
            Material::Drywall => "placo".into(),
            Material::Concrete => "beton".into(),
            Material::Custom(m) => format!("{:.0} dB / {:.0} Hz", m.db, m.cutoff),
        }
    }
}

/// Une boîte tournée autour de la verticale.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Wall {
    pub center: [f32; 3],
    /// Demi-tailles (x, y, z) avant rotation.
    pub half: [f32; 3],
    /// Cap en degrés (sens inverse des aiguilles d'une montre, comme GTA).
    pub heading: f32,
    pub material: Material,
}

impl Wall {
    /// Boîte de taille `size` (pleine taille, en mètres).
    pub fn new(center: [f32; 3], size: [f32; 3], heading: f32, material: Material) -> Result<Self, String> {
        if !center.iter().chain(&size).all(|v| v.is_finite()) || !heading.is_finite() {
            return Err("valeurs invalides".into());
        }
        let half = size.map(|s| s / 2.0);
        if half.iter().any(|h| !(0.005..=MAX_HALF).contains(h)) {
            return Err(format!("taille invalide (de 1 cm à {} m)", MAX_HALF * 2.0));
        }
        Ok(Self { center, half, heading: heading.rem_euclid(360.0), material })
    }

    /// Mur vertical de `a` à `b` (au sol), d'épaisseur et de hauteur données,
    /// posé à l'altitude `z` (bas du mur).
    pub fn segment(a: [f32; 2], b: [f32; 2], z: f32, height: f32, thickness: f32, material: Material) -> Result<Self, String> {
        let (dx, dy) = (b[0] - a[0], b[1] - a[1]);
        let len = (dx * dx + dy * dy).sqrt();
        if len < 0.01 {
            return Err("mur trop court".into());
        }
        let center = [(a[0] + b[0]) / 2.0, (a[1] + b[1]) / 2.0, z + height / 2.0];
        // Axe x local le long du mur.
        let heading = dy.atan2(dx).to_degrees();
        Wall::new(center, [len, thickness, height], heading, material)
    }

    /// Point dans le repère de la boîte (centre à l'origine, axes de la boîte).
    pub fn to_local(&self, p: [f32; 3]) -> [f32; 3] {
        let (s, c) = self.heading.to_radians().sin_cos();
        let (x, y) = (p[0] - self.center[0], p[1] - self.center[1]);
        [c * x + s * y, -s * x + c * y, p[2] - self.center[2]]
    }

    /// Point du repère de la boîte vers le monde.
    pub fn from_local(&self, q: [f32; 3]) -> [f32; 3] {
        let (s, c) = self.heading.to_radians().sin_cos();
        [self.center[0] + c * q[0] - s * q[1], self.center[1] + s * q[0] + c * q[1], self.center[2] + q[2]]
    }

    fn contains_local(&self, p: [f32; 3]) -> bool {
        (0..3).all(|i| p[i].abs() <= self.half[i])
    }

    /// Le point est-il dans la boîte ?
    pub fn contains(&self, p: [f32; 3]) -> bool {
        self.contains_local(self.to_local(p))
    }

    /// La ligne de `a` à `b` passe-t-elle la paroi ? Vrai si elle traverse la
    /// boîte, ou si un seul des deux bouts est dedans.
    pub fn blocks(&self, a: [f32; 3], b: [f32; 3]) -> bool {
        let (p, q) = (self.to_local(a), self.to_local(b));
        let (pin, qin) = (self.contains_local(p), self.contains_local(q));
        if pin || qin {
            return pin != qin;
        }
        // Test des plans (slabs) sur t dans [0, 1].
        let (mut t0, mut t1) = (0.0f32, 1.0f32);
        for i in 0..3 {
            let d = q[i] - p[i];
            if d.abs() < 1e-9 {
                if p[i].abs() > self.half[i] {
                    return false;
                }
                continue;
            }
            let (mut ta, mut tb) = ((-self.half[i] - p[i]) / d, (self.half[i] - p[i]) / d);
            if ta > tb {
                std::mem::swap(&mut ta, &mut tb);
            }
            t0 = t0.max(ta);
            t1 = t1.min(tb);
            if t0 > t1 {
                return false;
            }
        }
        true
    }

    /// Emprise au sol (x min, y min, x max, y max).
    fn footprint(&self) -> [f32; 4] {
        let (s, c) = self.heading.to_radians().sin_cos();
        let ex = c.abs() * self.half[0] + s.abs() * self.half[1];
        let ey = s.abs() * self.half[0] + c.abs() * self.half[1];
        [self.center[0] - ex, self.center[1] - ey, self.center[0] + ex, self.center[1] + ey]
    }
}

fn cells(r: [f32; 4]) -> (i64, i64, i64, i64) {
    let f = |v: f32| (v / CELL).floor() as i64;
    (f(r[0]), f(r[1]), f(r[2]), f(r[3]))
}

/// Une pièce : une zone (boîte) et son acoustique. Ne bloque pas le son :
/// pour une pièce fermée, on pose aussi un mur de même forme.
#[derive(Debug, Clone, PartialEq)]
pub struct Room {
    /// La zone (sa matière ne sert pas).
    pub area: Wall,
    pub acoustics: Acoustics,
}

impl Room {
    pub fn new(center: [f32; 3], size: [f32; 3], heading: f32, acoustics: Acoustics) -> Result<Self, String> {
        Ok(Room { area: Wall::new(center, size, heading, Material::Glass)?, acoustics })
    }

    fn volume(&self) -> f32 {
        self.area.half.iter().product()
    }
}

/// La géométrie connue du client.
#[derive(Default)]
pub struct World {
    walls: BTreeMap<u32, (String, Wall)>,
    rooms: BTreeMap<u32, (String, Room)>,
    grid: HashMap<(i64, i64), Vec<u32>>,
    /// Boîtes trop grandes pour la grille.
    large: Vec<u32>,
    next: u32,
    /// Change à chaque ajout ou retrait (pour les calculs mis en cache).
    pub generation: u64,
}

impl World {
    fn next_id(&mut self) -> u32 {
        self.next = self.next.wrapping_add(1).max(1);
        while self.walls.contains_key(&self.next) || self.rooms.contains_key(&self.next) {
            self.next = self.next.wrapping_add(1).max(1);
        }
        self.next
    }

    /// Ajoute une pièce (zone de réverbération). Renvoie son numéro (pris
    /// parmi ceux des murs : `remove` retire l'un ou l'autre).
    pub fn add_room(&mut self, owner: &str, room: Room) -> Result<u32, String> {
        if self.rooms.len() >= MAX_ROOMS {
            return Err(format!("trop de pièces ({MAX_ROOMS} au plus)"));
        }
        let id = self.next_id();
        self.rooms.insert(id, (owner.to_string(), room));
        self.generation += 1;
        Ok(id)
    }

    /// Pièce où se trouve un point : la plus petite qui le contient (une
    /// salle de bain dans une maison, une maison dans un domaine).
    pub fn room_at(&self, p: [f32; 3]) -> Option<u32> {
        if !p.iter().all(|v| v.is_finite()) {
            return None;
        }
        self.rooms
            .iter()
            .filter(|(_, (_, r))| r.area.contains(p))
            .min_by(|a, b| a.1 .1.volume().total_cmp(&b.1 .1.volume()))
            .map(|(id, _)| *id)
    }

    pub fn room(&self, id: u32) -> Option<&Room> {
        self.rooms.get(&id).map(|(_, r)| r)
    }

    pub fn rooms(&self) -> impl Iterator<Item = (u32, &str, &Room)> {
        self.rooms.iter().map(|(id, (o, r))| (*id, o.as_str(), r))
    }

    pub fn room_count(&self) -> usize {
        self.rooms.len()
    }

    /// Ajoute une boîte au nom d'une resource. Renvoie son numéro.
    pub fn add(&mut self, owner: &str, wall: Wall) -> Result<u32, String> {
        if self.walls.len() >= MAX_WALLS {
            return Err(format!("trop de murs ({MAX_WALLS} au plus)"));
        }
        let id = self.next_id();
        let (x0, y0, x1, y1) = cells(wall.footprint());
        if (x1 - x0 + 1) * (y1 - y0 + 1) > MAX_CELLS {
            self.large.push(id);
        } else {
            for x in x0..=x1 {
                for y in y0..=y1 {
                    self.grid.entry((x, y)).or_default().push(id);
                }
            }
        }
        self.walls.insert(id, (owner.to_string(), wall));
        self.generation += 1;
        Ok(id)
    }

    /// Retire un mur ou une pièce, s'il appartient à `owner`.
    pub fn remove(&mut self, owner: &str, id: u32) -> bool {
        if let Some((o, _)) = self.rooms.get(&id) {
            if o != owner {
                return false;
            }
            self.rooms.remove(&id);
            self.generation += 1;
            return true;
        }
        match self.walls.get(&id) {
            Some((o, _)) if o == owner => {}
            _ => return false,
        }
        let (_, wall) = self.walls.remove(&id).expect("présent");
        self.large.retain(|w| *w != id);
        let (x0, y0, x1, y1) = cells(wall.footprint());
        if (x1 - x0 + 1) * (y1 - y0 + 1) <= MAX_CELLS {
            for x in x0..=x1 {
                for y in y0..=y1 {
                    if let Some(v) = self.grid.get_mut(&(x, y)) {
                        v.retain(|w| *w != id);
                        if v.is_empty() {
                            self.grid.remove(&(x, y));
                        }
                    }
                }
            }
        }
        self.generation += 1;
        true
    }

    /// Retire toutes les boîtes d'une resource. Renvoie leur nombre.
    pub fn remove_owner(&mut self, owner: &str) -> usize {
        let ids: Vec<u32> = self
            .walls
            .iter()
            .map(|(id, (o, _))| (id, o))
            .chain(self.rooms.iter().map(|(id, (o, _))| (id, o)))
            .filter(|(_, o)| *o == owner)
            .map(|(id, _)| *id)
            .collect();
        for id in &ids {
            self.remove(owner, *id);
        }
        ids.len()
    }

    /// Resources qui ont posé des boîtes.
    pub fn owners(&self) -> Vec<String> {
        let mut o: Vec<String> = self.walls.values().map(|(o, _)| o.clone()).chain(self.rooms.values().map(|(o, _)| o.clone())).collect();
        o.dedup();
        o.sort();
        o.dedup();
        o
    }

    pub fn len(&self) -> usize {
        self.walls.len()
    }

    pub fn is_empty(&self) -> bool {
        self.walls.is_empty() && self.rooms.is_empty()
    }

    pub fn walls(&self) -> impl Iterator<Item = (u32, &str, &Wall)> {
        self.walls.iter().map(|(id, (o, w))| (*id, o.as_str(), w))
    }

    /// Ce que subit une voix de `a` vers `b`, et le nombre de parois passées.
    pub fn between(&self, a: [f32; 3], b: [f32; 3]) -> (Muffle, usize) {
        let mut m = Muffle::CLEAR;
        if self.walls.is_empty() || !a.iter().chain(&b).all(|v| v.is_finite()) {
            return (m, 0);
        }
        let d = ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)).sqrt();
        if d > MAX_SEGMENT {
            return (m, 0);
        }
        let (x0, y0, x1, y1) = cells([a[0].min(b[0]), a[1].min(b[1]), a[0].max(b[0]), a[1].max(b[1])]);
        let mut ids: Vec<u32> = self.large.clone();
        for x in x0..=x1 {
            for y in y0..=y1 {
                if let Some(v) = self.grid.get(&(x, y)) {
                    ids.extend_from_slice(v);
                }
            }
        }
        ids.sort_unstable();
        ids.dedup();
        let mut n = 0;
        for id in ids {
            let (_, w) = &self.walls[&id];
            if w.blocks(a, b) {
                n += 1;
                m.add(w.material.muffle());
                if m.db <= MIN_DB {
                    break;
                }
            }
        }
        (m, n)
    }
}

/// Filtre d'occlusion d'un orateur : volume et coupure glissent d'une trame
/// à l'autre (~100 ms) : une porte qui se ferme ne fait pas de clic.
#[derive(Debug, Clone)]
pub struct Occluder {
    lp: Biquad,
    gain: f32,
    cutoff: f32,
    active: bool,
}

impl Default for Occluder {
    fn default() -> Self {
        Self { lp: Biquad::lowpass(OPEN, 0.707), gain: 1.0, cutoff: OPEN, active: false }
    }
}

/// Part du chemin parcourue à chaque trame de 20 ms.
const GLIDE: f32 = 0.35;

impl Occluder {
    pub fn process(&mut self, frame: &mut [f32], target: Muffle) {
        if !self.active && target.is_clear() {
            return;
        }
        if !self.active {
            self.lp = Biquad::lowpass(self.cutoff, 0.707);
            self.active = true;
        }
        let tg = 10f32.powf(target.db.clamp(-60.0, 0.0) / 20.0);
        let tc = target.cutoff.clamp(100.0, OPEN);
        self.cutoff = (self.cutoff.ln() + (tc.ln() - self.cutoff.ln()) * GLIDE).exp();
        self.lp.retune_lowpass(self.cutoff, 0.707);
        let g0 = self.gain;
        // En dB, comme l'oreille : chaque trame fait 35 % du chemin restant.
        let g1 = (g0.max(1e-4).ln() + (tg.ln() - g0.max(1e-4).ln()) * GLIDE).exp();
        let n = frame.len().max(1) as f32;
        for (i, x) in frame.iter_mut().enumerate() {
            let g = g0 + (g1 - g0) * (i as f32 / n);
            *x = self.lp.process(*x) * g;
        }
        self.gain = g1;
        // Revenu à l'air libre : on ne filtre plus.
        if target.is_clear() && (self.gain - 1.0).abs() < 0.01 && self.cutoff > OPEN * 0.97 {
            self.gain = 1.0;
            self.cutoff = OPEN;
            self.active = false;
        }
    }

    /// Effet en cours (dB, Hz).
    pub fn current(&self) -> Muffle {
        Muffle { db: 20.0 * self.gain.max(1e-6).log10(), cutoff: self.cutoff }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vad::rms;
    use crate::{FRAME, Speech};

    fn concrete_wall_at_x(x: f32) -> Wall {
        Wall::segment([x, -5.0], [x, 5.0], -1.0, 4.0, 0.3, Material::Concrete).unwrap()
    }

    #[test]
    fn wall_between_players() {
        let mut w = World::default();
        w.add("r", concrete_wall_at_x(2.0)).unwrap();
        let (m, n) = w.between([0.0, 0.0, 0.0], [4.0, 0.0, 0.0]);
        assert_eq!(n, 1);
        assert_eq!(m, Material::Concrete.muffle());
        // Le même côté, ou la ligne passe à côté du mur.
        assert_eq!(w.between([0.0, 0.0, 0.0], [1.5, 1.0, 0.0]).1, 0);
        assert_eq!(w.between([0.0, 8.0, 0.0], [4.0, 8.0, 0.0]).1, 0);
        // Par-dessus le mur (4 m de haut, posé à -1 m).
        assert_eq!(w.between([0.0, 0.0, 5.0], [4.0, 0.0, 5.0]).1, 0);
        // Deux murs : plus sourd.
        w.add("r", Wall::segment([3.0, -5.0], [3.0, 5.0], -1.0, 4.0, 0.1, Material::Drywall).unwrap()).unwrap();
        let (m2, n2) = w.between([0.0, 0.0, 0.0], [4.0, 0.0, 0.0]);
        assert_eq!(n2, 2);
        assert!(m2.db < m.db && m2.cutoff < m.cutoff, "{m2:?}");
    }

    /// Un volume fermé (pièce, bâtiment) : dedans/dehors étouffé, tous deux
    /// dedans, non. Tourné de 45° : la rotation est prise en compte.
    #[test]
    fn closed_volume_and_rotation() {
        let mut w = World::default();
        w.add("r", Wall::new([10.0, 0.0, 1.0], [6.0, 6.0, 4.0], 0.0, Material::Wood).unwrap()).unwrap();
        assert_eq!(w.between([9.0, 0.0, 0.0], [11.0, 1.0, 0.0]).1, 0, "tous deux dedans");
        assert_eq!(w.between([9.0, 0.0, 0.0], [20.0, 0.0, 0.0]).1, 1, "dedans / dehors");
        assert_eq!(w.between([0.0, 0.0, 0.0], [20.0, 0.0, 0.0]).1, 1, "dehors / dehors, à travers");
        let mut r = World::default();
        // Mur fin de 10 m le long de l'axe x, tourné de 45° : la diagonale.
        r.add("r", Wall::new([0.0, 0.0, 0.0], [10.0, 0.2, 4.0], 45.0, Material::Concrete).unwrap()).unwrap();
        assert_eq!(r.between([2.0, -2.0, 0.0], [-2.0, 2.0, 0.0]).1, 1, "traverse la diagonale");
        assert_eq!(r.between([1.0, 2.0, 0.0], [2.0, 3.0, 0.0]).1, 0, "parallèle, à côté");
    }

    #[test]
    fn rooms_smallest_wins() {
        let mut w = World::default();
        let house = w.add_room("r", Room::new([0.0, 0.0, 1.0], [20.0, 20.0, 6.0], 0.0, Acoustics::preset("piece").unwrap()).unwrap()).unwrap();
        let bath = w.add_room("r", Room::new([5.0, 5.0, 1.0], [3.0, 3.0, 3.0], 45.0, Acoustics::preset("salle_de_bain").unwrap()).unwrap()).unwrap();
        assert_eq!(w.room_at([5.0, 5.0, 0.0]), Some(bath));
        assert_eq!(w.room_at([-5.0, 0.0, 0.0]), Some(house));
        assert_eq!(w.room_at([50.0, 0.0, 0.0]), None);
        // Une pièce ne bloque pas le son.
        assert_eq!(w.between([-5.0, 0.0, 0.0], [50.0, 0.0, 0.0]).1, 0);
        assert!(!w.remove("autre", bath));
        assert!(w.remove("r", bath));
        assert_eq!(w.room_at([5.0, 5.0, 0.0]), Some(house));
        assert_eq!(w.remove_owner("r"), 1);
        assert!(w.is_empty());
    }

    #[test]
    fn owners_limits_and_grid() {
        let mut w = World::default();
        let a = w.add("a", concrete_wall_at_x(2.0)).unwrap();
        // Très grand bâtiment : hors de la grille, trouvé quand même.
        w.add("b", Wall::new([0.0, 0.0, 0.0], [800.0, 800.0, 50.0], 0.0, Material::Concrete).unwrap()).unwrap();
        assert_eq!(w.between([0.0, 0.0, 0.0], [0.0, 0.0, 30.0]).1, 1);
        assert!(!w.remove("b", a), "pas son mur");
        assert!(w.remove("a", a));
        assert_eq!(w.remove_owner("b"), 1);
        assert!(w.is_empty() && w.grid.is_empty());
        assert!(Wall::new([0.0; 3], [0.0, 1.0, 1.0], 0.0, Material::Glass).is_err());
        assert!(Wall::new([f32::NAN, 0.0, 0.0], [1.0; 3], 0.0, Material::Glass).is_err());
        assert!(Wall::new([0.0; 3], [2000.0, 1.0, 1.0], 0.0, Material::Glass).is_err());
        assert!(Material::custom(-70.0, 500.0).is_err());
        // Beaucoup de murs : une requête ne regarde que les proches.
        for i in 0..5000 {
            let x = (i % 100) as f32 * 30.0;
            let y = (i / 100) as f32 * 30.0;
            w.add("c", Wall::segment([x, y], [x + 5.0, y], 0.0, 3.0, 0.2, Material::Drywall).unwrap()).unwrap();
        }
        let t = std::time::Instant::now();
        for _ in 0..10_000 {
            w.between([2.0, -1.0, 1.0], [2.0, 1.0, 1.0]);
        }
        assert!(t.elapsed().as_millis() < 500, "{:?}", t.elapsed());
        assert_eq!(w.between([2.0, -1.0, 1.0], [2.0, 1.0, 1.0]).1, 1);
    }

    /// Le filtre : la voix derrière un mur de béton perd ~22 dB, surtout
    /// dans les aigus, et revient sans saut quand le mur disparaît.
    #[test]
    fn occluder_glides() {
        let mut o = Occluder::default();
        let mut s = Speech::new(3);
        let mut clear = Vec::new();
        for _ in 0..20 {
            let mut f = s.take(FRAME);
            o.process(&mut f, Muffle::CLEAR);
            clear.extend(f);
        }
        let mut behind = Vec::new();
        for i in 0..60 {
            let mut f = s.take(FRAME);
            o.process(&mut f, Material::Concrete.muffle());
            if i >= 30 {
                behind.extend(f);
            }
        }
        let db = 20.0 * (rms(&behind) / rms(&clear)).log10();
        assert!(db < -22.0 && db > -40.0, "{db:.1} dB");
        // Retour à l'air libre : pas de saut d'une trame à l'autre.
        let mut last = o.current().db;
        for _ in 0..40 {
            let mut f = s.take(FRAME);
            o.process(&mut f, Muffle::CLEAR);
            let now = o.current().db;
            assert!(now - last < 10.0, "saut de {last} à {now} dB");
            last = now;
        }
        assert!(!o.active);
    }
}
