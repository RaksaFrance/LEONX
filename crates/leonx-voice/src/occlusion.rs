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
//!
//! ## Portes
//!
//! Une **porte** est une boîte posée dans l'épaisseur d'un mur, plus ou
//! moins ouverte (0 : fermée, 1 : grande ouverte).
//!
//! - **En ligne droite** : une ligne qui passe le mur par une porte ouverte
//!   n'est pas étouffée. Par une porte fermée, elle l'est selon la matière
//!   de la porte (du bois, pas le béton du mur).
//! - **Diffraction** : quand le mur cache l'orateur, sa voix contourne quand
//!   même le bord de la porte. Ce chemin est plus long, et d'autant plus
//!   faible et sourd qu'il tourne fort (les graves tournent mieux que les
//!   aigus). S'il est plus fort que la voix à travers le mur, c'est lui qu'on
//!   entend, et la voix semble venir de la porte : [`World::hear`].

use crate::fx::{Biquad, OPEN};
use crate::reverb::Acoustics;
use std::collections::{BTreeMap, HashMap};

/// Murs au plus (toutes resources confondues).
pub const MAX_WALLS: usize = 20_000;
/// Pièces (zones de réverbération) au plus.
pub const MAX_ROOMS: usize = 4_000;
/// Portes au plus.
pub const MAX_DOORS: usize = 4_000;
/// Diffraction : perte pour un virage de 90° autour du bord d'une porte (dB).
pub const BEND_DB: f32 = 10.0;
/// Diffraction : coupure des aigus après un virage de 90° (Hz).
pub const BEND_CUTOFF: f32 = 1_500.0;
/// Portes essayées au plus pour un chemin (les plus courtes d'abord).
const MAX_DOOR_PATHS: usize = 8;
/// Marge autour d'une porte pour dire qu'une ligne y passe (m).
const DOOR_SLACK: f32 = 0.02;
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
        self.hit(a, b).is_some()
    }

    /// Où la ligne de `a` (t = 0) à `b` (t = 1) passe la paroi : entrée
    /// (si `a` est dehors) et sortie (si `b` est dehors). None : elle ne la
    /// passe pas (à côté, ou les deux bouts dedans).
    pub fn hit(&self, a: [f32; 3], b: [f32; 3]) -> Option<(Option<f32>, Option<f32>)> {
        let (p, q) = (self.to_local(a), self.to_local(b));
        let (pin, qin) = (self.contains_local(p), self.contains_local(q));
        if pin && qin {
            return None;
        }
        // Test des plans (slabs) sur toute la droite.
        let (mut t0, mut t1) = (f32::NEG_INFINITY, f32::INFINITY);
        for i in 0..3 {
            let d = q[i] - p[i];
            if d.abs() < 1e-9 {
                if p[i].abs() > self.half[i] {
                    return None;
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
                return None;
            }
        }
        let inside = |t: f32| (0.0..=1.0).contains(&t);
        let entry = (!pin && inside(t0)).then_some(t0);
        let exit = (!qin && inside(t1)).then_some(t1);
        match (pin, qin) {
            (false, false) if entry.is_none() || exit.is_none() => None,
            _ if entry.is_none() && exit.is_none() => None,
            _ => Some((entry, exit)),
        }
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

/// Une porte : une ouverture dans un mur, plus ou moins ouverte.
///
/// La boîte `opening` doit couvrir le trou et toute l'épaisseur du mur (une
/// porte un peu plus épaisse que le mur, c'est bien). Sa matière est celle
/// de la porte fermée.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Door {
    pub opening: Wall,
    /// 0 : fermée, 1 : grande ouverte.
    pub open: f32,
}

impl Door {
    pub fn new(opening: Wall, open: f32) -> Result<Self, String> {
        if !open.is_finite() {
            return Err("ouverture invalide".into());
        }
        Ok(Door { opening, open: open.clamp(0.0, 1.0) })
    }

    /// Ce que subit une voix qui la traverse en ligne droite. Entrouverte,
    /// elle laisse déjà passer beaucoup : l'ouverture s'ajoute en amplitude
    /// à ce que la porte laisse passer.
    pub fn muffle(&self) -> Muffle {
        if self.open >= 0.999 {
            return Muffle::CLEAR;
        }
        let m = self.opening.material.muffle();
        if self.open <= 0.001 {
            return m;
        }
        let g = self.open + (1.0 - self.open) * 10f32.powf(m.db / 20.0);
        let cutoff = (m.cutoff.ln() + self.open.sqrt() * (OPEN.ln() - m.cutoff.ln())).exp();
        Muffle { db: 20.0 * g.log10(), cutoff }
    }

    /// Le point est-il dans l'ouverture (bords compris) ?
    fn passes(&self, p: [f32; 3]) -> bool {
        let q = self.opening.to_local(p);
        (0..3).all(|i| q[i].abs() <= self.opening.half[i] + DOOR_SLACK)
    }
}

/// Le chemin d'une voix qui contourne un mur par une porte.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Via {
    /// La porte.
    pub door: u32,
    /// Le point du bord où la voix tourne : c'est de là qu'elle semble venir.
    pub point: [f32; 3],
    /// Virage, en degrés (0 : tout droit).
    pub angle: f32,
    /// Chemin en plus par rapport à la ligne droite, en mètres.
    pub extra: f32,
}

