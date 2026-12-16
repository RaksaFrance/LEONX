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
//!
//! ## Couloirs
//!
//! Un **couloir** est une ligne brisée (points au sol), d'une largeur et
//! d'une hauteur. Il ne bloque rien (ses murs se décrivent à part), mais :
//!
//! - **il guide la voix** : ses parois la renvoient au lieu de la laisser
//!   s'étaler, elle porte mieux qu'en plein air, d'autant plus que le chemin
//!   y est long, moins ce que les parois absorbent (jusqu'à
//!   [`MAX_GAIN_DB`]) ;
//! - **ses angles sont des passages** : la voix tourne au coin d'un couloir
//!   en L, plus facilement qu'au bord d'une porte (le mur d'en face la
//!   renvoie dans l'autre branche).
//!
//! Les **croisements** (en T, en X, deux couloirs bout à bout) sont trouvés
//! tout seuls ([`Junction`]). Ce sont aussi des passages, et la voix s'y
//! partage entre les branches : celle qui les longe tout droit y perd aussi.
//!
//! ## Escaliers
//!
//! Un **escalier** relie deux paliers, d'un étage à l'autre. Sa cage perce
//! les dalles (boîtes plates) au-dessus de la volée : une ligne qui y passe
//! n'est pas étouffée par la dalle. C'est aussi un passage pour la
//! recherche de chemin : la voix tourne sur un palier, monte ou descend la
//! volée, tourne sur l'autre palier ; la cage la guide comme un couloir.
//!
//! Une **cage d'escalier** dessert plusieurs étages : un puits vertical
//! (une boîte au sol) et la liste des niveaux des sols. Elle perce toutes les
//! dalles qu'elle traverse. La voix y entre au palier de l'étage de
//! l'auditeur, monte ou descend le puits, en sort au palier de l'étage de
//! l'orateur : un virage à chaque palier, une perte par étage passé (les
//! volées et paliers masquent en partie le jour de l'escalier), et le puits
//! la guide comme un couloir. Les escaliers et cages sont cherchés jusqu'à
//! 24 m autour des joueurs.
//!
//! Une cage est aussi une **pièce** (de même numéro) : son puits résonne.
//! Son acoustique (`cage_escalier`) se déduit de sa forme et de ses parois
//! (formule de Sabine : RT60 = 0,161·V / (S·α)) ; une resource peut la
//! remplacer. Dans le puits, c'est la plus petite pièce : elle l'emporte sur
//! le bâtiment autour. Hors du puits, sa traîne s'entend depuis le palier de
//! son étage, étouffée par ce qui l'en sépare. Ses premières réflexions
//! viennent des paliers et demi-paliers tout proches (voir `early`).

use crate::fx::{Biquad, OPEN};
use crate::early::Plate;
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
/// Portes seules essayées au plus pour un chemin (les plus proches d'abord).
const MAX_DOOR_PATHS: usize = 8;
/// Passages au plus dans un détour (portes, angles et croisements de
/// couloir, escaliers).
pub const MAX_CHAIN: usize = 5;
/// Passages proches (portes, angles) retenus pour chercher les détours.
pub const MAX_DOOR_NODES: usize = 12;
/// Détours par plusieurs portes recalculés exactement.
const MAX_EXACT_CHAINS: usize = 4;
/// Les centres des portes tournent plus que les vrais points de passage :
/// une chaîne n'est abandonnée que si elle perd déjà autant de plus.
const SEARCH_SLACK_DB: f32 = 6.0;
/// Marge autour d'une porte pour dire qu'une ligne y passe (m).
const DOOR_SLACK: f32 = 0.02;
/// Demi-taille maximale d'une boîte, en mètres.
pub const MAX_HALF: f32 = 500.0;
/// Atténuation maximale cumulée, en dB : au-delà, inutile de calculer.
pub const MIN_DB: f32 = -40.0;
/// Gain maximal apporté par les couloirs, en dB.
pub const MAX_GAIN_DB: f32 = 6.0;
/// Couloirs au plus.
pub const MAX_CORRIDORS: usize = 1_000;
/// Escaliers au plus.
pub const MAX_STAIRS: usize = 1_000;
/// Hauteur de la position d'un joueur au-dessus du sol (m), comme dans GTA :
/// un palier d'escalier se donne au sol, la voix y passe à cette hauteur.
pub const STAND_HEIGHT: f32 = 1.0;
/// Hauteur libre au-dessus d'une volée d'escalier, pour son guide (m).
const STAIR_HEADROOM: f32 = 2.5;
/// Cages d'escalier au plus, et étages d'une cage.
pub const MAX_STAIRWELLS: usize = 1_000;
pub const MAX_WELL_FLOORS: usize = 100;
/// Par étage passé dans une cage : perte (dB) et part des aigus gardée.
pub const WELL_FLOOR_DB: f32 = 1.5;
pub const WELL_FLOOR_CUTOFF: f32 = 0.85;
/// Escaliers et cages : cherchés jusqu'à cette distance des joueurs.
const STAIR_REACH: f32 = 24.0;
/// Un escalier simple renvoie la voix de ceux qui en sont à moins de ça (m).
pub const STAIRS_ECHO_REACH: f32 = 8.0;
/// Part du puits que couvre un palier d'étage (avec le départ des volées),
/// et un demi-palier entre deux étages : le reste est le jour de l'escalier.
pub const LANDING_COVER: f32 = 0.5;
pub const HALF_LANDING_COVER: f32 = 0.25;
/// Épaisseur d'un palier et d'un demi-palier.
const LANDING_THICKNESS: f32 = 0.3;
const HALF_LANDING_THICKNESS: f32 = 0.2;
/// Points d'un couloir au plus.
pub const MAX_CORRIDOR_POINTS: usize = 32;
/// Angle de couloir : perte pour un virage de 90° (dB). Moins qu'au bord
/// d'une porte : le mur d'en face renvoie la voix dans l'autre branche.
pub const CORNER_DB: f32 = 4.0;
/// Angle de couloir : coupure des aigus pour un virage de 90° (Hz).
pub const CORNER_CUTOFF: f32 = 4_000.0;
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
    /// En dB : négatif (étouffé) ; positif seulement par un couloir, qui
    /// guide la voix (jusqu'à [`MAX_GAIN_DB`]).
    pub db: f32,
    /// Fréquence de coupure du passe-bas, en Hz.
    pub cutoff: f32,
}

impl Muffle {
    pub const CLEAR: Muffle = Muffle { db: 0.0, cutoff: OPEN };

    pub fn is_clear(&self) -> bool {
        self.db.abs() < 0.01 && self.cutoff >= OPEN
    }

    /// Ajoute une traversée : les dB s'additionnent, et chaque obstacle de
    /// plus coupe encore un peu les aigus.
    pub fn add(&mut self, m: Muffle) {
        if m.is_clear() {
            return;
        }
        let cutoff = if self.is_clear() { m.cutoff } else { self.cutoff.min(m.cutoff) * 0.7 };
        self.db = (self.db + m.db).clamp(MIN_DB, MAX_GAIN_DB);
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

/// Un passage sur le chemin d'une voix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hop {
    /// Une porte (son numéro).
    Door(u32),
    /// L'angle `vertex` (indice de son point) du couloir `corridor`.
    Corner { corridor: u32, vertex: u8 },
    /// Un croisement de couloirs (son numéro).
    Junction(u32),
    /// Un escalier ; `up` : la voix le monte en allant de l'auditeur vers
    /// l'orateur (l'auditeur est en bas).
    Stairs { stairs: u32, up: bool },
    /// Une cage d'escalier, de l'étage `from` (celui de l'auditeur) à
    /// l'étage `to` (celui de l'orateur), comptés depuis le plus bas (0).
    Well { well: u32, from: u8, to: u8 },
}

impl Hop {
    /// Escalier ou cage : on ne le prend qu'une fois par chemin.
    fn vertical(self) -> Option<u32> {
        match self {
            Hop::Stairs { stairs, .. } => Some(stairs),
            Hop::Well { well, .. } => Some(well),
            _ => None,
        }
    }
}

/// Guide d'un conduit (couloir, cage d'escalier) de section `width` ×
/// `height` sur `len` mètres : voir [`Corridor::guide_db`].
fn guide_db(width: f32, height: f32, reflectivity: f32, len: f32) -> f32 {
    let l0 = (width * height).sqrt();
    let alpha = 1.5 * (1.0 - reflectivity) / width.min(height);
    (10.0 * (1.0 + len.max(0.0) / l0).log10() - alpha * len.max(0.0)).clamp(0.0, MAX_GAIN_DB)
}

/// Un escalier entre deux étages.
#[derive(Debug, Clone, PartialEq)]
pub struct Stairs {
    /// Palier du bas et palier du haut, au sol.
    pub bottom: [f32; 3],
    pub top: [f32; 3],
    pub width: f32,
    /// Part du son renvoyée par les parois de la cage (0 à 0,95).
    pub reflectivity: f32,
    /// La cage : du sol du bas à un peu au-dessus du sol du haut, sur toute
    /// la volée (paliers compris). Elle perce les dalles qu'elle traverse.
    well: Wall,
    /// La volée vue comme une pièce, du sol du bas à une hauteur de plafond
    /// au-dessus du palier du haut : elle résonne.
    room: Room,
    /// Acoustique donnée : l'escalier est une pièce à part entière. Sinon,
    /// il ne résonne que hors de toute pièce (un escalier ouvert sonne dans
    /// la salle où il est).
    enclosed: bool,
}

impl Stairs {
    pub fn new(bottom: [f32; 3], top: [f32; 3], width: f32, reflectivity: f32) -> Result<Self, String> {
        if !bottom.iter().chain(&top).chain([&width, &reflectivity]).all(|v| v.is_finite()) {
            return Err("valeurs invalides".into());
        }
        let rise = top[2] - bottom[2];
        let run = dist2([bottom[0], bottom[1]], [top[0], top[1]]);
        if !(1.0..=10.0).contains(&rise) || !(0.5..=30.0).contains(&run) || !(0.6..=10.0).contains(&width) || !(0.0..=0.95).contains(&reflectivity) {
            return Err("escalier invalide : de 1 à 10 m de haut, volée de 0,5 à 30 m, largeur de 0,6 à 10 m, réflectivité de 0 à 0,95 (le palier du haut plus haut que celui du bas)".into());
        }
        let (z0, z1) = (bottom[2] + 0.1, top[2] + 0.5);
        let heading = (top[1] - bottom[1]).atan2(top[0] - bottom[0]).to_degrees();
        let center = [(bottom[0] + top[0]) / 2.0, (bottom[1] + top[1]) / 2.0, (z0 + z1) / 2.0];
        let well = Wall::new(center, [run + width, width, z1 - z0], heading, Material::Glass)?;
        let z2 = top[2] + STAIR_HEADROOM;
        let area = Wall::new([center[0], center[1], (z0 + z2) / 2.0], [run + width, width, z2 - z0], heading, Material::Glass)?;
        let mut acoustics = shaft_acoustics([width, run + width], z2 - z0, reflectivity);
        acoustics.name = "escalier".into();
        let room = Room { area, acoustics };
        Ok(Stairs { bottom, top, width, reflectivity, well, room, enclosed: false })
    }

    /// Remplace l'acoustique tirée de la forme de la volée : l'escalier
    /// devient une pièce à part entière (cage fermée), même dans une autre.
    pub fn with_acoustics(mut self, acoustics: Acoustics) -> Self {
        self.room.acoustics = acoustics;
        self.enclosed = true;
        self
    }

    /// La volée vue comme une pièce.
    pub fn room(&self) -> &Room {
        &self.room
    }

    /// Pièce à part entière (acoustique donnée) ?
    pub fn is_enclosed(&self) -> bool {
        self.enclosed
    }

    /// Où l'on entend la volée résonner depuis `ear` : sur la volée, au plus
    /// près (à hauteur d'oreille au-dessus des marches).
    pub fn flight_point(&self, ear: [f32; 3]) -> [f32; 3] {
        let (b, t) = (self.bottom, self.top);
        let d = [t[0] - b[0], t[1] - b[1]];
        let k = if ear.iter().all(|v| v.is_finite()) {
            (((ear[0] - b[0]) * d[0] + (ear[1] - b[1]) * d[1]) / (d[0] * d[0] + d[1] * d[1]).max(1e-6)).clamp(0.0, 1.0)
        } else {
            0.0
        };
        [b[0] + k * d[0], b[1] + k * d[1], b[2] + k * (t[2] - b[2]) + STAND_HEIGHT]
    }

    /// Où passe la voix sur le palier du bas ou du haut.
    fn landing(&self, top: bool) -> [f32; 3] {
        let p = if top { self.top } else { self.bottom };
        [p[0], p[1], p[2] + STAND_HEIGHT]
    }

    /// Ce que la cage apporte à une voix qui y parcourt `len` mètres.
    pub fn guide_db(&self, len: f32) -> f32 {
        guide_db(self.width, STAIR_HEADROOM, self.reflectivity, len)
    }

    /// Le point est-il dans la cage ?
    pub fn contains(&self, p: [f32; 3]) -> bool {
        self.well.contains(p)
    }
}

/// Acoustique d'un puits de `size` au sol et `height` de haut, aux parois
/// renvoyant `reflectivity` du son. Formule de Sabine, avec une absorption
/// moyenne α = 0,03 + 0,2·(1 - réflectivité) : le béton nu absorbe peu, mais
/// volées, rampes et ouvertures sur les étages en prennent leur part.
fn shaft_acoustics(size: [f32; 2], height: f32, reflectivity: f32) -> Acoustics {
    let (w, l, h) = (size[0], size[1], height);
    let (v, s) = (w * l * h, 2.0 * (w * l + w * h + l * h));
    let alpha = 0.03 + 0.2 * (1.0 - reflectivity);
    let mut a = Acoustics::preset("cage_escalier").expect("préréglage");
    a.rt60 = (0.161 * v / (s * alpha)).clamp(0.3, 6.0);
    // Premier écho : d'une paroi à l'autre ; plus haut, plus espacés.
    a.predelay_ms = (w.min(l) / 343.0 * 1000.0).clamp(3.0, 40.0);
    a.size = (0.6 + h / 25.0).clamp(0.5, 2.0);
    a.reflectivity = reflectivity;
    a
}

/// Une cage d'escalier sur plusieurs étages : un puits vertical posé au sol
/// (centre, taille, cap) et les niveaux des sols qu'il dessert.
#[derive(Debug, Clone, PartialEq)]
pub struct Stairwell {
    pub center: [f32; 2],
    pub size: [f32; 2],
    pub heading: f32,
    /// Niveau du sol de chaque étage desservi, du plus bas au plus haut.
    pub floors: Vec<f32>,
    pub reflectivity: f32,
    /// Le puits : du sol du bas à une hauteur de plafond au-dessus du sol du
    /// haut. Il perce les dalles qu'il traverse.
    shaft: Wall,
    /// Le puits vu comme une pièce : il résonne.
    room: Room,
    /// Sol, paliers, demi-paliers et plafond : ce qui renvoie la voix dans
    /// le puits (premières réflexions).
    plates: Vec<Plate>,
    /// Les escaliers déclarés dans le puits (leurs numéros) : leurs
    /// paliers remplacent les demi-paliers supposés.
    flights: Vec<u32>,
}

/// Marge pour reconnaître un palier d'escalier au niveau d'un étage, en m.
const FLOOR_SLACK: f32 = 0.3;

impl Stairwell {
    pub fn new(center: [f32; 2], size: [f32; 2], heading: f32, floors: Vec<f32>, reflectivity: f32) -> Result<Self, String> {
        if !center.iter().chain(&size).chain(&floors).chain([&heading, &reflectivity]).all(|v| v.is_finite()) {
            return Err("valeurs invalides".into());
        }
        if !(2..=MAX_WELL_FLOORS).contains(&floors.len())
            || floors.windows(2).any(|f| !(2.0..=10.0).contains(&(f[1] - f[0])))
            || !size.iter().all(|s| (1.5..=20.0).contains(s))
            || !(0.0..=0.95).contains(&reflectivity)
        {
            return Err(format!(
                "cage d'escalier invalide : de 2 à {MAX_WELL_FLOORS} étages, de 2 à 10 m l'un au-dessus de l'autre (du plus bas au plus haut), puits de 1,5 à 20 m de côté, réflectivité de 0 à 0,95"
            ));
        }
        let (z0, z1) = (floors[0] + 0.1, floors[floors.len() - 1] + STAIR_HEADROOM);
        let shaft = Wall::new([center[0], center[1], (z0 + z1) / 2.0], [size[0], size[1], z1 - z0], heading, Material::Glass)?;
        let room = Room { area: shaft, acoustics: shaft_acoustics(size, z1 - z0, reflectivity) };
        let mut well = Stairwell { center, size, heading, floors, reflectivity, shaft, room, plates: Vec::new(), flights: Vec::new() };
        well.fit(&[]);
        Ok(well)
    }

    /// Un escalier simple est-il dans le puits ? Le milieu de sa volée au
    /// sol dans le puits, ses paliers entre le plus bas et le plus haut
    /// étage.
    pub fn holds(&self, st: &Stairs) -> bool {
        let mid = [(st.bottom[0] + st.top[0]) / 2.0, (st.bottom[1] + st.top[1]) / 2.0, self.shaft.center[2]];
        let q = self.shaft.to_local(mid);
        let (lo, hi) = (self.floors[0] - FLOOR_SLACK, self.floors[self.floors.len() - 1] + FLOOR_SLACK);
        q[0].abs() <= self.shaft.half[0] && q[1].abs() <= self.shaft.half[1] && st.bottom[2] >= lo && st.top[2] <= hi
    }

    /// Recalcule les plaques avec les escaliers `flights` déclarés dans le
    /// puits. Sol du bas, puis à chaque étage un palier, et le plafond du
    /// puits. Entre deux étages :
    /// - sans volée déclarée, un demi-palier supposé à mi-hauteur (escalier à
    ///   deux volées, tournant à mi-hauteur) ;
    /// - sinon, les paliers des volées qui ne sont pas au niveau d'un étage
    ///   (aucun pour une volée droite d'un étage à l'autre). Chacun couvre le
    ///   puits sur sa largeur, en travers de son petit côté.
    fn fit(&mut self, flights: &[(u32, &Stairs)]) {
        let floors = &self.floors;
        let z1 = floors[floors.len() - 1] + STAIR_HEADROOM;
        let (short, area) = (self.size[0].min(self.size[1]), self.size[0] * self.size[1]);
        let mut plates = vec![Plate { top: floors[0], bottom: f32::NEG_INFINITY, cover: 1.0 }];
        for f in floors.windows(2) {
            let (f0, f1) = (f[0], f[1]);
            let here: Vec<&Stairs> = flights.iter().map(|(_, s)| *s).filter(|s| s.bottom[2] >= f0 - FLOOR_SLACK && s.top[2] <= f1 + FLOOR_SLACK).collect();
            if here.is_empty() {
                let mid = (f0 + f1) / 2.0;
                plates.push(Plate { top: mid, bottom: mid - HALF_LANDING_THICKNESS, cover: HALF_LANDING_COVER });
            } else {
                // (altitude, largeur) des paliers entre deux étages, du bas
                // vers le haut ; deux volées qui s'y rejoignent : un seul.
                let mut mids: Vec<(f32, f32)> = here
                    .iter()
                    .flat_map(|s| [(s.bottom[2], s.width), (s.top[2], s.width)])
                    .filter(|(z, _)| *z > f0 + FLOOR_SLACK && *z < f1 - FLOOR_SLACK)
                    .collect();
                mids.sort_by(|a, b| a.0.total_cmp(&b.0));
                let mut merged: Vec<(f32, f32)> = Vec::new();
                for (z, w) in mids {
                    match merged.last_mut() {
                        Some(last) if z - last.0 < FLOOR_SLACK => last.1 = last.1.max(w),
                        _ => merged.push((z, w)),
                    }
                }
                for (z, w) in merged {
                    plates.push(Plate { top: z, bottom: z - HALF_LANDING_THICKNESS, cover: (w * short / area).clamp(0.1, 0.9) });
                }
            }
            plates.push(Plate { top: f1, bottom: f1 - LANDING_THICKNESS, cover: LANDING_COVER });
        }
        plates.push(Plate { top: f32::INFINITY, bottom: z1, cover: 1.0 });
        self.plates = plates;
        self.flights = flights.iter().map(|(id, _)| *id).collect();
    }

    /// Les escaliers déclarés dans le puits (leurs numéros).
    pub fn flights(&self) -> &[u32] {
        &self.flights
    }

    /// Remplace l'acoustique tirée de la forme du puits.
    pub fn with_acoustics(mut self, acoustics: Acoustics) -> Self {
        self.room.acoustics = acoustics;
        self
    }

    /// Le puits vu comme une pièce.
    pub fn room(&self) -> &Room {
        &self.room
    }

    /// Ce qui renvoie la voix dans le puits : sol, paliers, demi-paliers,
    /// plafond, du bas vers le haut.
    pub fn plates(&self) -> &[Plate] {
        &self.plates
    }

    /// L'étage où l'on se tient, pour une oreille à l'altitude `z` (à
    /// [`STAND_HEIGHT`] au-dessus du sol, un peu de marge pour un joueur
    /// accroupi ou dans les marches). None : sous le plus bas, ou bien
    /// au-dessus du toit de la cage.
    pub fn floor_of(&self, z: f32) -> Option<usize> {
        let feet = z - STAND_HEIGHT + 0.6;
        if !z.is_finite() || z > self.floors[self.floors.len() - 1] + STAIR_HEADROOM + 2.0 {
            return None;
        }
        self.floors.iter().rposition(|f| *f <= feet)
    }

    /// Où passe la voix sur le palier de l'étage `k` (au milieu du puits).
    fn landing(&self, k: usize) -> [f32; 3] {
        let k = k.min(self.floors.len() - 1);
        [self.center[0], self.center[1], self.floors[k] + STAND_HEIGHT]
    }

    /// Ce que le puits apporte à une voix qui y parcourt `len` mètres.
    pub fn guide_db(&self, len: f32) -> f32 {
        guide_db(self.size[0].min(self.size[1]), self.size[0].max(self.size[1]), self.reflectivity, len)
    }

    /// Ce que coûtent `n` étages passés.
    pub fn floors_muffle(n: usize) -> Muffle {
        if n == 0 {
            return Muffle::CLEAR;
        }
        Muffle { db: -WELL_FLOOR_DB * n as f32, cutoff: OPEN * WELL_FLOOR_CUTOFF.powi(n.min(30) as i32) }
    }

    /// Le point est-il dans le puits ?
    pub fn contains(&self, p: [f32; 3]) -> bool {
        self.shaft.contains(p)
    }
}

/// Un croisement de couloirs : en T (l'un finit dans l'autre), en X (ils se
/// traversent), ou deux couloirs bout à bout.
///
/// La voix qui arrive par une branche s'y partage entre toutes les autres.
/// Pour des ondes guidées, la part qui passe de la branche i à la branche j
/// vaut 4·Si·Sj / (ΣS)², S étant la section de chaque branche : 4/9
/// (-3,5 dB) dans chaque sortie d'un T de branches égales, 1/4 (-6 dB) dans
/// un X, tout (0 dB) entre deux couloirs bout à bout.
#[derive(Debug, Clone, PartialEq)]
pub struct Junction {
    /// Au sol (x, y).
    pub point: [f32; 2],
    /// Sol et plafond communs.
    pub floor: f32,
    pub top: f32,
    /// Couloirs qui s'y rejoignent : (numéro, branches (1 : il y finit,
    /// 2 : il le traverse), section en m²).
    pub arms: Vec<(u32, u8, f32)>,
}

impl Junction {
    /// Ce qui passe d'une branche du couloir `from` à une branche du
    /// couloir `to` (le même : tout droit), en dB.
    pub fn split_db(&self, from: u32, to: u32) -> f32 {
        let total: f32 = self.arms.iter().map(|(_, n, s)| *n as f32 * s).sum();
        let s = |c: u32| self.arms.iter().find(|(id, _, _)| *id == c).map(|a| a.2);
        match (s(from), s(to)) {
            (Some(si), Some(so)) if total > 0.0 => (10.0 * (4.0 * si * so / (total * total)).log10()).min(0.0),
            _ => 0.0,
        }
    }

    /// Le croisement à la hauteur `ear` (ramenée entre sol et plafond).
    fn at(&self, ear: f32) -> [f32; 3] {
        [self.point[0], self.point[1], ear.clamp(self.floor + 0.1, (self.top - 0.1).max(self.floor + 0.1))]
    }
}

fn dist2(a: [f32; 2], b: [f32; 2]) -> f32 {
    ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2)).sqrt()
}

/// Le point du segment `a`–`b` le plus proche de `p` (au sol).
fn closest_on_segment(a: [f32; 2], b: [f32; 2], p: [f32; 2]) -> [f32; 2] {
    let (dx, dy) = (b[0] - a[0], b[1] - a[1]);
    let l2 = dx * dx + dy * dy;
    let t = if l2 < 1e-9 { 0.0 } else { (((p[0] - a[0]) * dx + (p[1] - a[1]) * dy) / l2).clamp(0.0, 1.0) };
    [a[0] + dx * t, a[1] + dy * t]
}

/// Où les segments `a`–`b` et `c`–`d` se coupent (au sol), s'ils se coupent.
fn segments_cross(a: [f32; 2], b: [f32; 2], c: [f32; 2], d: [f32; 2]) -> Option<[f32; 2]> {
    let (r, s) = ([b[0] - a[0], b[1] - a[1]], [d[0] - c[0], d[1] - c[1]]);
    let den = r[0] * s[1] - r[1] * s[0];
    if den.abs() < 1e-9 {
        return None;
    }
    let (qx, qy) = (c[0] - a[0], c[1] - a[1]);
    let t = (qx * s[1] - qy * s[0]) / den;
    let u = (qx * r[1] - qy * r[0]) / den;
    ((0.0..=1.0).contains(&t) && (0.0..=1.0).contains(&u)).then(|| [a[0] + r[0] * t, a[1] + r[1] * t])
}

/// Le chemin d'une voix qui contourne les murs, par des portes ou les
/// angles d'un couloir.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Via {
    /// Le point du premier passage (côté auditeur) : c'est de là que la
    /// voix semble venir.
    pub point: [f32; 3],
    /// Virages additionnés, en degrés (0 : tout droit).
    pub angle: f32,
    /// Chemin en plus par rapport à la ligne droite, en mètres.
    pub extra: f32,
    /// Les passages, de l'auditeur vers l'orateur.
    pub chain: [Option<Hop>; MAX_CHAIN],
}

impl Via {
    /// Les passages, de l'auditeur vers l'orateur.
    pub fn hops(&self) -> impl Iterator<Item = Hop> + '_ {
        self.chain.iter().flatten().copied()
    }

    /// Les portes passées, de l'auditeur vers l'orateur.
    pub fn doors(&self) -> impl Iterator<Item = u32> + '_ {
        self.hops().filter_map(|h| match h {
            Hop::Door(d) => Some(d),
            _ => None,
        })
    }

    /// La porte par où la voix arrive, si le premier passage en est une.
    pub fn door(&self) -> Option<u32> {
        match self.chain[0] {
            Some(Hop::Door(d)) => Some(d),
            _ => None,
        }
    }
}

/// Un couloir : une ligne brisée au sol, d'une largeur et d'une hauteur.
#[derive(Debug, Clone, PartialEq)]
pub struct Corridor {
    /// Points au sol (x, y), dans l'ordre.
    pub points: Vec<[f32; 2]>,
    /// Altitude du sol.
    pub z: f32,
    pub width: f32,
    pub height: f32,
    /// Part du son renvoyée par les parois (0 à 0,95).
    pub reflectivity: f32,
    /// Une boîte par tronçon, prolongée d'une demi-largeur à chaque bout
    /// (les angles sont couverts).
    segments: Vec<Wall>,
    /// Emprise au sol (x min, y min, x max, y max).
    bounds: [f32; 4],
}

impl Corridor {
    pub fn new(points: Vec<[f32; 2]>, z: f32, width: f32, height: f32, reflectivity: f32) -> Result<Self, String> {
        if !(2..=MAX_CORRIDOR_POINTS).contains(&points.len()) {
            return Err(format!("un couloir a de 2 à {MAX_CORRIDOR_POINTS} points"));
        }
        if !points.iter().flatten().chain([&z, &width, &height, &reflectivity]).all(|v| v.is_finite()) {
            return Err("valeurs invalides".into());
        }
        if !(0.5..=20.0).contains(&width) || !(1.0..=20.0).contains(&height) || !(0.0..=0.95).contains(&reflectivity) {
            return Err("couloir invalide : largeur de 0,5 à 20 m, hauteur de 1 à 20 m, réflectivité de 0 à 0,95".into());
        }
        let mut segments = Vec::new();
        for w in points.windows(2) {
            let (dx, dy) = (w[1][0] - w[0][0], w[1][1] - w[0][1]);
            let len = (dx * dx + dy * dy).sqrt();
            if len < 0.5 {
                return Err("tronçon de couloir trop court (0,5 m au moins)".into());
            }
            let (ux, uy) = (dx / len * width / 2.0, dy / len * width / 2.0);
            segments.push(Wall::segment([w[0][0] - ux, w[0][1] - uy], [w[1][0] + ux, w[1][1] + uy], z, height, width, Material::Glass)?);
        }
        let mut bounds = [f32::INFINITY, f32::INFINITY, f32::NEG_INFINITY, f32::NEG_INFINITY];
        for s in &segments {
            let f = s.footprint();
            bounds = [bounds[0].min(f[0]), bounds[1].min(f[1]), bounds[2].max(f[2]), bounds[3].max(f[3])];
        }
        Ok(Corridor { points, z, width, height, reflectivity, segments, bounds })
    }