/// Ce que l'auditeur entend d'un orateur : effet, parois passées, et, si la
/// voix passe par une porte plutôt qu'à travers le mur, le chemin.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Path {
    pub muffle: Muffle,
    pub walls: usize,
    pub via: Option<Via>,
}

impl Path {
    pub const CLEAR: Path = Path { muffle: Muffle::CLEAR, walls: 0, via: None };
}

fn dist(a: [f32; 3], b: [f32; 3]) -> f32 {
    ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)).sqrt()
}

fn lerp(a: [f32; 3], b: [f32; 3], t: f32) -> [f32; 3] {
    [a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t, a[2] + (b[2] - a[2]) * t]
}

/// La géométrie connue du client.
#[derive(Default)]
pub struct World {
    walls: BTreeMap<u32, (String, Wall)>,
    rooms: BTreeMap<u32, (String, Room)>,
    doors: BTreeMap<u32, (String, Door)>,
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
        while self.walls.contains_key(&self.next) || self.rooms.contains_key(&self.next) || self.doors.contains_key(&self.next) {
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
        self.index(id, &wall);
        self.walls.insert(id, (owner.to_string(), wall));
        self.generation += 1;
        Ok(id)
    }

    /// Ajoute une porte (rangée dans la grille avec les murs).
    pub fn add_door(&mut self, owner: &str, door: Door) -> Result<u32, String> {
        if self.doors.len() >= MAX_DOORS {
            return Err(format!("trop de portes ({MAX_DOORS} au plus)"));
        }
        let id = self.next_id();
        self.index(id, &door.opening);
        self.doors.insert(id, (owner.to_string(), door));
        self.generation += 1;
        Ok(id)
    }

    /// Ouvre ou ferme une porte de `owner` (0 à 1). Faux : pas la sienne.
    pub fn set_door_open(&mut self, owner: &str, id: u32, open: f32) -> bool {
        match self.doors.get_mut(&id) {
            Some((o, d)) if o == owner && open.is_finite() => {
                d.open = open.clamp(0.0, 1.0);
                self.generation += 1;
                true
            }
            _ => false,
        }
    }

    pub fn door(&self, id: u32) -> Option<&Door> {
        self.doors.get(&id).map(|(_, d)| d)
    }

    pub fn doors(&self) -> impl Iterator<Item = (u32, &str, &Door)> {
        self.doors.iter().map(|(id, (o, d))| (*id, o.as_str(), d))
    }

    pub fn door_count(&self) -> usize {
        self.doors.len()
    }

    fn index(&mut self, id: u32, b: &Wall) {
        let (x0, y0, x1, y1) = cells(b.footprint());
        if (x1 - x0 + 1) * (y1 - y0 + 1) > MAX_CELLS {
            self.large.push(id);
        } else {
            for x in x0..=x1 {
                for y in y0..=y1 {
                    self.grid.entry((x, y)).or_default().push(id);
                }
            }
        }
    }