    /// Le point est-il dans le couloir ?
    pub fn contains(&self, p: [f32; 3]) -> bool {
        p[0] >= self.bounds[0] && p[0] <= self.bounds[2] && p[1] >= self.bounds[1] && p[1] <= self.bounds[3] && self.segments.iter().any(|s| s.contains(p))
    }

    /// Ce que le couloir ajoute à une voix qui y parcourt `len` mètres, par
    /// rapport au plein air (dB, 0 à [`MAX_GAIN_DB`]).
    ///
    /// En plein air, la voix s'étale dans toutes les directions ; dans un
    /// couloir, les parois la renvoient et elle ne s'étale plus guère
    /// au-delà de quelques largeurs : +10·log10(1 + len / l0), l0 étant la
    /// taille de la section. Mais chaque rebond perd ce que la paroi absorbe :
    /// 1,5 × (1 − réflectivité) / la plus petite dimension, en dB par mètre.
    pub fn guide_db(&self, len: f32) -> f32 {
        guide_db(self.width, self.height, self.reflectivity, len)
    }

    /// Branches du couloir à ce point : 1 s'il y finit, 2 s'il le traverse.
    fn arms_at(&self, p: [f32; 2]) -> u8 {
        let near = |q: [f32; 2]| dist2(p, q) <= self.width / 2.0 + 0.05;
        if near(self.points[0]) || near(*self.points.last().expect("2 points au moins")) {
            1
        } else {
            2
        }
    }

    /// Le point (au sol) est-il dans la boîte du tronçon `k` ?
    fn in_segment(&self, k: usize, p: [f32; 2]) -> bool {
        let s = &self.segments[k];
        let q = s.to_local([p[0], p[1], s.center[2]]);
        q[0].abs() <= s.half[0] + 0.01 && q[1].abs() <= s.half[1] + 0.01
    }

    /// Le point de l'axe du tronçon `k` le plus proche de `p`.
    fn project(&self, k: usize, p: [f32; 2]) -> [f32; 2] {
        closest_on_segment(self.points[k], self.points[k + 1], p)
    }

    /// Un angle (ou un bout) du couloir, à la hauteur `ear` (ramenée dans
    /// le couloir).
    fn vertex(&self, i: usize, ear: f32) -> [f32; 3] {
        let p = self.points[i];
        [p[0], p[1], ear.clamp(self.z + 0.1, self.z + self.height - 0.1)]
    }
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
    corridors: BTreeMap<u32, (String, Corridor)>,
    stairs: BTreeMap<u32, (String, Stairs)>,
    wells: BTreeMap<u32, (String, Stairwell)>,
    /// Croisements de couloirs, recalculés à chaque ajout ou retrait.
    junctions: BTreeMap<u32, Junction>,
    next_junction: u32,
    /// Croisements de chaque couloir.
    by_corridor: HashMap<u32, Vec<u32>>,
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
        while self.walls.contains_key(&self.next) || self.rooms.contains_key(&self.next) || self.doors.contains_key(&self.next) || self.corridors.contains_key(&self.next) || self.stairs.contains_key(&self.next) || self.wells.contains_key(&self.next) {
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
    /// salle de bain dans une maison, une maison dans un domaine). Les
    /// pièces, les puits des cages et les escaliers à l'acoustique donnée
    /// d'abord ; hors de tout cela, la volée d'un escalier ouvert.
    pub fn room_at(&self, p: [f32; 3]) -> Option<u32> {
        if !p.iter().all(|v| v.is_finite()) {
            return None;
        }
        let smallest = |it: &mut dyn Iterator<Item = (&u32, &Room)>| {
            it.filter(|(_, r)| r.area.contains(p)).min_by(|a, b| a.1.volume().total_cmp(&b.1.volume())).map(|(id, _)| *id)
        };
        let closed = self.stairs.iter().filter(|(_, (_, s))| s.enclosed).map(|(id, (_, s))| (id, &s.room));
        smallest(&mut self.rooms.iter().map(|(id, (_, r))| (id, r)).chain(self.wells.iter().map(|(id, (_, w))| (id, &w.room))).chain(closed))
            .or_else(|| smallest(&mut self.stairs.iter().filter(|(_, (_, s))| !s.enclosed).map(|(id, (_, s))| (id, &s.room))))
    }

    /// Une pièce, le puits d'une cage d'escalier ou la volée d'un escalier.
    pub fn room(&self, id: u32) -> Option<&Room> {
        self.rooms
            .get(&id)
            .map(|(_, r)| r)
            .or_else(|| self.wells.get(&id).map(|(_, w)| &w.room))
            .or_else(|| self.stairs.get(&id).map(|(_, s)| &s.room))
    }

    /// D'où une pièce se fait entendre pour une oreille en `ear` : son
    /// centre ; pour le puits d'une cage, le puits à la hauteur de l'oreille
    /// (son palier) ; pour un escalier, la volée au plus près.
    pub fn room_point(&self, id: u32, ear: [f32; 3]) -> Option<[f32; 3]> {
        if let Some((_, w)) = self.wells.get(&id) {
            let (lo, hi) = (w.floors[0] + STAND_HEIGHT, w.floors[w.floors.len() - 1] + STAND_HEIGHT);
            return Some([w.center[0], w.center[1], if ear[2].is_finite() { ear[2].clamp(lo, hi) } else { lo }]);
        }
        if let Some((_, s)) = self.stairs.get(&id) {
            return Some(s.flight_point(ear));
        }
        self.room(id).map(|r| r.area.center)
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

    /// Ajoute un couloir. Renvoie son numéro.
    pub fn add_corridor(&mut self, owner: &str, corridor: Corridor) -> Result<u32, String> {
        if self.corridors.len() >= MAX_CORRIDORS {
            return Err(format!("trop de couloirs ({MAX_CORRIDORS} au plus)"));
        }
        let id = self.next_id();
        self.corridors.insert(id, (owner.to_string(), corridor));
        self.link(id);
        self.generation += 1;
        Ok(id)
    }

    /// Ajoute un escalier (sa cage est rangée dans la grille). Renvoie son numéro.
    pub fn add_stairs(&mut self, owner: &str, stairs: Stairs) -> Result<u32, String> {
        if self.stairs.len() >= MAX_STAIRS {
            return Err(format!("trop d'escaliers ({MAX_STAIRS} au plus)"));
        }
        let id = self.next_id();
        self.index(id, &stairs.well);
        self.stairs.insert(id, (owner.to_string(), stairs));
        self.refit_around(id);
        self.generation += 1;
        Ok(id)
    }

    /// Recalcule les paliers des cages qui contiennent l'escalier `id`.
    fn refit_around(&mut self, id: u32) {
        let Some((_, st)) = self.stairs.get(&id) else { return };
        let wells: Vec<u32> = self.wells.iter().filter(|(_, (_, w))| w.holds(st) || w.flights.contains(&id)).map(|(w, _)| *w).collect();
        for w in wells {
            self.refit(w);
        }
    }

    /// Recalcule les paliers de la cage `well` d'après les escaliers qu'elle
    /// contient.
    fn refit(&mut self, well: u32) {
        let Some((_, w)) = self.wells.get(&well) else { return };
        let flights: Vec<(u32, Stairs)> = self.stairs.iter().filter(|(_, (_, s))| w.holds(s)).map(|(id, (_, s))| (*id, s.clone())).collect();
        let refs: Vec<(u32, &Stairs)> = flights.iter().map(|(id, s)| (*id, s)).collect();
        if let Some((_, w)) = self.wells.get_mut(&well) {
            w.fit(&refs);
        }
    }

    pub fn stair(&self, id: u32) -> Option<&Stairs> {
        self.stairs.get(&id).map(|(_, s)| s)
    }

    pub fn all_stairs(&self) -> impl Iterator<Item = (u32, &str, &Stairs)> {
        self.stairs.iter().map(|(id, (o, s))| (*id, o.as_str(), s))
    }

    pub fn stairs_count(&self) -> usize {
        self.stairs.len()
    }

    /// Escaliers simples assez près de `a` et de `b` (moins de
    /// [`STAIRS_ECHO_REACH`] de leur cage) pour leur renvoyer la voix : les
    /// deux plus proches.
    pub fn stairs_around(&self, a: [f32; 3], b: [f32; 3]) -> Vec<&Stairs> {
        if self.stairs.is_empty() || !a.iter().chain(&b).all(|v| v.is_finite()) {
            return Vec::new();
        }
        let r = STAIRS_ECHO_REACH;
        let away = |s: &Stairs, p: [f32; 3]| {
            let q = s.well.to_local(p);
            (0..3).map(|i| (q[i].abs() - s.well.half[i]).max(0.0).powi(2)).sum::<f32>().sqrt()
        };
        let mut near: Vec<(f32, &Stairs)> = self
            .near([a[0].min(b[0]) - r, a[1].min(b[1]) - r, a[0].max(b[0]) + r, a[1].max(b[1]) + r])
            .into_iter()
            .filter_map(|id| self.stair(id))
            .map(|s| (away(s, a).max(away(s, b)), s))
            .filter(|(d, _)| *d <= r)
            .collect();
        near.sort_by(|x, y| x.0.total_cmp(&y.0));
        near.into_iter().take(2).map(|(_, s)| s).collect()
    }

    /// Ajoute une cage d'escalier (son puits est rangé dans la grille).
    /// Renvoie son numéro.
    pub fn add_stairwell(&mut self, owner: &str, well: Stairwell) -> Result<u32, String> {
        if self.wells.len() >= MAX_STAIRWELLS {
            return Err(format!("trop de cages d'escalier ({MAX_STAIRWELLS} au plus)"));
        }
        let id = self.next_id();
        self.index(id, &well.shaft);
        self.wells.insert(id, (owner.to_string(), well));
        self.refit(id);
        self.generation += 1;
        Ok(id)
    }

    pub fn stairwell(&self, id: u32) -> Option<&Stairwell> {
        self.wells.get(&id).map(|(_, s)| s)
    }

    pub fn stairwells(&self) -> impl Iterator<Item = (u32, &str, &Stairwell)> {
        self.wells.iter().map(|(id, (o, s))| (*id, o.as_str(), s))
    }

    pub fn stairwell_count(&self) -> usize {
        self.wells.len()
    }

    /// Cherche les croisements du couloir `id` avec les autres.
    fn link(&mut self, id: u32) {
        let c = self.corridors[&id].1.clone();
        let others: Vec<(u32, Corridor)> = self
            .corridors
            .iter()
            .filter(|(o, (_, x))| {
                **o != id && x.bounds[0] <= c.bounds[2] && x.bounds[2] >= c.bounds[0] && x.bounds[1] <= c.bounds[3] && x.bounds[3] >= c.bounds[1]
            })
            .map(|(o, (_, x))| (*o, x.clone()))
            .collect();
        for (oid, o) in others {
            let (floor, top) = (c.z.max(o.z), (c.z + c.height).min(o.z + o.height));
            if top - floor < 1.0 {
                continue; // pas au même étage
            }
            let mut found: Vec<[f32; 2]> = Vec::new();
            let (lc, lo) = (c.points.len() - 1, o.points.len() - 1);
            for i in 0..lc {
                for k in 0..lo {
                    // En X : les axes se coupent.
                    if let Some(p) = segments_cross(c.points[i], c.points[i + 1], o.points[k], o.points[k + 1]) {
                        found.push(p);
                    }
                    // En T ou bout à bout : un bout de l'un dans l'autre.
                    for (end, is_end) in [(c.points[i], i == 0), (c.points[i + 1], i + 1 == lc)] {
                        if is_end && o.in_segment(k, end) {
                            found.push(o.project(k, end));
                        }
                    }
                    for (end, is_end) in [(o.points[k], k == 0), (o.points[k + 1], k + 1 == lo)] {
                        if is_end && c.in_segment(i, end) {
                            found.push(c.project(i, end));
                        }
                    }
                }
            }
            for p in found {
                // Un croisement déjà connu à moins de 50 cm : le même.
                let jid = match self.junctions.iter().find(|(_, j)| dist2(j.point, p) < 0.5 && (j.floor - floor).abs() < 1.0) {
                    Some((j, _)) => *j,
                    None => {
                        self.next_junction = self.next_junction.wrapping_add(1).max(1);
                        let j = self.next_junction;
                        self.junctions.insert(j, Junction { point: p, floor, top, arms: Vec::new() });
                        j
                    }
                };
                let j = self.junctions.get_mut(&jid).expect("présent");
                for (cid, x) in [(id, &c), (oid, &o)] {
                    if !j.arms.iter().any(|a| a.0 == cid) {
                        j.arms.push((cid, x.arms_at(j.point), x.width * x.height));
                        self.by_corridor.entry(cid).or_default().push(jid);
                    }
                }
            }
        }
    }

    /// Retire le couloir `id` de ses croisements.
    fn unlink(&mut self, id: u32) {
        for jid in self.by_corridor.remove(&id).unwrap_or_default() {
            let Some(j) = self.junctions.get_mut(&jid) else { continue };
            j.arms.retain(|a| a.0 != id);
            if j.arms.len() < 2 {
                let rest: Vec<u32> = j.arms.iter().map(|a| a.0).collect();
                self.junctions.remove(&jid);
                for r in rest {
                    if let Some(v) = self.by_corridor.get_mut(&r) {
                        v.retain(|x| *x != jid);
                    }
                }
            }
        }
    }

    pub fn junction(&self, id: u32) -> Option<&Junction> {
        self.junctions.get(&id)
    }

    pub fn junctions(&self) -> impl Iterator<Item = (u32, &Junction)> {
        self.junctions.iter().map(|(id, j)| (*id, j))
    }

    pub fn junction_count(&self) -> usize {
        self.junctions.len()
    }

    /// Ce que perd une voix qui longe le couloir `cid` de `from` à `to` en
    /// passant tout droit des croisements (sa part qui part dans les autres
    /// branches), en dB.
    fn passed_db(&self, cid: u32, from: [f32; 3], to: [f32; 3]) -> f32 {
        let (Some(ids), Some(c)) = (self.by_corridor.get(&cid), self.corridor(cid)) else { return 0.0 };
        let (f, t) = ([from[0], from[1]], [to[0], to[1]]);
        ids.iter()
            .filter_map(|j| self.junctions.get(j))
            .filter(|j| {
                // Entre les deux bouts (pas derrière l'un d'eux), assez près de
                // la ligne, et pas l'un des bouts lui-même.
                let (dx, dy) = (t[0] - f[0], t[1] - f[1]);
                let l2 = dx * dx + dy * dy;
                let u = if l2 < 1e-9 { -1.0 } else { ((j.point[0] - f[0]) * dx + (j.point[1] - f[1]) * dy) / l2 };
                u > 0.0 && u < 1.0 && dist2(j.point, f) > 0.5 && dist2(j.point, t) > 0.5 && dist2(j.point, closest_on_segment(f, t, j.point)) <= c.width / 2.0
            })
            .map(|j| j.split_db(cid, cid))
            .sum()
    }

    /// Ce qu'un couloir fait à un morceau de chemin : gain du guide (sur
    /// `len` mètres), moins les croisements passés tout droit.
    fn guided(&self, cid: u32, from: [f32; 3], to: [f32; 3], len: f32) -> Muffle {
        let c = self.corridor(cid).expect("présent");
        Muffle { db: c.guide_db(len) + self.passed_db(cid, from, to), cutoff: OPEN }
    }

    pub fn corridor(&self, id: u32) -> Option<&Corridor> {
        self.corridors.get(&id).map(|(_, c)| c)
    }

    pub fn corridors(&self) -> impl Iterator<Item = (u32, &str, &Corridor)> {
        self.corridors.iter().map(|(id, (o, c))| (*id, o.as_str(), c))
    }

    pub fn corridor_count(&self) -> usize {
        self.corridors.len()
    }

    /// Le couloir qui contient les deux points (le premier trouvé).
    fn corridor_with(&self, p: [f32; 3], q: [f32; 3]) -> Option<(u32, &Corridor)> {
        self.corridors.iter().find(|(_, (_, c))| c.contains(p) && c.contains(q)).map(|(id, (_, c))| (*id, c))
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
        if let Some((o, s)) = self.wells.get(&id) {
            if o != owner {
                return false;
            }
            let shaft = s.shaft;
            self.wells.remove(&id);
            self.unindex(id, &shaft);
            self.generation += 1;
            return true;
        }
        if let Some((o, s)) = self.stairs.get(&id) {
            if o != owner {
                return false;
            }
            let well = s.well;
            let wells: Vec<u32> = self.wells.iter().filter(|(_, (_, w))| w.flights.contains(&id)).map(|(w, _)| *w).collect();
            self.stairs.remove(&id);
            self.unindex(id, &well);
            for w in wells {
                self.refit(w);
            }
            self.generation += 1;
            return true;
        }
        if let Some((o, _)) = self.corridors.get(&id) {
            if o != owner {
                return false;
            }
            self.corridors.remove(&id);
            self.unlink(id);
            self.generation += 1;
            return true;
        }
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
            .chain(self.corridors.iter().map(|(id, (o, _))| (id, o)))
            .chain(self.stairs.iter().map(|(id, (o, _))| (id, o)))
            .chain(self.wells.iter().map(|(id, (o, _))| (id, o)))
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
            .chain(self.corridors.values().map(|(o, _)| o.clone()))
            .chain(self.stairs.values().map(|(o, _)| o.clone()))
            .chain(self.wells.values().map(|(o, _)| o.clone()))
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
        self.walls.is_empty() && self.rooms.is_empty() && self.doors.is_empty() && self.corridors.is_empty() && self.stairs.is_empty() && self.wells.is_empty()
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
        let wells: Vec<&Wall> = ids.iter().filter_map(|id| self.stair(*id).map(|s| &s.well).or_else(|| self.stairwell(*id).map(|w| &w.shaft))).collect();
        let mut n = 0;
        for id in ids {
            let Some((_, w)) = self.walls.get(&id) else { continue };
            let Some((entry, exit)) = w.hit(a, b) else { continue };
            // Chaque passage de la paroi (entrée, sortie) doit tomber dans une
            // porte ; sinon, c'est le mur. La porte la plus ouverte compte
            // en un point, le passage le plus étouffé pour la paroi.
            // Une dalle (boîte plate) passée dans la cage d'un escalier ou
            // dans le puits d'une cage : percée.
            let slab = w.half[2] < w.half[0].min(w.half[1]);
            let mut through: Option<Muffle> = Some(Muffle::CLEAR);
            for t in [entry, exit].into_iter().flatten() {
                let p = lerp(a, b, t);
                let best = doors
                    .iter()
                    .filter(|d| d.passes(p))
                    .map(|d| d.muffle())
                    .chain((slab && wells.iter().any(|s| s.contains(p))).then_some(Muffle::CLEAR))
                    .max_by(|x, y| x.db.total_cmp(&y.db));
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
    /// travers les murs, ou, si c'est plus fort, un détour par des portes,
    /// les angles et croisements des couloirs, ou un escalier (diffraction).
    ///
    /// Un détour passe par une chaîne de passages ([`MAX_CHAIN`] au plus) :
    /// sortir d'une pièce, longer un couloir, en passer l'angle, monter
    /// l'escalier, entrer dans une autre pièce. À chaque porte, la voix
    /// tourne : `BEND_DB` dB et des aigus coupés vers `BEND_CUTOFF` Hz pour
    /// 90°, proportionnellement à l'angle (au coin d'un couloir, à un
    /// croisement, sur un palier : `CORNER_DB`, `CORNER_CUTOFF`). S'y
    /// ajoutent la distance en plus, ce que chaque porte laisse passer, la
    /// part perdue aux croisements, les murs éventuels entre deux passages,
    /// et ce que couloirs et cages d'escalier apportent (guide).
    ///
    /// La recherche :
    /// 1. une seule porte : chacune des plus proches est calculée exactement ;
    /// 2. sinon, les passages proches ([`MAX_DOOR_NODES`] au plus) sont
    ///    reliés par leur centre, et les chaînes essayées en abandonnant
    ///    celles qui perdent déjà nettement plus que le meilleur chemin ;
    /// 3. les plus prometteuses sont recalculées exactement : chaque point de
    ///    passage d'une porte est ramené là où la voix tourne vraiment (le
    ///    point de l'ouverture le plus proche de la ligne entre ses voisins).
    pub fn hear(&self, a: [f32; 3], b: [f32; 3]) -> Path {
        let (m, n) = self.between(a, b);
        let d = dist(a, b);
        let mut direct = m;
        if let Some((cid, _)) = self.corridor_with(a, b) {
            join(&mut direct, self.guided(cid, a, b, d));
        }
        let mut best = Path { muffle: direct, walls: n, via: None };
        if m.is_clear() || (self.doors.is_empty() && self.corridors.is_empty() && self.stairs.is_empty() && self.wells.is_empty()) {
            return best;
        }
        if d > MAX_SEGMENT || d < 0.01 {
            return best;
        }
        // Passages proches, les plus près du trajet d'abord.
        let reach = (d * 0.75).clamp(4.0, 1.5 * CELL);
        let zone = [a[0].min(b[0]) - reach, a[1].min(b[1]) - reach, a[0].max(b[0]) + reach, a[1].max(b[1]) + reach];
        let in_zone = |p: [f32; 2]| p[0] >= zone[0] && p[0] <= zone[2] && p[1] >= zone[1] && p[1] <= zone[3];
        let ear = (a[2] + b[2]) / 2.0;
        let mut hops: Vec<Hop> = self.near(zone).into_iter().filter(|id| self.doors.contains_key(id)).map(Hop::Door).collect();
        for (id, (_, c)) in &self.corridors {
            if !(c.bounds[0] <= zone[2] && c.bounds[2] >= zone[0] && c.bounds[1] <= zone[3] && c.bounds[3] >= zone[1]) {
                continue;
            }
            let junctions = self.by_corridor.get(id);
            for (i, p) in c.points.iter().enumerate() {
                // Un angle qui est aussi un croisement : le croisement compte.
                let crossing = junctions.into_iter().flatten().any(|j| self.junctions.get(j).is_some_and(|j| dist2(j.point, *p) < 0.5));
                if !crossing && in_zone(*p) {
                    hops.push(Hop::Corner { corridor: *id, vertex: i as u8 });
                }
            }
        }
        hops.extend(self.junctions.iter().filter(|(_, j)| in_zone(j.point)).map(|(id, _)| Hop::Junction(*id)));
        // Escaliers et cages : plus rares, cherchés plus loin.
        let wide = [a[0].min(b[0]) - STAIR_REACH, a[1].min(b[1]) - STAIR_REACH, a[0].max(b[0]) + STAIR_REACH, a[1].max(b[1]) + STAIR_REACH];
        let in_wide = |p: [f32; 2]| p[0] >= wide[0] && p[0] <= wide[2] && p[1] >= wide[1] && p[1] <= wide[3];
        for (id, (_, w)) in &self.wells {
            if let (true, Some(from), Some(to)) = (in_wide(w.center), w.floor_of(a[2]), w.floor_of(b[2])) {
                if from != to {
                    hops.push(Hop::Well { well: *id, from: from as u8, to: to as u8 });
                }
            }
        }
        for (id, (_, s)) in &self.stairs {
            if in_wide([s.bottom[0], s.bottom[1]]) || in_wide([s.top[0], s.top[1]]) {
                hops.push(Hop::Stairs { stairs: *id, up: true });
                hops.push(Hop::Stairs { stairs: *id, up: false });
            }
        }
        let mut nodes: Vec<(f32, Node)> = hops
            .into_iter()
            .filter_map(|h| self.node(h, a, b, ear))
            .map(|n| (dist(a, n.enter) + dist(n.enter, n.exit) + dist(n.exit, b), n))
            .filter(|(len, _)| *len <= MAX_SEGMENT)
            .collect();
        nodes.sort_by(|x, y| x.0.total_cmp(&y.0));
        nodes.truncate(MAX_DOOR_NODES);
        let nodes: Vec<Node> = nodes.into_iter().map(|(_, n)| n).collect();
        let consider = |p: Option<Path>, best: &mut Path| {
            if let Some(p) = p.filter(|p| p.muffle.db > best.muffle.db) {
                *best = p;
            }
        };
        // 1. Une porte.
        let mut singles = 0;
        for n in &nodes {
            let Hop::Door(id) = n.hop else { continue };
            let w = &self.door(id).expect("présente").opening;
            if w.to_local(a)[1] * w.to_local(b)[1] >= 0.0 {
                continue;
            }
            consider(self.chain_path(a, b, &[n.hop]), &mut best);
            singles += 1;
            if singles == MAX_DOOR_PATHS {
                break;
            }
        }
        // 2. Le reste : estimation par les centres, puis 3. calcul exact.
        if !nodes.is_empty() {
            let gains = !self.corridors.is_empty() || !self.stairs.is_empty() || !self.wells.is_empty();
            let mut s = Search {
                world: self,
                a,
                b,
                nodes: &nodes,
                legs: HashMap::new(),
                found: Vec::new(),
                // Couloirs et escaliers peuvent encore rapporter : marge en plus.
                floor: best.muffle.db - SEARCH_SLACK_DB - if gains { MAX_GAIN_DB } else { 0.0 },
            };
            for i in 0..nodes.len() {
                let mut m = s.leg(Search::A, i);
                join(&mut m, s.hop_muffle(i));
                if m.db > s.floor {
                    s.extend(&mut vec![i], m);
                }
            }
            let mut found = s.found;
            found.sort_by(|x, y| y.0.total_cmp(&x.0));
            for (_, chain) in found.into_iter().take(MAX_EXACT_CHAINS) {
                let hops: Vec<Hop> = chain.iter().map(|i| nodes[*i].hop).collect();
                consider(self.chain_path(a, b, &hops), &mut best);
            }
        }
        best
    }

    /// Un passage et ses points (au centre d'une porte, à la hauteur des
    /// deux joueurs). None : il n'existe plus.
    fn node(&self, hop: Hop, a: [f32; 3], b: [f32; 3], ear: f32) -> Option<Node> {
        let one = |p: [f32; 3]| Node { hop, enter: p, exit: p };
        Some(match hop {
            Hop::Door(id) => {
                let w = &self.door(id)?.opening;
                one(w.from_local([0.0, 0.0, inset((w.to_local(a)[2] + w.to_local(b)[2]) / 2.0, w.half[2])]))
            }
            Hop::Corner { corridor, vertex } => {
                let c = self.corridor(corridor)?;
                one(c.vertex((vertex as usize).min(c.points.len() - 1), ear))
            }
            Hop::Junction(j) => one(self.junctions.get(&j)?.at(ear)),
            Hop::Stairs { stairs, up } => {
                let s = self.stair(stairs)?;
                let (lo, hi) = (s.landing(false), s.landing(true));
                if up {
                    Node { hop, enter: lo, exit: hi }
                } else {
                    Node { hop, enter: hi, exit: lo }
                }
            }
            Hop::Well { well, from, to } => {
                let w = self.stairwell(well)?;
                Node { hop, enter: w.landing(from as usize), exit: w.landing(to as usize) }
            }
        })
    }

    /// Le chemin exact de `a` à `b` par ces passages, dans l'ordre (le
    /// premier du côté de `a`). None : la chaîne ne tient pas (deux voisins
    /// du même côté d'une porte, passage inconnu, escalier pris deux fois).
    fn chain_path(&self, a: [f32; 3], b: [f32; 3], hops: &[Hop]) -> Option<Path> {
        let k = hops.len();
        if k == 0 || k > MAX_CHAIN {
            return None;
        }
        let stairs_ids: Vec<u32> = hops.iter().filter_map(|h| h.vertical()).collect();
        if (1..stairs_ids.len()).any(|i| stairs_ids[..i].contains(&stairs_ids[i])) {
            return None;
        }
        let ear = (a[2] + b[2]) / 2.0;
        let mut nodes: Vec<Node> = hops.iter().map(|h| self.node(*h, a, b, ear)).collect::<Option<_>>()?;
        let doors: Vec<Option<&Wall>> = hops.iter().map(|h| if let Hop::Door(id) = h { self.door(*id).map(|d| &d.opening) } else { None }).collect();
        // Points de passage des portes : du centre vers là où la voix tourne.
        for _ in 0..if k == 1 { 1 } else { 4 } {
            for i in 0..k {
                let Some(w) = doors[i] else { continue };
                let prev = if i == 0 { a } else { nodes[i - 1].exit };
                let next = if i + 1 == k { b } else { nodes[i + 1].enter };
                let (p, q) = (w.to_local(prev), w.to_local(next));
                if p[1] * q[1] >= 0.0 {
                    return None;
                }
                let t = p[1] / (p[1] - q[1]);
                let pt = w.from_local([inset(p[0] + (q[0] - p[0]) * t, w.half[0]), 0.0, inset(p[2] + (q[2] - p[2]) * t, w.half[2])]);
                nodes[i].enter = pt;
                nodes[i].exit = pt;
            }
        }
        let before = |i: usize| if i == 0 { a } else { nodes[i - 1].exit };
        let after = |i: usize| if i + 1 == k { b } else { nodes[i + 1].enter };
        let len: f32 = dist(a, nodes[0].enter) + (0..k).map(|i| dist(nodes[i].enter, nodes[i].exit) + dist(nodes[i].exit, after(i))).sum::<f32>();
        if len > MAX_SEGMENT {
            return None;
        }
        // Juste devant ou derrière une porte, du côté d'un point : le mur qui
        // la porte n'est compté qu'une fois, par la porte. Ailleurs : le
        // point d'entrée ou de sortie lui-même.
        let side = |i: usize, toward: [f32; 3], out: bool| match doors[i] {
            Some(w) => {
                let l = w.to_local(nodes[i].enter);
                w.from_local([l[0], w.to_local(toward)[1].signum() * (w.half[1] + 0.05), l[2]])
            }
            None if out => nodes[i].exit,
            None => nodes[i].enter,
        };
        let mut m = Muffle::CLEAR;
        let (mut n, mut angle) = (0, 0.0);
        // Gains : longueur parcourue dans chaque couloir, et cages d'escalier.
        let mut guided: Vec<(u32, f32)> = Vec::new();
        let mut gain = 0.0;
        let mut leg_corridor: Vec<Option<u32>> = Vec::new();
        for i in 0..=k {
            let from = if i == 0 { a } else { side(i - 1, if i == k { b } else { nodes[i].enter }, true) };
            let to = if i == k { b } else { side(i, before(i), false) };
            let (lm, ln) = self.between(from, to);
            join(&mut m, lm);
            n += ln;
            let cid = self.corridor_with(from, to).map(|(id, _)| id);
            if let Some(id) = cid {
                match guided.iter_mut().find(|(c, _)| *c == id) {
                    Some((_, l)) => *l += dist(from, to),
                    None => guided.push((id, dist(from, to))),
                }
                // Croisements passés tout droit.
                join(&mut m, Muffle { db: self.passed_db(id, from, to), cutoff: OPEN });
            }
            leg_corridor.push(cid);
        }
        for i in 0..k {
            let (prev, next, node) = (before(i), after(i), nodes[i]);
            let deg = match hops[i] {
                Hop::Door(id) => {
                    let deg = bend_angle(prev, node.enter, next);
                    join(&mut m, bend(deg));
                    join(&mut m, self.door(id).expect("vérifiée").muffle());
                    deg
                }
                Hop::Corner { .. } => {
                    let deg = bend_angle(prev, node.enter, next);
                    join(&mut m, corner(deg));
                    deg
                }
                Hop::Junction(j) => {
                    let deg = bend_angle(prev, node.enter, next);
                    join(&mut m, corner(deg));
                    if let (Some(cin), Some(cout)) = (leg_corridor[i], leg_corridor[i + 1]) {
                        join(&mut m, Muffle { db: self.junctions[&j].split_db(cin, cout), cutoff: OPEN });
                    }
                    deg
                }
                Hop::Stairs { stairs, .. } => {
                    // Un virage sur chaque palier ; la cage guide la voix.
                    let (d1, d2) = (bend_angle(prev, node.enter, node.exit), bend_angle(node.enter, node.exit, next));
                    join(&mut m, corner(d1));
                    join(&mut m, corner(d2));
                    gain += self.stair(stairs).expect("vérifié").guide_db(dist(node.enter, node.exit));
                    d1 + d2
                }
                Hop::Well { well, from, to } => {
                    // Un virage sur chaque palier, une perte par étage passé ;
                    // le puits guide la voix.
                    let (d1, d2) = (bend_angle(prev, node.enter, node.exit), bend_angle(node.enter, node.exit, next));
                    join(&mut m, corner(d1));
                    join(&mut m, corner(d2));
                    join(&mut m, Stairwell::floors_muffle(from.abs_diff(to) as usize));
                    gain += self.stairwell(well).expect("vérifiée").guide_db(dist(node.enter, node.exit));
                    d1 + d2
                }
            };
            angle += deg;
        }
        join(&mut m, Muffle { db: 20.0 * (dist(a, b) / len).log10(), cutoff: OPEN });
        gain += guided.iter().map(|(id, l)| self.corridor(*id).expect("présent").guide_db(*l)).sum::<f32>();
        join(&mut m, Muffle { db: gain.min(MAX_GAIN_DB), cutoff: OPEN });
        let mut chain = [None; MAX_CHAIN];
        for (c, h) in chain.iter_mut().zip(hops) {
            *c = Some(*h);
        }
        Some(Path { muffle: m, walls: n, via: Some(Via { point: nodes[0].enter, angle, extra: len - dist(a, b), chain }) })
    }
}

/// Un passage, avec où la voix y entre et d'où elle en sort : le même point,
/// sauf pour un escalier (ses deux paliers).
#[derive(Debug, Clone, Copy)]
struct Node {
    hop: Hop,
    enter: [f32; 3],
    exit: [f32; 3],
}

/// Un point dans l'ouverture d'une porte, un peu en retrait du bord.
fn inset(v: f32, h: f32) -> f32 {
    let m = (h * 0.5).min(0.1);
    v.clamp(-(h - m), h - m)
}

/// Virage en `p`, de `a` vers `b`, en degrés.
fn bend_angle(a: [f32; 3], p: [f32; 3], b: [f32; 3]) -> f32 {
    let (da, db) = (dist(a, p), dist(p, b));
    if da < 0.05 || db < 0.05 {
        return 0.0;
    }
    let dot: f32 = (0..3).map(|i| (p[i] - a[i]) / da * (b[i] - p[i]) / db).sum();
    dot.clamp(-1.0, 1.0).acos().to_degrees()
}

/// Ce que coûte un virage autour du bord d'une porte.
fn bend(deg: f32) -> Muffle {
    let k = deg / 90.0;
    Muffle { db: -BEND_DB * k, cutoff: OPEN * (BEND_CUTOFF / OPEN).powf(k.min(2.0)) }
}

/// Ce que coûte un virage à l'angle d'un couloir (croisement, palier).
fn corner(deg: f32) -> Muffle {
    let k = deg / 90.0;
    Muffle { db: -CORNER_DB * k, cutoff: OPEN * (CORNER_CUTOFF / OPEN).powf(k.min(2.0)) }
}

/// Ajoute un effet à un chemin : les dB s'additionnent ; chaque coupure
/// des aigus de plus coupe encore un peu (comme [`Muffle::add`]), mais une
/// simple baisse ou hausse de volume (distance, couloir) ne touche pas aux
/// aigus.
fn join(m: &mut Muffle, x: Muffle) {
    if x.db.abs() < 0.01 && x.cutoff >= OPEN {
        return;
    }
    if x.cutoff < OPEN {
        m.cutoff = if m.cutoff >= OPEN { x.cutoff } else { m.cutoff.min(x.cutoff) * 0.7 };
    }
    m.db = (m.db + x.db).clamp(MIN_DB, MAX_GAIN_DB);
    m.cutoff = m.cutoff.max(MIN_CUTOFF);
}

/// Recherche des chaînes de passages, sur leurs centres.
struct Search<'w> {
    world: &'w World,
    a: [f32; 3],
    b: [f32; 3],
    nodes: &'w [Node],
    /// Morceaux déjà calculés, d'un point à un autre (passages, ou `a`, `b`).
    legs: HashMap<(usize, usize), Muffle>,
    /// Chaînes complètes et leur estimation (dB).
    found: Vec<(f32, Vec<usize>)>,
    /// En dessous, une chaîne est abandonnée.
    floor: f32,
}

impl Search<'_> {
    const A: usize = usize::MAX - 1;
    const B: usize = usize::MAX;

    /// Où la voix entre dans le passage `i`.
    fn enter(&self, i: usize) -> [f32; 3] {
        match i {
            Self::A => self.a,
            Self::B => self.b,
            i => self.nodes[i].enter,
        }
    }

    /// D'où elle en sort.
    fn exit(&self, i: usize) -> [f32; 3] {
        match i {
            Self::A => self.a,
            Self::B => self.b,
            i => self.nodes[i].exit,
        }
    }

    fn door(&self, i: usize) -> Option<&Wall> {
        match self.nodes.get(i)?.hop {
            Hop::Door(id) => self.world.door(id).map(|d| &d.opening),
            _ => None,
        }
    }

    fn stairs_id(&self, i: usize) -> Option<u32> {
        self.nodes.get(i)?.hop.vertical()
    }

    /// Ce que coûte (ou rapporte) le passage lui-même : une porte
    /// entrouverte, fermée ; la cage d'un escalier.
    fn hop_muffle(&self, i: usize) -> Muffle {
        let n = self.nodes[i];
        match n.hop {
            Hop::Door(id) => self.world.door(id).map_or(Muffle::CLEAR, |d| d.muffle()),
            Hop::Stairs { stairs, .. } => {
                Muffle { db: self.world.stair(stairs).map_or(0.0, |s| s.guide_db(dist(n.enter, n.exit))), cutoff: OPEN }
            }
            Hop::Well { well, from, to } => {
                let mut m = Stairwell::floors_muffle(from.abs_diff(to) as usize);
                join(&mut m, Muffle { db: self.world.stairwell(well).map_or(0.0, |w| w.guide_db(dist(n.enter, n.exit))), cutoff: OPEN });
                m
            }
            _ => Muffle::CLEAR,
        }
    }

    /// Le virage au passage `i`, en venant de `p` et en allant vers `q`.
    fn turn(&self, i: usize, p: usize, q: usize) -> Muffle {
        let (from, to, n) = (self.exit(p), self.enter(q), self.nodes[i]);
        match n.hop {
            Hop::Door(_) => bend(bend_angle(from, n.enter, to)),
            Hop::Corner { .. } => corner(bend_angle(from, n.enter, to)),
            Hop::Junction(j) => {
                let mut m = corner(bend_angle(from, n.enter, to));
                let cin = self.world.corridor_with(from, n.enter).map(|c| c.0);
                let cout = self.world.corridor_with(n.exit, to).map(|c| c.0);
                if let (Some(cin), Some(cout), Some(j)) = (cin, cout, self.world.junction(j)) {
                    join(&mut m, Muffle { db: j.split_db(cin, cout), cutoff: OPEN });
                }
                m
            }
            Hop::Stairs { .. } | Hop::Well { .. } => {
                let mut m = corner(bend_angle(from, n.enter, n.exit));
                join(&mut m, corner(bend_angle(n.enter, n.exit, to)));
                m
            }
        }
    }

    /// Côté du passage `i` tourné vers `toward` (une porte), ou son point
    /// de sortie (`out`) ou d'entrée.
    fn side(&self, i: usize, toward: [f32; 3], out: bool) -> [f32; 3] {
        match self.door(i) {
            Some(w) => {
                let c = w.to_local(self.nodes[i].enter);
                w.from_local([c[0], w.to_local(toward)[1].signum() * (w.half[1] + 0.05), c[2]])
            }
            None if out => self.exit(i),
            None => self.enter(i),
        }
    }

    /// Ce que perd le morceau qui va du passage `i` au passage `j` (murs
    /// passés), moins ce qu'y apporte un couloir (estimé morceau par
    /// morceau), croisements passés tout droit compris.
    fn leg(&mut self, i: usize, j: usize) -> Muffle {
        if let Some(m) = self.legs.get(&(i, j)) {
            return *m;
        }
        let p = if i == Self::A { self.a } else { self.side(i, self.enter(j), true) };
        let q = if j == Self::B { self.b } else { self.side(j, self.exit(i), false) };
        let mut m = self.world.between(p, q).0;
        if let Some((cid, _)) = self.world.corridor_with(p, q) {
            join(&mut m, self.world.guided(cid, p, q, dist(p, q)));
        }
        self.legs.insert((i, j), m);
        m
    }

    /// Le passage `i` sépare-t-il `p` (d'où l'on vient) de `q` (où l'on
    /// va) ? Une porte : chacun de son côté ; le reste : toujours.
    fn separates(&self, i: usize, p: usize, q: usize) -> bool {
        match self.door(i) {
            Some(w) => w.to_local(self.exit(p))[1] * w.to_local(self.enter(q))[1] < 0.0,
            None => true,
        }
    }

    /// `m` : ce que perd la chaîne jusqu'à son dernier passage (virage de
    /// celui-ci non compris).
    fn extend(&mut self, chain: &mut Vec<usize>, m: Muffle) {
        let last = *chain.last().expect("non vide");
        let prev = if chain.len() >= 2 { chain[chain.len() - 2] } else { Self::A };
        // Fermer la chaîne vers l'orateur (une porte seule est déjà calculée).
        let single_door = chain.len() == 1 && self.door(last).is_some();
        if !single_door && self.separates(last, prev, Self::B) {
            let mut t = m;
            join(&mut t, self.turn(last, prev, Self::B));
            let leg = self.leg(last, Self::B);
            join(&mut t, leg);
            let mut len = dist(self.a, self.enter(chain[0])) + dist(self.exit(last), self.b);
            for w in chain.windows(2) {
                len += dist(self.exit(w[0]), self.enter(w[1]));
            }
            len += chain.iter().map(|i| dist(self.enter(*i), self.exit(*i))).sum::<f32>();
            join(&mut t, Muffle { db: 20.0 * (dist(self.a, self.b) / len).log10(), cutoff: OPEN });
            if t.db > self.floor {
                self.found.push((t.db, chain.clone()));
            }
        }
        if chain.len() >= MAX_CHAIN {
            return;
        }
        for j in 0..self.nodes.len() {
            if chain.contains(&j) || !self.separates(last, prev, j) {
                continue;
            }
            // Un escalier ne se prend qu'une fois (dans un sens ou l'autre).
            if let Some(s) = self.stairs_id(j) {
                if chain.iter().any(|c| self.stairs_id(*c) == Some(s)) {
                    continue;
                }
            }
            let mut t = m;
            join(&mut t, self.turn(last, prev, j));
            let leg = self.leg(last, j);
            join(&mut t, leg);
            join(&mut t, self.hop_muffle(j));
            if t.db > self.floor {
                chain.push(j);
                self.extend(chain, t);
                chain.pop();
            }
        }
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
        let tg = 10f32.powf(target.db.clamp(-60.0, MAX_GAIN_DB) / 20.0);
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

    /// Vérifie qu'un calcul reste dans son budget de temps. Sur les machines
    /// partagées de l'intégration continue (variable `CI`), le budget est
    /// multiplié par 10 : on ne rattrape plus les petites lenteurs, mais
    /// toujours un algorithme devenu quadratique.
    fn within(elapsed: std::time::Duration, budget_ms: u128) {
        let budget = if std::env::var_os("CI").is_some() { budget_ms * 10 } else { budget_ms };
        assert!(elapsed.as_millis() < budget, "{elapsed:?} pour un budget de {budget} ms");
    }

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
        within(t.elapsed(), 500);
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
        within(t.elapsed(), 1500);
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
        assert_eq!(v.door(), Some(id));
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

    /// Un couloir (y de 0 à 2) entre deux rangées de pièces : murs de béton
    /// au sud (y = 0) et au nord (y = 2), porte A au sud (x de -4 à -3), porte
    /// B au nord (x de 3 à 4). Tourné de `rot` degrés autour de l'origine.
    fn corridor(open_a: f32, open_b: f32, rot: f32) -> (World, u32, u32) {
        let turn = |mut x: Wall| {
            let (s, c) = rot.to_radians().sin_cos();
            x.center = [c * x.center[0] - s * x.center[1], s * x.center[0] + c * x.center[1], x.center[2]];
            x.heading = (x.heading + rot).rem_euclid(360.0);
            x
        };
        let mut w = World::default();
        for y in [0.0, 2.0] {
            w.add("r", turn(Wall::segment([-10.0, y], [10.0, y], 0.0, 3.0, 0.3, Material::Concrete).unwrap())).unwrap();
        }
        let door = |x: f32, y: f32, open: f32| Door::new(turn(Wall::segment([x - 0.5, y], [x + 0.5, y], 0.0, 2.2, 0.5, Material::Wood).unwrap()), open).unwrap();
        let da = w.add_door("r", door(-3.5, 0.0, open_a)).unwrap();
        let db = w.add_door("r", door(3.5, 2.0, open_b)).unwrap();
        (w, da, db)
    }

    /// Bob dans une pièce au sud, Alice dans une pièce au nord, de l'autre
    /// côté du couloir : la voix sort par la porte A, longe le couloir et
    /// entre par la porte B. Bien mieux qu'à travers deux murs de béton, ou
    /// qu'à travers un seul mur et une porte.
    #[test]
    fn through_two_doors() {
        let (alice, bob) = ([3.5, 5.0, EAR], [-3.5, -3.0, EAR]);
        let (w, da, db) = corridor(1.0, 1.0, 0.0);
        assert_eq!(w.between(alice, bob).0.db, MIN_DB, "deux murs de béton");
        let p = w.hear(alice, bob);
        let v = p.via.expect("par les portes");
        assert_eq!(v.hops().collect::<Vec<_>>(), [Hop::Door(db), Hop::Door(da)], "{v:?}");
        assert_eq!(v.door(), Some(db), "arrive par la porte d'Alice");
        assert_eq!(v.doors().count(), 2);
        // Les points de passage sont au bord des portes, côté couloir.
        assert!((v.point[0] - 3.1).abs() < 0.02 && (v.point[1] - 2.0).abs() < 1e-3, "{v:?}");
        // Deux virages de ~64° : ~-14 dB ; ~2 m de plus : ~-1,5 dB.
        assert!((v.angle - 129.0).abs() < 3.0, "{v:?}");
        assert!((p.muffle.db + 15.8).abs() < 1.0, "{p:?}");
        assert!(p.muffle.cutoff > 1_500.0 && p.muffle.cutoff < 2_600.0, "{p:?}");
        assert_eq!(p.walls, 0);
        // Une seule porte : il reste un mur de béton.
        for one in [da, db] {
            let single = w.chain_path(alice, bob, &[Hop::Door(one)]).unwrap();
            assert!(single.muffle.db < p.muffle.db - 5.0, "{single:?}");
        }
        // La chaîne dans le mauvais ordre ne tient pas (Alice et la porte B
        // du même côté de A).
        assert!(w.chain_path(alice, bob, &[Hop::Door(da), Hop::Door(db)]).is_none());
        // Porte A fermée : le bois en plus, toujours mieux que le béton.
        let (closed, _, _) = corridor(0.0, 1.0, 0.0);
        let c = closed.hear(alice, bob);
        assert!(c.muffle.db < p.muffle.db - 5.0 && c.muffle.db > -30.0, "{c:?}");
        // Les deux fermées : encore moins, mais pas de chemin miracle.
        let (both, _, _) = corridor(0.0, 0.0, 0.0);
        assert!(both.hear(alice, bob).muffle.db < c.muffle.db, "{:?}", both.hear(alice, bob));
        // Alice dans le couloir : une seule porte (A) suffit.
        let p1 = w.hear([0.0, 1.0, EAR], bob);
        assert_eq!(p1.via.map(|v| v.hops().collect::<Vec<_>>()), Some(vec![Hop::Door(da)]), "{p1:?}");
    }

    /// Tout le couloir tourné de 53° : même chemin.
    #[test]
    fn two_doors_rotation_invariant() {
        let rot = |p: [f32; 3]| {
            let (s, c) = 53f32.to_radians().sin_cos();
            [c * p[0] - s * p[1], s * p[0] + c * p[1], p[2]]
        };
        let (alice, bob) = ([3.5, 5.0, EAR], [-3.5, -3.0, EAR]);
        let (w, _, _) = corridor(1.0, 1.0, 0.0);
        let (r, _, _) = corridor(1.0, 1.0, 53.0);
        let (p, q) = (w.hear(alice, bob), r.hear(rot(alice), rot(bob)));
        assert!((p.muffle.db - q.muffle.db).abs() < 0.05, "{p:?} {q:?}");
        let (vp, vq) = (rot(p.via.unwrap().point), q.via.unwrap().point);
        assert!((0..3).all(|i| (vp[i] - vq[i]).abs() < 1e-2), "{vp:?} {vq:?}");
    }

    /// Un étage de bureaux : 20 pièces, 20 portes sur un couloir. Une
    /// recherche reste rapide, et trouve le chemin par deux portes.
    #[test]
    fn office_floor_cost() {
        let mut w = World::default();
        for y in [0.0, 2.0] {
            w.add("r", Wall::segment([-30.0, y], [30.0, y], 0.0, 3.0, 0.2, Material::Drywall).unwrap()).unwrap();
        }
        for i in 0..10 {
            let x = -27.0 + i as f32 * 6.0;
            // Cloisons entre les pièces, des deux côtés.
            w.add("r", Wall::segment([x + 3.0, -5.0], [x + 3.0, 0.0], 0.0, 3.0, 0.1, Material::Drywall).unwrap()).unwrap();
            w.add("r", Wall::segment([x + 3.0, 2.0], [x + 3.0, 7.0], 0.0, 3.0, 0.1, Material::Drywall).unwrap()).unwrap();
            for y in [0.0, 2.0] {
                let d = Wall::segment([x - 0.5, y], [x + 0.5, y], 0.0, 2.2, 0.5, Material::Wood).unwrap();
                w.add_door("r", Door::new(d, 1.0).unwrap()).unwrap();
            }
        }
        // Le couloir lui-même, qui guide la voix.
        w.add_corridor("r", Corridor::new(vec![[-30.0, 1.0], [30.0, 1.0]], 0.0, 2.0, 3.0, 0.65).unwrap()).unwrap();
        // Pièce sud n° 4 (x = -3), pièce nord n° 6 (x = 9).
        let (alice, bob) = ([9.0, 4.0, EAR], [-3.0, -3.0, EAR]);
        let p = w.hear(alice, bob);
        assert_eq!(p.via.map(|v| v.doors().count()), Some(2), "{p:?}");
        assert!(p.muffle.db > w.between(alice, bob).0.db + 6.0, "{p:?}");
        let t = std::time::Instant::now();
        for i in 0..1000 {
            let x = (i % 50) as f32 - 25.0;
            w.hear([x, 4.5, EAR], [-x * 0.5, -2.5, EAR]);
        }
        println!("1000 recherches : {:?}", t.elapsed());
        // ~1,4 s ici en debug, ~0,15 s en release.
        within(t.elapsed(), 4000);
    }

    /// Couloir en L : de (0, 0) à (15, 0) puis à (15, 15), 2 m de large,
    /// 3 m de haut, avec ou sans ses murs de béton.
    fn l_corridor(with_corridor: bool) -> (World, Option<u32>) {
        let mut w = World::default();
        for (p, q) in [([-1.0, -1.0], [16.0, -1.0]), ([-1.0, 1.0], [14.0, 1.0]), ([16.0, -1.0], [16.0, 16.0]), ([14.0, 1.0], [14.0, 16.0])] {
            w.add("r", Wall::segment(p, q, 0.0, 3.0, 0.2, Material::Concrete).unwrap()).unwrap();
        }
        let id = with_corridor.then(|| {
            w.add_corridor("r", Corridor::new(vec![[0.0, 0.0], [15.0, 0.0], [15.0, 15.0]], 0.0, 2.0, 3.0, 0.65).unwrap()).unwrap()
        });
        (w, id)
    }

    #[test]
    fn corridor_shape_and_guide() {
        assert!(Corridor::new(vec![[0.0, 0.0]], 0.0, 2.0, 3.0, 0.65).is_err(), "un seul point");
        assert!(Corridor::new(vec![[0.0, 0.0], [5.0, 0.0]], 0.0, 0.1, 3.0, 0.65).is_err(), "trop étroit");
        assert!(Corridor::new(vec![[0.0, 0.0], [0.1, 0.0]], 0.0, 2.0, 3.0, 0.65).is_err(), "tronçon trop court");
        assert!(Corridor::new(vec![[0.0, f32::NAN], [5.0, 0.0]], 0.0, 2.0, 3.0, 0.65).is_err());
        assert!(Corridor::new(vec![[0.0, 0.0], [5.0, 0.0]], 0.0, 2.0, 3.0, 1.0).is_err(), "réflectivité");
        let c = Corridor::new(vec![[0.0, 0.0], [15.0, 0.0], [15.0, 15.0]], 0.0, 2.0, 3.0, 0.65).unwrap();
        assert!(c.contains([7.0, 0.5, EAR]) && c.contains([15.0, 7.0, EAR]) && c.contains([15.8, -0.8, EAR]), "branches et angle");
        assert!(!c.contains([7.0, 3.0, EAR]) && !c.contains([7.0, 0.0, 5.0]) && !c.contains([-2.0, 0.0, EAR]));
        // Le gain monte avec la distance, puis l'absorption le reprend ;
        // jamais plus de MAX_GAIN_DB.
        assert_eq!(c.guide_db(0.0), 0.0);
        assert!((c.guide_db(10.0) - 4.5).abs() < 0.2, "{}", c.guide_db(10.0));
        assert!(c.guide_db(3.0) < c.guide_db(10.0));
        assert!(c.guide_db(60.0) < c.guide_db(20.0));
        let hard = Corridor::new(vec![[0.0, 0.0], [50.0, 0.0]], 0.0, 2.0, 3.0, 0.95).unwrap();
        assert!(hard.guide_db(20.0) > c.guide_db(20.0));
        assert!((1..200).all(|l| hard.guide_db(l as f32) <= MAX_GAIN_DB));
        // Retrait, propriétaires.
        let mut w = World::default();
        let id = w.add_corridor("r", c).unwrap();
        assert_eq!(w.owners(), vec!["r".to_string()]);
        assert!(!w.remove("autre", id));
        assert!(w.remove("r", id));
        assert!(w.is_empty());
    }

    /// Les deux dans le même couloir droit : la voix porte mieux qu'en plein
    /// air. L'un dehors : rien de plus.
    #[test]
    fn straight_corridor_carries() {
        let mut w = World::default();
        let c = Corridor::new(vec![[0.0, 0.0], [30.0, 0.0]], 0.0, 2.0, 3.0, 0.65).unwrap();
        let expected = c.guide_db(10.0);
        w.add_corridor("r", c).unwrap();
        let p = w.hear([1.0, 0.0, EAR], [11.0, 0.0, EAR]);
        assert!((p.muffle.db - expected).abs() < 1e-3 && p.muffle.cutoff >= OPEN && p.via.is_none(), "{p:?}");
        assert_eq!(w.hear([1.0, 5.0, EAR], [11.0, 5.0, EAR]), Path::CLEAR, "dehors");
        assert_eq!(w.hear([1.0, 5.0, EAR], [11.0, 0.0, EAR]), Path::CLEAR, "un seul dedans");
    }

    /// Couloir en L : Bob dans une branche, Alice dans l'autre. La ligne
    /// droite passe deux murs de béton ; la voix passe l'angle, guidée par
    /// le couloir.
    #[test]
    fn voice_turns_the_corridor_corner() {
        let (alice, bob) = ([15.0, 10.0, EAR], [2.0, 0.0, EAR]);
        let (bare, _) = l_corridor(false);
        assert_eq!(bare.hear(alice, bob).muffle.db, MIN_DB, "murs seuls : deux fois le béton");
        let (w, id) = l_corridor(true);
        let p = w.hear(alice, bob);
        let v = p.via.expect("par l'angle");
        assert_eq!(v.hops().collect::<Vec<_>>(), [Hop::Corner { corridor: id.unwrap(), vertex: 1 }], "{v:?}");
        assert_eq!(v.door(), None);
        assert!((v.point[0] - 15.0).abs() < 1e-4 && v.point[1].abs() < 1e-4, "{v:?}");
        assert!((v.angle - 90.0).abs() < 0.5, "{v:?}");
        // Angle -4 dB, chemin plus long (23 m au lieu de 16,4) -2,9 dB,
        // couloir +4,1 dB sur 23 m.
        assert!((p.muffle.db + 2.8).abs() < 0.7, "{p:?}");
        assert!((p.muffle.cutoff - CORNER_CUTOFF).abs() < 50.0, "{p:?}");
        assert_eq!(p.walls, 0);
        // Le même virage au bord d'une porte coûterait bien plus.
        assert!(bend(90.0).db < corner(90.0).db - 5.0 && bend(90.0).cutoff < corner(90.0).cutoff);
        // Plus loin dans la branche : plus faible.
        let far = w.hear([15.0, 14.0, EAR], bob);
        assert!(far.muffle.db < p.muffle.db, "{far:?}");
    }

    /// Bob dans un bureau ouvert sur la première branche (porte au sud),
    /// Alice dans l'autre branche : la voix sort par la porte, longe le
    /// couloir et passe l'angle.
    #[test]
    fn door_then_corridor_corner() {
        let (mut w, id) = l_corridor(true);
        let d = w.add_door("r", Door::new(Wall::segment([4.0, -1.0], [5.0, -1.0], 0.0, 2.2, 0.5, Material::Wood).unwrap(), 1.0).unwrap()).unwrap();
        let (alice, bob) = ([15.0, 10.0, EAR], [4.5, -4.0, EAR]);
        assert_eq!(w.between(alice, bob).0.db, MIN_DB);
        let p = w.hear(alice, bob);
        let v = p.via.expect("détour");
        assert_eq!(v.hops().collect::<Vec<_>>(), [Hop::Corner { corridor: id.unwrap(), vertex: 1 }, Hop::Door(d)], "{p:?}");
        assert_eq!(p.walls, 0);
        assert!(p.muffle.db > -15.0 && p.muffle.db < -3.0, "{p:?}");
        // Porte fermée : plus faible, toujours par là.
        w.set_door_open("r", d, 0.0);
        let c = w.hear(alice, bob);
        assert!(c.muffle.db < p.muffle.db - 5.0 && c.via.is_some(), "{c:?}");
    }

    fn hall(points: &[[f32; 2]]) -> Corridor {
        Corridor::new(points.to_vec(), 0.0, 2.0, 3.0, 0.65).unwrap()
    }

    /// Croisements trouvés tout seuls : T (le bout de l'un, même arrêté au
    /// mur de l'autre), X, deux couloirs bout à bout ; retirés avec eux.
    #[test]
    fn junctions_are_found() {
        let mut w = World::default();
        let main = w.add_corridor("r", hall(&[[0.0, 0.0], [30.0, 0.0]])).unwrap();
        // T : la branche part du mur nord du couloir principal (y = 0,8).
        let branch = w.add_corridor("r", hall(&[[15.0, 0.8], [15.0, 15.0]])).unwrap();
        assert_eq!(w.junction_count(), 1);
        let (t, j) = w.junctions().next().unwrap();
        assert!(dist2(j.point, [15.0, 0.0]) < 1e-3, "{j:?}");
        assert_eq!(j.arms.iter().map(|a| (a.0, a.1)).collect::<Vec<_>>(), [(branch, 1), (main, 2)]);
        // Branches égales : 4/9 dans chaque sortie, tout droit ou en tournant.
        assert!((j.split_db(main, main) + 3.52).abs() < 0.01 && (j.split_db(main, branch) + 3.52).abs() < 0.01);
        // X : un couloir qui coupe la branche.
        let cross = w.add_corridor("r", hall(&[[5.0, 10.0], [25.0, 10.0]])).unwrap();
        assert_eq!(w.junction_count(), 2);
        let x = w.junctions().find(|(id, _)| *id != t).unwrap().1;
        assert!(dist2(x.point, [15.0, 10.0]) < 1e-3 && x.arms.iter().all(|a| a.1 == 2), "{x:?}");
        assert!((x.split_db(cross, branch) + 6.02).abs() < 0.01);
        // Bout à bout (un L fait de deux couloirs) : rien ne se perd.
        let east = w.add_corridor("r", hall(&[[40.0, 0.0], [50.0, 0.0]])).unwrap();
        w.add_corridor("r", hall(&[[50.0, 0.0], [50.0, 10.0]])).unwrap();
        let l = w.junctions().map(|(_, j)| j).find(|j| dist2(j.point, [50.0, 0.0]) < 0.1).expect("bout à bout");
        assert!(l.split_db(east, east).abs() < 1e-3 && l.arms.iter().all(|a| a.1 == 1));
        // Un autre étage : pas de croisement.
        let n = w.junction_count();
        w.add_corridor("r", Corridor::new(vec![[15.0, -5.0], [15.0, 5.0]], 6.0, 2.0, 3.0, 0.65).unwrap()).unwrap();
        assert_eq!(w.junction_count(), n);
        // Retirer la branche retire ses deux croisements.
        assert!(w.remove("r", branch));
        assert_eq!(w.junction_count(), n - 2);
        assert!(w.junctions().all(|(_, j)| j.arms.len() >= 2));
    }

    /// Couloir principal (0, 0)–(30, 0) avec une branche vers le nord en
    /// x = 15, et leurs murs de béton.
    fn t_corridor(with_branch: bool) -> World {
        let mut w = World::default();
        for (p, q) in [([-1.0, -1.0], [31.0, -1.0]), ([-1.0, 1.0], [14.0, 1.0]), ([16.0, 1.0], [31.0, 1.0]), ([14.0, 1.0], [14.0, 16.0]), ([16.0, 1.0], [16.0, 16.0])] {
            w.add("r", Wall::segment(p, q, 0.0, 3.0, 0.2, Material::Concrete).unwrap()).unwrap();
        }
        w.add_corridor("r", hall(&[[0.0, 0.0], [30.0, 0.0]])).unwrap();
        if with_branch {
            w.add_corridor("r", hall(&[[15.0, 0.0], [15.0, 15.0]])).unwrap();
        }
        w
    }

    /// Bob dans le couloir principal, Alice dans la branche : la voix tourne
    /// au croisement et n'en garde que sa part.
    #[test]
    fn voice_turns_at_a_t_junction() {
        let w = t_corridor(true);
        let (alice, bob) = ([15.0, 10.0, EAR], [2.0, 0.0, EAR]);
        assert_eq!(w.between(alice, bob).0.db, MIN_DB);
        let p = w.hear(alice, bob);
        let v = p.via.expect("par le croisement");
        let (jid, j) = w.junctions().next().unwrap();
        assert_eq!(v.hops().collect::<Vec<_>>(), [Hop::Junction(jid)], "{v:?}");
        assert!(dist(v.point, [15.0, 0.0, EAR]) < 1e-3);
        // Comme l'angle d'un L (-4 dB, chemin plus long, couloirs), moins la
        // part qui continue tout droit : -3,5 dB (gains des deux couloirs
        // plafonnés ensemble).
        let main = j.arms.iter().find(|a| a.1 == 2).unwrap().0;
        let branch = j.arms.iter().find(|a| a.1 == 1).unwrap().0;
        let expected = -CORNER_DB + 20.0 * (dist(alice, bob) / 23.0).log10() + j.split_db(main, branch)
            + (w.corridor(branch).unwrap().guide_db(10.0) + w.corridor(main).unwrap().guide_db(13.0)).min(MAX_GAIN_DB);
        assert!((p.muffle.db - expected).abs() < 0.3, "{p:?} (prévu {expected:.1})");
        assert!((p.muffle.cutoff - CORNER_CUTOFF).abs() < 50.0);
    }

    /// Tout droit le long du couloir principal : le croisement passé en
    /// emporte une part (-3,5 dB) ; sans la branche, rien.
    #[test]
    fn passing_a_junction_costs_its_share() {
        let (alice, bob) = ([28.0, 0.0, EAR], [2.0, 0.0, EAR]);
        let with = t_corridor(true).hear(alice, bob);
        let without = t_corridor(false).hear(alice, bob);
        assert!(with.via.is_none() && without.via.is_none());
        assert!((without.muffle.db - with.muffle.db - 3.52).abs() < 0.05, "{with:?} {without:?}");
        // Avant le croisement : rien de perdu.
        let before = t_corridor(true).hear([10.0, 0.0, EAR], bob);
        let before0 = t_corridor(false).hear([10.0, 0.0, EAR], bob);
        assert!((before.muffle.db - before0.muffle.db).abs() < 1e-3);
    }

    /// Un quadrillage de 25 × 25 couloirs (625 croisements en X) : se
    /// construit et se parcourt vite.
    #[test]
    fn corridor_grid_cost() {
        let mut w = World::default();
        let t = std::time::Instant::now();
        for i in 0..25 {
            let v = i as f32 * 10.0;
            w.add_corridor("r", hall(&[[-5.0, v], [245.0, v]])).unwrap();
            w.add_corridor("r", hall(&[[v, -5.0], [v, 245.0]])).unwrap();
        }
        let built = t.elapsed();
        assert_eq!(w.junction_count(), 625);
        assert!(w.junctions().all(|(_, j)| j.arms.len() == 2 && (j.split_db(j.arms[0].0, j.arms[1].0) + 6.02).abs() < 0.01));
        let t = std::time::Instant::now();
        for i in 0..1000 {
            let x = (i % 20) as f32 * 10.0 + 3.0;
            w.hear([x, 50.0, EAR], [x + 7.0, 52.0, EAR]);
        }
        println!("quadrillage : construit en {built:?}, 1000 recherches en {:?}", t.elapsed());
        within(built, 2000);
        within(t.elapsed(), 4000);
        // Tout droit le long d'un couloir : un croisement passé, -6 dB.
        let p = w.hear([1.0, 50.0, EAR], [19.0, 50.0, EAR]);
        let c = w.corridor_with([1.0, 50.0, EAR], [19.0, 50.0, EAR]).unwrap().1.guide_db(18.0);
        assert!((p.muffle.db - (c - 6.02)).abs() < 0.05, "{p:?}");
    }

    /// Un L fait de deux couloirs bout à bout se passe comme un L d'un seul
    /// couloir (le croisement remplace l'angle, sans perte de partage).
    #[test]
    fn two_corridors_end_to_end() {
        let (mut two, _) = l_corridor(false);
        two.add_corridor("r", hall(&[[0.0, 0.0], [15.0, 0.0]])).unwrap();
        two.add_corridor("r", hall(&[[15.0, 0.0], [15.0, 15.0]])).unwrap();
        let (one, _) = l_corridor(true);
        let (alice, bob) = ([15.0, 10.0, EAR], [2.0, 0.0, EAR]);
        let (p, q) = (two.hear(alice, bob), one.hear(alice, bob));
        assert!(matches!(p.via.unwrap().chain[0], Some(Hop::Junction(_))), "{p:?}");
        // Le guide se compte par couloir : deux couloirs, deux gains (plafond
        // commun de 6 dB) ; l'angle et la distance sont les mêmes.
        assert!(p.muffle.db >= q.muffle.db - 0.01 && p.muffle.db <= q.muffle.db + MAX_GAIN_DB, "{p:?} {q:?}");
        assert_eq!(p.muffle.cutoff, q.muffle.cutoff);
    }

    /// Des volées déclarées dans le puits d'une cage : leurs paliers
    /// remplacent les demi-paliers supposés, à l'ajout comme au retrait,
    /// que la cage vienne avant ou après.
    #[test]
    fn flights_in_stairwell() {
        let mut w = World::default();
        let well = || Stairwell::new([0.0, 0.0], [4.0, 6.0], 0.0, vec![0.0, 4.0, 8.0], 0.8).unwrap();
        let id = w.add_stairwell("r", well()).unwrap();
        let tops = |w: &World, id: u32| w.stairwell(id).unwrap().plates().iter().map(|p| p.top).filter(|z| z.is_finite()).collect::<Vec<f32>>();
        assert_eq!(tops(&w, id), [0.0, 2.0, 4.0, 6.0, 8.0]);
        // Du rez-de-chaussée au 1er : une volée droite, sans demi-palier.
        let straight = w.add_stairs("r", Stairs::new([-1.0, -2.5, 0.0], [-1.0, 2.5, 4.0], 1.5, 0.6).unwrap()).unwrap();
        assert_eq!(tops(&w, id), [0.0, 4.0, 6.0, 8.0]);
        assert_eq!(w.stairwell(id).unwrap().flights(), [straight]);
        // Du 1er au 2e : deux volées qui tournent à 5,5 m.
        w.add_stairs("r", Stairs::new([-1.0, -2.0, 4.0], [-1.0, 2.0, 5.5], 1.5, 0.6).unwrap()).unwrap();
        w.add_stairs("r", Stairs::new([1.0, 2.0, 5.5], [1.0, -2.0, 8.0], 1.5, 0.6).unwrap()).unwrap();
        assert_eq!(tops(&w, id), [0.0, 4.0, 5.5, 8.0]);
        let half = w.stairwell(id).unwrap().plates()[2];
        assert!((half.cover - 0.25).abs() < 1e-6, "1,5 m sur les 4 m du petit côté, dans 24 m² : {}", half.cover);
        // Un escalier hors du puits n'y change rien.
        w.add_stairs("r", Stairs::new([10.0, -2.5, 0.0], [10.0, 2.5, 4.0], 1.5, 0.6).unwrap()).unwrap();
        assert_eq!(w.stairwell(id).unwrap().flights().len(), 3);
        // Retrait : le demi-palier supposé revient.
        assert!(w.remove("r", straight));
        assert_eq!(tops(&w, id), [0.0, 2.0, 4.0, 5.5, 8.0]);
        // Une cage posée après ses escaliers les trouve.
        let late = w.add_stairwell("r", well()).unwrap();
        assert_eq!(tops(&w, late), [0.0, 2.0, 4.0, 5.5, 8.0]);
    }

    /// Un escalier ouvert ne résonne que hors de toute pièce ; avec une
    /// acoustique donnée, c'est une pièce à part entière, même dans une salle.
    #[test]
    fn stairs_room() {
        let st = || Stairs::new([0.0, 0.0, 0.0], [0.0, 5.0, 3.0], 1.5, 0.6).unwrap();
        let mut w = World::default();
        let id = w.add_stairs("r", st()).unwrap();
        assert_eq!(w.room_at([0.0, 1.0, 1.6]), Some(id), "au pied");
        assert_eq!(w.room_at([0.0, 5.0, 3.0 + STAND_HEIGHT]), Some(id), "palier du haut");
        assert_eq!(w.room_at([2.0, 2.5, 2.0]), None, "à côté");
        let a = &w.room(id).unwrap().acoustics;
        assert!((0.3..1.5).contains(&a.rt60), "{}", a.rt60);
        let mut soft = World::default();
        let sid = soft.add_stairs("r", Stairs::new([0.0, 0.0, 0.0], [0.0, 5.0, 3.0], 1.5, 0.1).unwrap()).unwrap();
        assert!(soft.room(sid).unwrap().acoustics.rt60 < a.rt60, "parois moins dures, traîne plus courte");
        // D'où on l'entend : la volée au plus près, à hauteur d'oreille.
        assert_eq!(w.room_point(id, [3.0, 2.5, 9.0]), Some([0.0, 2.5, 1.5 + STAND_HEIGHT]));
        assert_eq!(w.room_point(id, [0.0, -4.0, 0.0]), Some([0.0, 0.0, STAND_HEIGHT]));
        // Dans une salle : la salle.
        let hall = w.add_room("r", Room::new([0.0, 0.0, 4.0], [30.0, 30.0, 8.0], 0.0, Acoustics::preset("eglise").unwrap()).unwrap()).unwrap();
        assert_eq!(w.room_at([0.0, 1.0, 1.6]), Some(hall));
        // Cage fermée : l'escalier, plus petit que la salle.
        let closed = w.add_stairs("r", st().with_acoustics(Acoustics::preset("cage_escalier").unwrap())).unwrap();
        assert!(w.stair(closed).unwrap().is_enclosed());
        assert_eq!(w.room_at([0.0, 1.0, 1.6]), Some(closed));
        w.remove("r", closed);
        assert_eq!(w.room_at([0.0, 1.0, 1.6]), Some(hall));
    }

    /// Deux étages : rez-de-chaussée au sol (z = 0), dalle de béton de 30 cm
    /// sous l'étage (z = 3). Escalier de (2, -5) en bas à (2, 3) en haut,
    /// 1,5 m de large. Joueurs à 1 m au-dessus de leur sol.
    fn two_floors(with_stairs: bool) -> (World, Option<u32>) {
        let mut w = World::default();
        w.add("r", Wall::new([10.0, 0.0, 2.85], [30.0, 20.0, 0.3], 0.0, Material::Concrete).unwrap()).unwrap();
        let id = with_stairs.then(|| w.add_stairs("r", Stairs::new([2.0, -5.0, 0.0], [2.0, 3.0, 3.0], 1.5, 0.6).unwrap()).unwrap());
        (w, id)
    }

    #[test]
    fn stairs_shape() {
        assert!(Stairs::new([0.0, 0.0, 0.0], [0.0, 5.0, 0.5], 1.5, 0.6).is_err(), "trop bas");
        assert!(Stairs::new([0.0, 0.0, 3.0], [0.0, 5.0, 0.0], 1.5, 0.6).is_err(), "à l'envers");
        assert!(Stairs::new([0.0, 0.0, 0.0], [0.0, 0.1, 3.0], 1.5, 0.6).is_err(), "volée trop courte");
        assert!(Stairs::new([0.0, 0.0, 0.0], [0.0, 5.0, 3.0], 0.2, 0.6).is_err(), "trop étroit");
        assert!(Stairs::new([0.0, f32::NAN, 0.0], [0.0, 5.0, 3.0], 1.5, 0.6).is_err());
        let s = Stairs::new([2.0, -5.0, 0.0], [2.0, 3.0, 3.0], 1.5, 0.6).unwrap();
        // La cage couvre la volée et la dalle du haut, pas le sol du bas.
        assert!(s.contains([2.0, -1.0, 2.9]) && s.contains([2.5, 3.5, 2.9]) && !s.contains([4.0, -1.0, 2.9]) && !s.contains([2.0, -1.0, -0.1]));
        assert_eq!(s.landing(true), [2.0, 3.0, 4.0]);
        let mut w = World::default();
        let id = w.add_stairs("r", s).unwrap();
        assert_eq!(w.stairs_count(), 1);
        assert!(!w.remove("autre", id) && w.remove("r", id));
        assert!(w.is_empty() && w.grid.is_empty());
    }

    /// La cage perce la dalle : on se voit (et s'entend) par la trémie. Un
    /// mur vertical dans la cage, lui, compte toujours.
    #[test]
    fn stairwell_pierces_the_slab() {
        let (w, _) = two_floors(true);
        let (up, down) = ([2.0, 2.0, 4.0], [2.0, -4.0, 1.0]);
        assert_eq!(w.between(up, down), (Muffle::CLEAR, 0), "par la trémie");
        let (bare, _) = two_floors(false);
        assert_eq!(bare.between(up, down).0, Material::Concrete.muffle(), "sans escalier : la dalle");
        // À côté de la cage : la dalle.
        assert_eq!(w.between([6.0, 2.0, 4.0], [6.0, -4.0, 1.0]).0, Material::Concrete.muffle());
        let mut v = w;
        v.add("r", Wall::segment([1.0, -1.0], [3.0, -1.0], 0.0, 6.0, 0.2, Material::Drywall).unwrap()).unwrap();
        assert_eq!(v.between(up, down).0, Material::Drywall.muffle(), "un mur dans la cage compte");
    }

    /// Alice à l'étage, Bob au rez-de-chaussée, la dalle entre eux : la voix
    /// monte par l'escalier, et semble venir du palier du haut.
    #[test]
    fn voice_climbs_the_stairs() {
        let (alice, bob) = ([4.0, 6.0, 4.0], [4.0, -8.0, 1.0]);
        let (bare, _) = two_floors(false);
        assert_eq!(bare.hear(alice, bob).muffle, Material::Concrete.muffle(), "sans escalier : la dalle");
        let (w, id) = two_floors(true);
        let id = id.unwrap();
        let p = w.hear(alice, bob);
        let v = p.via.expect("par l'escalier");
        assert_eq!(v.hops().collect::<Vec<_>>(), [Hop::Stairs { stairs: id, up: false }], "{p:?}");
        assert_eq!(v.point, [2.0, 3.0, 4.0], "palier du haut");
        // Deux paliers à ~39° : -3,5 dB ; 1,4 m de plus : -0,8 dB ; la cage
        // sur 8,5 m : +3,9 dB.
        assert!((v.angle - 77.6).abs() < 1.0, "{v:?}");
        assert!((p.muffle.db + 0.4).abs() < 0.5, "{p:?}");
        assert!(p.muffle.cutoff > 5_000.0 && p.muffle.cutoff < 7_000.0, "{p:?}");
        assert_eq!(p.walls, 0);
        // Dans l'autre sens : le même chemin, monté.
        let q = w.hear(bob, alice);
        assert_eq!(q.via.unwrap().hops().collect::<Vec<_>>(), [Hop::Stairs { stairs: id, up: true }]);
        assert!((q.muffle.db - p.muffle.db).abs() < 0.05);
        // Plus loin de l'escalier (8 m) : plus faible, mais toujours mieux
        // que la dalle. (Au-delà de la zone de recherche, environ les trois
        // quarts de la distance entre les joueurs, il n'est plus trouvé.)
        let far = w.hear([10.0, 6.0, 4.0], [10.0, -8.0, 1.0]);
        assert!(far.muffle.db < p.muffle.db - 3.0 && far.muffle.db > Material::Concrete.muffle().db, "{far:?}");
    }

    /// Tour de quatre niveaux (sols à 0, 4, 8, 12 m), dalles de béton de
    /// 30 cm sur 30 × 20 m ; cage d'escalier de 4 × 6 m au bord (x = 0).
    fn tower(with_well: bool) -> (World, Option<u32>) {
        let mut w = World::default();
        for f in [4.0, 8.0, 12.0] {
            w.add("r", Wall::new([10.0, 0.0, f - 0.15], [30.0, 20.0, 0.3], 0.0, Material::Concrete).unwrap()).unwrap();
        }
        let id = with_well.then(|| w.add_stairwell("r", Stairwell::new([0.0, 0.0], [4.0, 6.0], 0.0, vec![0.0, 4.0, 8.0, 12.0], 0.6).unwrap()).unwrap());
        (w, id)
    }

    #[test]
    fn stairwell_shape() {
        let ok = |f: Vec<f32>| Stairwell::new([0.0, 0.0], [4.0, 6.0], 0.0, f, 0.6);
        assert!(ok(vec![0.0]).is_err(), "un seul étage");
        assert!(ok(vec![0.0, 4.0, 3.0]).is_err(), "dans le désordre");
        assert!(ok(vec![0.0, 1.0]).is_err(), "étages trop serrés");
        assert!(ok(vec![0.0, f32::NAN]).is_err());
        assert!(Stairwell::new([0.0, 0.0], [0.5, 6.0], 0.0, vec![0.0, 4.0], 0.6).is_err(), "trop étroite");
        assert!(ok((0..MAX_WELL_FLOORS).map(|i| i as f32 * 3.0).collect()).is_ok());
        assert!(ok((0..=MAX_WELL_FLOORS).map(|i| i as f32 * 3.0).collect()).is_err());
        let s = ok(vec![0.0, 4.0, 8.0, 12.0]).unwrap();
        // Étage d'une oreille : sol + 1 m, avec un peu de marge.
        assert_eq!([s.floor_of(1.0), s.floor_of(0.5), s.floor_of(4.3), s.floor_of(5.0), s.floor_of(13.0)], [Some(0), Some(0), Some(0), Some(1), Some(3)]);
        assert_eq!([s.floor_of(-1.0), s.floor_of(17.0)], [None, None], "sous la cage, au-dessus du toit");
        assert_eq!(s.landing(2), [0.0, 0.0, 9.0]);
        assert!(s.contains([1.5, 2.5, 7.9]) && s.contains([0.0, 0.0, 14.0]) && !s.contains([2.5, 0.0, 7.9]) && !s.contains([0.0, 0.0, -0.1]));
        assert_eq!(Stairwell::floors_muffle(0), Muffle::CLEAR);
        let m = Stairwell::floors_muffle(2);
        assert!((m.db + 3.0).abs() < 1e-4 && m.cutoff < OPEN);
        let mut w = World::default();
        let id = w.add_stairwell("r", s).unwrap();
        assert_eq!(w.stairwell_count(), 1);
        assert!(!w.remove("autre", id) && w.remove("r", id));
        assert!(w.is_empty() && w.grid.is_empty());
        w.add_stairwell("r", ok(vec![0.0, 4.0]).unwrap()).unwrap();
        assert_eq!(w.remove_owner("r"), 1);
    }

    /// Le puits est une pièce : il résonne, et l'emporte sur le bâtiment.
    #[test]
    fn stairwell_is_a_room() {
        let (mut w, id) = tower(true);
        let id = id.unwrap();
        assert_eq!(w.room_at([0.0, 0.0, 6.0]), Some(id));
        assert_eq!(w.room_at([6.0, 0.0, 6.0]), None);
        let r = w.room(id).unwrap();
        assert_eq!(r.acoustics.name, "cage_escalier");
        // 4 × 6 × 14,4 m, réflectivité 0,6 : α = 0,11, RT60 ≈ 1,5 s.
        assert!((r.acoustics.rt60 - 1.5).abs() < 0.05, "{:?}", r.acoustics);
        assert!((r.acoustics.predelay_ms - 11.7).abs() < 0.1 && r.acoustics.reflectivity == 0.6);
        // Plus nu, plus long ; plus absorbant, plus court.
        let rt = |refl: f32| Stairwell::new([0.0, 0.0], [4.0, 6.0], 0.0, vec![0.0, 4.0, 8.0], refl).unwrap().room().acoustics.rt60;
        assert!(rt(0.9) > 3.0 && rt(0.0) < 1.0, "{} {}", rt(0.9), rt(0.0));
        // Le bâtiment autour : plus grand, la cage l'emporte dans le puits.
        let building = w.add_room("r", Room::new([10.0, 0.0, 7.0], [30.0, 20.0, 14.0], 0.0, Acoustics::preset("piece").unwrap()).unwrap()).unwrap();
        assert_eq!(w.room_at([0.0, 0.0, 6.0]), Some(id));
        assert_eq!(w.room_at([6.0, 0.0, 6.0]), Some(building));
        assert_eq!(w.room_count(), 1, "les cages ne comptent pas parmi les pièces déclarées");
        // Son palier, à la hauteur de l'oreille (dans les limites du puits).
        assert_eq!(w.room_point(id, [12.0, 3.0, 9.0]), Some([0.0, 0.0, 9.0]));
        assert_eq!(w.room_point(id, [12.0, 3.0, 40.0]), Some([0.0, 0.0, 13.0]));
        assert_eq!(w.room_point(building, [0.0; 3]), Some([10.0, 0.0, 7.0]));
        // Acoustique imposée.
        let s = Stairwell::new([0.0, 0.0], [4.0, 6.0], 0.0, vec![0.0, 4.0], 0.6).unwrap().with_acoustics(Acoustics::preset("eglise").unwrap());
        assert_eq!(s.room().acoustics.name, "eglise");
        // Sol, trois demi-paliers, trois paliers, plafond.
        let p = w.stairwell(id).unwrap().plates();
        assert_eq!(p.len(), 8);
        assert_eq!((p[0].cover, p[1].top, p[1].cover, p[2].top, p[2].bottom, p[2].cover), (1.0, 2.0, HALF_LANDING_COVER, 4.0, 3.7, LANDING_COVER));
        assert_eq!((p[7].bottom, p[7].cover), (14.5, 1.0));
        assert!(w.remove("r", id));
        assert_eq!(w.room_at([0.0, 0.0, 6.0]), Some(building));
        assert!(w.room(id).is_none());
    }

    /// Le puits perce toutes les dalles : on s'entend d'un bout à l'autre
    /// par le jour de l'escalier ; à côté, trois dalles.
    #[test]
    fn stairwell_pierces_every_slab() {
        let (w, _) = tower(true);
        assert_eq!(w.between([0.5, 0.5, 1.0], [-0.5, -0.5, 13.0]), (Muffle::CLEAR, 0));
        // (Au-delà de deux dalles, le plancher de -40 dB est atteint.)
        let (m, n) = w.between([5.0, 0.0, 1.0], [5.0, 0.0, 13.0]);
        assert!(n >= 2 && m.db <= MIN_DB + 0.01, "{m:?} {n}");
    }

    /// Bob au rez-de-chaussée, Alice au 1er, au 2e puis au 3e, à 6 m de la
    /// cage : la voix passe par le puits.
    #[test]
    fn voice_travels_up_the_stairwell() {
        let bob = [6.0, 0.0, 1.0];
        let (bare, _) = tower(false);
        let (w, id) = tower(true);
        let id = id.unwrap();
        for (floor, z) in [(1u8, 5.0), (2, 9.0), (3, 13.0)] {
            let alice = [6.0, 0.0, z];
            let p = w.hear(alice, bob);
            let v = p.via.expect("par la cage");
            assert_eq!(v.hops().collect::<Vec<_>>(), [Hop::Well { well: id, from: floor, to: 0 }], "{p:?}");
            assert_eq!(v.point, [0.0, 0.0, z], "palier de l'étage d'Alice");
            assert!((v.angle - 180.0).abs() < 1.0, "{v:?}");
            assert!(p.muffle.db > bare.hear(alice, bob).muffle.db + 2.0, "mieux que les dalles : {p:?}");
            assert!(p.muffle.cutoff < 4_000.0, "{p:?}");
            // Dans l'autre sens : le même chemin, monté.
            let q = w.hear(bob, alice);
            assert_eq!(q.via.unwrap().hops().collect::<Vec<_>>(), [Hop::Well { well: id, from: 0, to: floor }]);
            assert!((q.muffle.db - p.muffle.db).abs() < 0.05, "{p:?} {q:?}");
        }
        // Au 3e : deux virages de 90° (-8 dB), trois étages (-4,5 dB), 24 m
        // au lieu de 12 (-6 dB), le puits sur 12 m (+3,6 dB).
        let p = w.hear([6.0, 0.0, 13.0], bob);
        assert!((p.muffle.db + 14.9).abs() < 0.3, "{p:?}");
        // Même étage : la cage ne sert à rien.
        assert!(w.hear([6.0, 5.0, 1.0], bob).via.is_none());
        // Au 1er, à 12 m de la cage : 28 m de détour pour 4 m, la dalle seule
        // (-22 dB) l'emporte.
        let p = w.hear([12.0, 0.0, 5.0], [12.0, 0.0, 1.0]);
        assert!(p.via.is_none() && p.muffle == Material::Concrete.muffle(), "{p:?}");
    }

    /// Une cage fermée de murs, avec une porte au rez-de-chaussée : la voix
    /// sort par la porte, puis monte.
    #[test]
    fn door_then_stairwell() {
        let (mut w, id) = tower(true);
        // Mur du puits côté Bob (x = 2), du sol au plafond du rez-de-chaussée.
        w.add("r", Wall::segment([2.1, -3.0], [2.1, 3.0], 0.0, 3.7, 0.2, Material::Concrete).unwrap()).unwrap();
        let door = w.add_door("r", Door::new(Wall::segment([2.1, -0.5], [2.1, 0.5], 0.0, 2.2, 0.5, Material::Wood).unwrap(), 1.0).unwrap()).unwrap();
        let p = w.hear([6.0, 3.0, 1.0], [6.0, 0.0, 9.0]);
        let v = p.via.expect("par la porte puis la cage");
        assert_eq!(v.hops().collect::<Vec<_>>(), [Hop::Door(door), Hop::Well { well: id.unwrap(), from: 0, to: 2 }], "{p:?}");
        assert_eq!(p.walls, 0);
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