    fn unindex(&mut self, id: u32, b: &Wall) {
        self.large.retain(|w| *w != id);
        let (x0, y0, x1, y1) = cells(b.footprint());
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
    }

    /// Murs et portes rangés près d'une zone (x min, y min, x max, y max).
    fn near(&self, r: [f32; 4]) -> Vec<u32> {
        let (x0, y0, x1, y1) = cells(r);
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
        ids
    }

    /// Retire un mur, une porte ou une pièce, s'il appartient à `owner`.
    pub fn remove(&mut self, owner: &str, id: u32) -> bool {
        if let Some((o, d)) = self.doors.get(&id) {
            if o != owner {
                return false;
            }
            let b = d.opening;
            self.doors.remove(&id);
            self.unindex(id, &b);
            self.generation += 1;
            return true;
        }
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
        self.unindex(id, &wall);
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
            .chain(self.doors.iter().map(|(id, (o, _))| (id, o)))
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
        let mut o: Vec<String> = self
            .walls
            .values()
            .map(|(o, _)| o.clone())
            .chain(self.rooms.values().map(|(o, _)| o.clone()))
            .chain(self.doors.values().map(|(o, _)| o.clone()))
            .collect();
        o.dedup();
        o.sort();
        o.dedup();
        o
    }

    pub fn len(&self) -> usize {
        self.walls.len()
    }

    pub fn is_empty(&self) -> bool {
        self.walls.is_empty() && self.rooms.is_empty() && self.doors.is_empty()
    }

    pub fn walls(&self) -> impl Iterator<Item = (u32, &str, &Wall)> {
        self.walls.iter().map(|(id, (o, w))| (*id, o.as_str(), w))
    }

    /// Ce que subit une voix de `a` vers `b` en ligne droite, et le nombre
    /// de parois passées. Une paroi passée par une porte compte pour la
    /// porte (rien si elle est ouverte).
    pub fn between(&self, a: [f32; 3], b: [f32; 3]) -> (Muffle, usize) {
        let mut m = Muffle::CLEAR;
        if self.walls.is_empty() || !a.iter().chain(&b).all(|v| v.is_finite()) {
            return (m, 0);
        }
        if dist(a, b) > MAX_SEGMENT {
            return (m, 0);
        }
        let ids = self.near([a[0].min(b[0]), a[1].min(b[1]), a[0].max(b[0]), a[1].max(b[1])]);
        let doors: Vec<&Door> = ids.iter().filter_map(|id| self.door(*id)).collect();
        let mut n = 0;
        for id in ids {
            let Some((_, w)) = self.walls.get(&id) else { continue };
            let Some((entry, exit)) = w.hit(a, b) else { continue };
            // Chaque passage de la paroi (entrée, sortie) doit tomber dans une
            // porte ; sinon, c'est le mur. La porte la plus ouverte compte
            // en un point, le passage le plus étouffé pour la paroi.
            let mut through: Option<Muffle> = Some(Muffle::CLEAR);
            for t in [entry, exit].into_iter().flatten() {
                let p = lerp(a, b, t);
                let best = doors.iter().filter(|d| d.passes(p)).map(|d| d.muffle()).max_by(|x, y| x.db.total_cmp(&y.db));
                through = match (through, best) {
                    (Some(cur), Some(dm)) => Some(if dm.db < cur.db { dm } else { cur }),
                    _ => None,
                };
            }
            let wm = through.unwrap_or(w.material.muffle());
            if wm.is_clear() {
                continue;
            }
            n += 1;
            m.add(wm);
            if m.db <= MIN_DB {
                break;
            }
        }
        (m, n)
    }

    /// Ce que l'auditeur `a` entend de l'orateur `b` : la ligne droite à
    /// travers les murs, ou, si c'est plus fort, le détour par le bord d'une
    /// porte (diffraction).
    ///
    /// Le détour passe par le point de l'ouverture le plus proche de la
    /// ligne droite. Il perd `BEND_DB` dB et coupe les aigus vers
    /// `BEND_CUTOFF` Hz pour un virage de 90° (proportionnellement à
    /// l'angle), plus la distance en plus ; il passe ce que la porte laisse
    /// passer (entrouverte), et les murs éventuels de part et d'autre.
    pub fn hear(&self, a: [f32; 3], b: [f32; 3]) -> Path {
        let (m, n) = self.between(a, b);
        let mut best = Path { muffle: m, walls: n, via: None };
        if m.is_clear() || self.doors.is_empty() {
            return best;
        }
        let d = dist(a, b);
        if d > MAX_SEGMENT || d < 0.01 {
            return best;
        }
        // Portes candidates : de part et d'autre (l'auditeur d'un côté de son
        // plan, l'orateur de l'autre), les chemins les plus courts d'abord.
        let reach = (d * 0.5).clamp(2.0, CELL);
        let zone = [a[0].min(b[0]) - reach, a[1].min(b[1]) - reach, a[0].max(b[0]) + reach, a[1].max(b[1]) + reach];
        let mut cands: Vec<(f32, u32, [f32; 3], f32, f32)> = Vec::new();
        for id in self.near(zone) {
            let Some(door) = self.door(id) else { continue };
            let w = &door.opening;
            let (pa, pb) = (w.to_local(a), w.to_local(b));
            if pa[1] * pb[1] >= 0.0 {
                continue;
            }
            // Là où la ligne droite coupe le plan de la porte, ramené dans
            // l'ouverture (un peu en retrait du bord).
            let t = pa[1] / (pa[1] - pb[1]);
            let inset = |v: f32, h: f32| {
                let m = (h * 0.5).min(0.1);
                v.clamp(-(h - m), h - m)
            };
            let x = inset(pa[0] + (pb[0] - pa[0]) * t, w.half[0]);
            let z = inset(pa[2] + (pb[2] - pa[2]) * t, w.half[2]);
            let p = w.from_local([x, 0.0, z]);
            let len = dist(a, p) + dist(p, b);
            if len <= MAX_SEGMENT {
                cands.push((len, id, p, x, z));
            }
        }
        cands.sort_by(|x, y| x.0.total_cmp(&y.0));
        cands.truncate(MAX_DOOR_PATHS);
        for (len, id, p, x, z) in cands {
            let door = self.door(id).expect("présente");
            let w = &door.opening;
            // Les deux morceaux s'arrêtent juste devant et derrière la porte :
            // le mur qui la porte n'est compté qu'une fois, par la porte.
            let side = |y: f32| w.from_local([x, y.signum() * (w.half[1] + 0.05), z]);
            let (ea, eb) = (side(w.to_local(a)[1]), side(w.to_local(b)[1]));
            let (m1, n1) = self.between(a, ea);
            let (m2, n2) = self.between(eb, b);
            let (da, db) = (dist(a, p), dist(p, b));
            let angle = if da < 0.05 || db < 0.05 {
                0.0
            } else {
                let dot: f32 = (0..3).map(|i| (p[i] - a[i]) / da * (b[i] - p[i]) / db).sum();
                dot.clamp(-1.0, 1.0).acos().to_degrees()
            };
            let k = angle / 90.0;
            let mut pm = Muffle {
                db: (-BEND_DB * k + 20.0 * (d / len).log10()).max(MIN_DB),
                cutoff: (OPEN * (BEND_CUTOFF / OPEN).powf(k.min(2.0))).max(MIN_CUTOFF),
            };
            if pm.is_clear() {
                pm = Muffle::CLEAR;
            }
            pm.add(door.muffle());
            pm.add(m1);
            pm.add(m2);
            if pm.db > best.muffle.db {
                best = Path { muffle: pm, walls: n1 + n2, via: Some(Via { door: id, point: p, angle, extra: len - d }) };
            }
        }
        best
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
        // Une porte dans chacun : le détour aussi ne regarde que les proches.
        for i in 0..4000 {
            let x = (i % 100) as f32 * 30.0;
            let y = (i / 100) as f32 * 30.0;
            let d = Wall::segment([x + 4.0, y], [x + 4.8, y], 0.0, 2.2, 0.4, Material::Wood).unwrap();
            w.add_door("c", Door::new(d, 1.0).unwrap()).unwrap();
        }
        assert!(w.add_door("c", Door::new(concrete_wall_at_x(0.0), 1.0).unwrap()).is_err(), "plafond");
        let t = std::time::Instant::now();
        for _ in 0..10_000 {
            w.hear([3.6, -1.0, 1.0], [3.6, 1.0, 1.0]);
        }
        assert!(t.elapsed().as_millis() < 1500, "{:?}", t.elapsed());
        assert!(w.hear([3.6, -1.0, 1.0], [3.6, 1.0, 1.0]).via.is_some());
    }

    /// Mur de béton le long de l'axe y (x = 0), porte en bois de 1 m au
    /// milieu, 2,2 m de haut, un peu plus épaisse que le mur.
    fn wall_with_door(open: f32) -> (World, u32) {
        let mut w = World::default();
        w.add("r", Wall::segment([0.0, -5.0], [0.0, 5.0], 0.0, 3.0, 0.3, Material::Concrete).unwrap()).unwrap();
        let door = Door::new(Wall::segment([0.0, -0.5], [0.0, 0.5], 0.0, 2.2, 0.5, Material::Wood).unwrap(), open).unwrap();
        let id = w.add_door("r", door).unwrap();
        (w, id)
    }

    const EAR: f32 = 1.6;

    #[test]
    fn straight_through_a_door() {
        let (a, b) = ([-3.0, 0.0, EAR], [3.0, 0.0, EAR]);
        let (open, _) = wall_with_door(1.0);
        assert_eq!(open.between(a, b), (Muffle::CLEAR, 0), "porte ouverte");
        assert_eq!(open.hear(a, b), Path::CLEAR);
        let (closed, id) = wall_with_door(0.0);
        assert_eq!(closed.between(a, b), (Material::Wood.muffle(), 1), "porte fermée : le bois, pas le béton");
        let (ajar, _) = wall_with_door(0.3);
        let m = ajar.between(a, b).0;
        assert!(m.db > Material::Wood.muffle().db && m.db < -2.0, "entrouverte : {m:?}");
        assert!(m.cutoff > Material::Wood.muffle().cutoff && m.cutoff < OPEN);
        // Au-dessus de la porte : le béton.
        assert_eq!(open.between([-3.0, 0.0, 2.6], [3.0, 0.0, 2.6]).0, Material::Concrete.muffle());
        // Ouvrir, fermer : seulement la resource qui l'a posée.
        let mut w = closed;
        assert!(!w.set_door_open("autre", id, 1.0));
        assert!(w.set_door_open("r", id, 1.0));
        assert_eq!(w.between(a, b), (Muffle::CLEAR, 0));
        assert!(w.remove("r", id));
        assert_eq!(w.between(a, b).0, Material::Concrete.muffle());
        assert_eq!(w.door_count(), 0);
    }

    /// L'orateur est caché par le mur, mais la porte est ouverte à côté : sa
    /// voix la contourne. Plus le virage est serré, plus elle est faible et
    /// sourde ; elle semble venir du bord de la porte.
    #[test]
    fn diffraction_around_the_door_edge() {
        let (w, id) = wall_with_door(1.0);
        let a = [-3.0, 0.0, EAR];
        let b = [3.0, 4.0, EAR];
        assert_eq!(w.between(a, b).0, Material::Concrete.muffle(), "la ligne droite passe dans le béton");
        let p = w.hear(a, b);
        let v = p.via.expect("par la porte");
        assert_eq!(v.door, id);
        assert!((v.point[0]).abs() < 1e-4 && (v.point[1] - 0.4).abs() < 1e-3 && (v.point[2] - EAR).abs() < 1e-3, "{v:?}");
        assert!((v.angle - 42.7).abs() < 1.0, "{v:?}");
        assert!((v.extra - (7.72 - 7.21)).abs() < 0.05, "{v:?}");
        // ~4,7 dB de virage, ~0,6 dB de chemin en plus.
        assert!((p.muffle.db + 5.3).abs() < 0.5, "{p:?}");
        assert!(p.muffle.cutoff > 4_000.0 && p.muffle.cutoff < 7_000.0, "{p:?}");
        assert_eq!(p.walls, 0);
        // Juste derrière le mur : virage plus serré, plus faible, plus sourd.
        let tight = w.hear(a, [0.5, 4.0, EAR]);
        assert!(tight.via.unwrap().angle > 70.0, "{tight:?}");
        assert!(tight.muffle.db < p.muffle.db - 1.0 && tight.muffle.cutoff < p.muffle.cutoff, "{tight:?}");
        assert!(tight.muffle.db > Material::Concrete.muffle().db);
        // Porte fermée : le détour passe la porte (bois), toujours mieux que
        // le béton, mais bien plus faible qu'ouverte.
        let (closed, _) = wall_with_door(0.0);
        let c = closed.hear(a, b);
        assert!(c.via.is_some() && c.muffle.db < p.muffle.db - 5.0 && c.muffle.db > Material::Concrete.muffle().db, "{c:?}");
        // Presque en face de l'ouverture : presque rien (continu avec la ligne
        // droite qui y passe).
        let edge = w.hear(a, [3.0, 0.9, EAR]);
        assert!(edge.muffle.db > -1.5, "{edge:?}");
        assert_eq!(w.hear(a, [3.0, 0.5, EAR]), Path::CLEAR);
        // Du même côté du mur : pas de porte.
        assert_eq!(w.hear(a, [-3.0, 4.0, EAR]), Path::CLEAR);
    }

    /// Toute la scène tournée de 37° : même résultat, point tourné.
    #[test]
    fn diffraction_is_rotation_invariant() {
        let rot = |p: [f32; 3]| {
            let (s, c) = 37f32.to_radians().sin_cos();
            [c * p[0] - s * p[1], s * p[0] + c * p[1], p[2]]
        };
        let (w, _) = wall_with_door(1.0);
        let mut r = World::default();
        r.add("r", Wall::segment([0.0, -5.0], [0.0, 5.0], 0.0, 3.0, 0.3, Material::Concrete).map(|mut x| {
            x.center = rot(x.center);
            x.heading += 37.0;
            x
        }).unwrap()).unwrap();
        let mut d = Wall::segment([0.0, -0.5], [0.0, 0.5], 0.0, 2.2, 0.5, Material::Wood).unwrap();
        d.center = rot(d.center);
        d.heading += 37.0;
        r.add_door("r", Door::new(d, 1.0).unwrap()).unwrap();
        let (a, b) = ([-3.0, 0.0, EAR], [3.0, 4.0, EAR]);
        let (p, q) = (w.hear(a, b), r.hear(rot(a), rot(b)));
        assert!((p.muffle.db - q.muffle.db).abs() < 0.05, "{p:?} {q:?}");
        let (vp, vq) = (rot(p.via.unwrap().point), q.via.unwrap().point);
        assert!((0..3).all(|i| (vp[i] - vq[i]).abs() < 1e-3), "{vp:?} {vq:?}");
    }

    /// Un garage (volume fermé en béton) avec une porte : on entend par la
    /// porte, en face ou de biais ; un mur de plus sur le détour le compte.
    #[test]
    fn garage_with_a_door() {
        let mut w = World::default();
        w.add("r", Wall::new([10.0, 0.0, 1.5], [6.0, 6.0, 3.0], 0.0, Material::Concrete).unwrap()).unwrap();
        w.add_door("r", Door::new(Wall::segment([7.0, -0.6], [7.0, 0.6], 0.0, 2.2, 0.5, Material::Wood).unwrap(), 1.0).unwrap()).unwrap();
        let inside = [10.0, 0.0, EAR];
        assert_eq!(w.hear([4.0, 0.0, EAR], inside), Path::CLEAR, "en face de la porte");
        let side = w.hear([4.0, 3.0, EAR], inside);
        assert!(side.via.is_some() && side.muffle.db > -10.0, "{side:?}");
        // Une cloison dehors, entre l'auditeur et la porte.
        w.add("r", Wall::segment([5.5, 0.0], [5.5, 4.0], 0.0, 3.0, 0.1, Material::Drywall).unwrap()).unwrap();
        let behind = w.hear([4.0, 3.0, EAR], inside);
        assert_eq!(behind.walls, 1, "{behind:?}");
        assert!(behind.muffle.db < side.muffle.db - 10.0, "{behind:?}");
        assert_eq!(w.remove_owner("r"), 3);
        assert!(w.is_empty() && w.grid.is_empty());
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
