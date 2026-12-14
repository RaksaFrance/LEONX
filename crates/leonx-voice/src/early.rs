//! Premières réflexions : les échos des parois proches.
//!
//! Dans une pièce, on n'entend pas seulement la voix directe puis une traîne
//! diffuse : quelques millisecondes après la voix arrivent ses échos sur
//! chaque paroi (murs, sol, plafond). Ce sont eux qui disent la taille de la
//! pièce et où l'on s'y trouve (un mur tout proche, une cage d'escalier).
//!
//! Méthode des sources images : pour chaque face de la boîte de la pièce, on
//! place le reflet de l'orateur de l'autre côté de la face, comme dans un
//! miroir. Le chemin de l'écho est la ligne droite de ce reflet à
//! l'auditeur : son retard (chemin en plus / vitesse du son), son volume
//! (réflectivité × distance directe / distance du reflet) et sa direction
//! (placée en stéréo comme la voix 3D).
//!
//! Premier ordre : un rebond, six échos (une face chacun). Second ordre :
//! deux rebonds, dix-huit de plus : sur les deux murs opposés d'un même
//! axe (aller-retour), ou sur deux faces voisines (un coin, l'arête entre un
//! mur et le sol). Chaque rebond prend sa part (réflectivité²) et ces échos,
//! qui ont touché deux parois, sont plus sourds. La traîne de la
//! réverbération prend la suite.
//!
//! Dans le puits d'une cage d'escalier, ce ne sont pas le sol du bas et le
//! plafond du haut qui renvoient la voix, mais les **paliers et volées**
//! tout proches : à chaque étage, une plaque horizontale qui couvre la moitié
//! du puits (le reste est le jour de l'escalier), et entre deux étages un
//! demi-palier (un quart). Chaque plaque renvoie sa part ; le son qui passe
//! à travers (par le jour) va rebondir sur les suivantes, plus loin et plus
//! tard. Au second ordre : aller-retour entre le palier du dessous et celui
//! du dessus (le « flottement » des cages d'escalier), et arêtes entre un mur
//! du puits et un palier.
//!
//! Quand quelqu'un bouge, les échos changent de retard : on passe de
//! l'ancien jeu d'échos au nouveau en fondu sur la trame (pas de clic).

use crate::fx::{direction, Listener};
use crate::occlusion::Wall;
use crate::SAMPLE_RATE;
use std::f32::consts::{FRAC_PI_4, SQRT_2};

/// Vitesse du son, en m/s.
pub const SPEED_OF_SOUND: f32 = 343.0;
/// Retard maximal d'un écho (au-delà : la traîne s'en charge), en ms.
pub const MAX_DELAY_MS: f32 = 150.0;
const MAX_DELAY: usize = (SAMPLE_RATE as f32 * MAX_DELAY_MS / 1000.0) as usize;
/// Distance directe minimale (évite des échos démesurés quand on se colle).
const MIN_DIRECT: f32 = 0.5;
/// Écho plus faible que ça (-40 dB) : ignoré (inaudible sous la voix, et
/// moins de calcul).
const MIN_GAIN: f32 = 0.01;
/// Ordre maximal (rebonds par écho).
pub const MAX_ORDER: u8 = 2;

/// Un écho : retard (échantillons) et gains gauche / droite.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Tap {
    pub delay: usize,
    pub left: f32,
    pub right: f32,
    /// Nombre de rebonds (1 ou 2).
    pub order: u8,
}

impl Tap {
    pub fn delay_ms(&self) -> f32 {
        self.delay as f32 * 1000.0 / SAMPLE_RATE as f32
    }

    pub fn gain(&self) -> f32 {
        ((self.left * self.left + self.right * self.right) / 2.0).sqrt()
    }
}

/// Une plaque horizontale dans un puits : palier, demi-palier, sol ou
/// plafond. Elle renvoie le son par-dessus (`top`) vers ce qui est au-dessus,
/// par-dessous (`bottom`) vers ce qui est en dessous, en proportion de ce
/// qu'elle couvre du puits (`cover`, 0 à 1) ; le reste passe à travers.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Plate {
    pub top: f32,
    pub bottom: f32,
    pub cover: f32,
}

/// Un écho venu de l'image `img` (repère de la boîte `room`), de gain `gain`.
fn tap(room: &Wall, listener: &Listener, l: [f32; 3], img: [f32; 3], direct: f32, gain: f32, order: u8) -> Option<Tap> {
    let d = ((l[0] - img[0]).powi(2) + (l[1] - img[1]).powi(2) + (l[2] - img[2]).powi(2)).sqrt();
    let delay = ((d - direct) / SPEED_OF_SOUND * SAMPLE_RATE as f32) as usize;
    let gain = gain * direct / d;
    if d <= direct || delay == 0 || delay >= MAX_DELAY || gain < MIN_GAIN {
        return None;
    }
    let (pan, front) = direction(listener, room.from_local(img));
    let theta = FRAC_PI_4 * (1.0 + 0.8 * pan.clamp(-1.0, 1.0));
    // Écho venu de derrière : un peu plus faible (l'oreille est tournée).
    let back = if front < 0.0 { 1.0 + 0.25 * front } else { 1.0 };
    Some(Tap { delay, left: theta.cos() * SQRT_2 * gain * back, right: theta.sin() * SQRT_2 * gain * back, order })
}

/// Position d'une image le long d'un axe, après `n` rebonds (n < 0 : en
/// commençant par la face négative) dans une boîte de demi-taille `h` :
/// x = 2·n·h + (−1)ⁿ·s.
fn image_coord(n: i32, h: f32, s: f32) -> f32 {
    2.0 * n as f32 * h + if n % 2 == 0 { s } else { -s }
}

/// Échos d'un orateur pour un auditeur, tous deux dans la pièce `room`
/// (boîte), de réflectivité `reflectivity`, jusqu'à `order` rebonds (1 ou 2).
pub fn image_sources(room: &Wall, reflectivity: f32, listener: &Listener, speaker: [f32; 3], order: u8) -> Vec<Tap> {
    let (l, s) = (room.to_local(listener.pos), room.to_local(speaker));
    let dist = |a: [f32; 3], b: [f32; 3]| ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)).sqrt();
    let direct = dist(l, s).max(MIN_DIRECT);
    let r = reflectivity.clamp(0.0, 0.95);
    let order = order.clamp(1, MAX_ORDER) as i32;
    let mut taps = Vec::with_capacity(24);
    for nx in -order..=order {
        for ny in -order..=order {
            for nz in -order..=order {
                let k = nx.abs() + ny.abs() + nz.abs();
                if k == 0 || k > order {
                    continue;
                }
                let img = [image_coord(nx, room.half[0], s[0]), image_coord(ny, room.half[1], s[1]), image_coord(nz, room.half[2], s[2])];
                taps.extend(tap(room, listener, l, img, direct, r.powi(k), k as u8));
            }
        }
    }
    taps.sort_by(|a, b| a.delay.cmp(&b.delay).then(a.order.cmp(&b.order)));
    taps
}

/// Échos dans le puits `shaft` d'une cage d'escalier : les quatre murs du
/// puits (comme une pièce), et, au lieu du sol et du plafond, les plaques
/// `plates` (altitudes du monde) au-dessous et au-dessus des deux joueurs.
pub fn shaft_sources(shaft: &Wall, plates: &[Plate], reflectivity: f32, listener: &Listener, speaker: [f32; 3], order: u8) -> Vec<Tap> {
    let (l, s) = (shaft.to_local(listener.pos), shaft.to_local(speaker));
    let dist = |a: [f32; 3], b: [f32; 3]| ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)).sqrt();
    let direct = dist(l, s).max(MIN_DIRECT);
    let r = reflectivity.clamp(0.0, 0.95);
    let order = order.clamp(1, MAX_ORDER) as i32;
    let mut taps = Vec::with_capacity(32);
    // Les murs du puits (et leurs coins au second ordre).
    let mut walls = Vec::with_capacity(4);
    for nx in -order..=order {
        for ny in -order..=order {
            let k = nx.abs() + ny.abs();
            if k == 0 || k > order {
                continue;
            }
            let img = [image_coord(nx, shaft.half[0], s[0]), image_coord(ny, shaft.half[1], s[1]), s[2]];
            if k == 1 {
                walls.push(img);
            }
            taps.extend(tap(shaft, listener, l, img, direct, r.powi(k), k as u8));
        }
    }
    // Les plaques : du plus proche au plus loin, au-dessous puis au-dessus
    // des deux joueurs. Ce qui passe à travers une plaque (aller et retour)
    // va jusqu'à la suivante. (altitude du reflet, part renvoyée)
    let cz = shaft.center[2];
    let (lo, hi) = (l[2].min(s[2]) + cz, l[2].max(s[2]) + cz);
    let mut below: Vec<&Plate> = plates.iter().filter(|p| p.top <= lo).collect();
    below.sort_by(|a, b| b.top.total_cmp(&a.top));
    let mut above: Vec<&Plate> = plates.iter().filter(|p| p.bottom >= hi).collect();
    above.sort_by(|a, b| a.bottom.total_cmp(&b.bottom));
    let mirrors = |list: &[&Plate], face: fn(&Plate) -> f32| {
        let mut through = 1.0f32;
        let mut out = Vec::new();
        for p in list {
            let cover = p.cover.clamp(0.0, 1.0);
            out.push((face(p) - cz, cover * through));
            through *= (1.0 - cover) * (1.0 - cover);
            if through * r < MIN_GAIN {
                break;
            }
        }
        out
    };
    let down = mirrors(&below, |p| p.top);
    let up = mirrors(&above, |p| p.bottom);
    for &(z, part) in down.iter().chain(&up) {
        taps.extend(tap(shaft, listener, l, [s[0], s[1], 2.0 * z - s[2]], direct, r * part, 1));
    }
    if order >= 2 {
        // Arêtes : un mur du puits et la plaque la plus proche.
        for &(z, part) in down.first().into_iter().chain(up.first()) {
            for w in &walls {
                taps.extend(tap(shaft, listener, l, [w[0], w[1], 2.0 * z - s[2]], direct, r * r * part, 2));
            }
        }
        // Aller-retour entre le palier du dessous et celui du dessus.
        if let (Some(&(zb, pb)), Some(&(za, pa))) = (down.first(), up.first()) {
            for z in [s[2] + 2.0 * (za - zb), s[2] - 2.0 * (za - zb)] {
                taps.extend(tap(shaft, listener, l, [s[0], s[1], z], direct, r * r * pb * pa, 2));
            }
        }
    }
    taps.sort_by(|a, b| a.delay.cmp(&b.delay).then(a.order.cmp(&b.order)));
    taps
}

/// Échos d'un orateur : ligne à retard et jeu d'échos courant.
#[derive(Debug, Clone)]
pub struct Early {
    buf: Vec<f32>,
    pos: usize,
    taps: Vec<Tap>,
    active: bool,
    /// Amortissement des aigus (parois) : état des passe-bas, gauche /
    /// droite, pour les échos à un rebond puis à deux (plus sourds).
    lp: [f32; 4],
}

impl Default for Early {
    fn default() -> Self {
        Self { buf: vec![0.0; MAX_DELAY + crate::FRAME], pos: 0, taps: Vec::new(), active: false, lp: [0.0; 4] }
    }
}

impl Early {
    /// Ajoute à `out` (stéréo entrelacée) les échos de `frame` (mono, déjà au
    /// bon volume). `taps` : nouveaux échos (vide : aucun, on s'éteint en
    /// fondu). `damping` : fréquence au-dessus de laquelle les parois
    /// absorbent.
    pub fn process(&mut self, frame: &[f32], taps: Vec<Tap>, damping: f32, out: &mut [f32]) {
        if !self.active && taps.is_empty() {
            return;
        }
        if !self.active {
            self.buf.fill(0.0);
            self.lp = [0.0; 4];
            self.active = true;
        }
        let n = self.buf.len();
        let start = self.pos;
        for (i, x) in frame.iter().enumerate() {
            self.buf[(start + i) % n] = if x.is_finite() { *x } else { 0.0 };
        }
        self.pos = (start + frame.len()) % n;
        let coef = |fc: f32| (-std::f32::consts::TAU * fc.clamp(300.0, 16_000.0) / SAMPLE_RATE as f32).exp();
        // Deux rebonds : les aigus ont été absorbés deux fois.
        let (a1, a2) = (coef(damping), coef(damping * 0.6));
        let len = frame.len().max(1) as f32;
        let buf = &self.buf;
        // (gauche, droite) des échos à un rebond, puis à deux.
        let read = |taps: &[Tap], i: usize| {
            taps.iter().fold([0.0f32; 4], |mut acc, t| {
                let v = buf[(start + i + n - t.delay) % n];
                let b = if t.order >= 2 { 2 } else { 0 };
                acc[b] += v * t.left;
                acc[b + 1] += v * t.right;
                acc
            })
        };
        // Fondu de l'ancien jeu d'échos vers le nouveau, seulement s'il a changé.
        let changed = self.taps != taps;
        for i in 0..frame.len() {
            let mut x = read(&taps, i);
            if changed {
                let w = (i as f32 + 0.5) / len;
                let old = read(&self.taps, i);
                for (x, o) in x.iter_mut().zip(old) {
                    *x = o * (1.0 - w) + *x * w;
                }
            }
            for c in 0..4 {
                let a = if c < 2 { a1 } else { a2 };
                self.lp[c] = (1.0 - a) * x[c] + a * self.lp[c];
            }
            if let Some(o) = out.get_mut(2 * i..2 * i + 2) {
                o[0] += self.lp[0] + self.lp[2];
                o[1] += self.lp[1] + self.lp[3];
            }
        }
        if taps.is_empty() {
            self.active = false;
        }
        self.taps = taps;
    }

    /// Échos en cours.
    pub fn taps(&self) -> &[Tap] {
        &self.taps
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::occlusion::Material;
    use crate::FRAME;

    fn room(heading: f32) -> Wall {
        Wall::new([0.0, 0.0, 1.0], [10.0, 6.0, 4.0], heading, Material::Glass).unwrap()
    }

    /// Les échos sont là où la géométrie les met : retard et volume de
    /// chaque face, et la même chose dans une pièce tournée.
    #[test]
    fn image_source_geometry() {
        let l = Listener { pos: [0.0, 0.0, 1.0], heading: 0.0 };
        let taps = image_sources(&room(0.0), 0.8, &l, [2.0, 0.0, 1.0], 1);
        assert_eq!(taps.len(), 6);
        // Face +x (x = 5) : reflet en x = 8, chemin 8 m contre 2 m direct.
        let ms = (8.0 - 2.0) / SPEED_OF_SOUND * 1000.0;
        let t = taps.iter().find(|t| (t.delay_ms() - ms).abs() < 0.1).expect("écho du mur +x");
        assert!((t.gain() - 0.8 * 2.0 / 8.0).abs() < 0.03, "gain {}", t.gain());
        // L'écho du mur +x vient de l'est : à droite (cap 0 = nord).
        assert!(t.right > t.left);
        // Sol et plafond (z = -1 et 3) : reflets à 2 m sous / au-dessus.
        let floor = (((2.0f32).powi(2) + 4.0f32.powi(2)).sqrt() - 2.0) / SPEED_OF_SOUND * 1000.0;
        assert!(taps.iter().filter(|t| (t.delay_ms() - floor).abs() < 0.1).count() == 2);
        // Pièce et joueurs tournés ensemble de 40° : mêmes retards.
        let rot = |p: [f32; 3]| {
            let (s, c) = 40f32.to_radians().sin_cos();
            [c * p[0] - s * p[1], s * p[0] + c * p[1], p[2]]
        };
        let lr = Listener { pos: rot(l.pos), heading: 40.0 };
        let taps_r = image_sources(&room(40.0), 0.8, &lr, rot([2.0, 0.0, 1.0]), 1);
        let d: Vec<usize> = taps.iter().map(|t| t.delay).collect();
        let dr: Vec<usize> = taps_r.iter().map(|t| t.delay).collect();
        assert_eq!(d, dr);
        // Pièce immense : les échos trop tardifs sont laissés à la traîne.
        let hall = Wall::new([0.0, 0.0, 1.0], [400.0, 400.0, 4.0], 0.0, Material::Glass).unwrap();
        assert_eq!(image_sources(&hall, 0.8, &l, [2.0, 0.0, 1.0], 2).len(), 4);
    }

    /// Puits de 4 × 6 m, étages tous les 4 m (sols à 0, 4, 8), palier de
    /// 30 cm qui couvre la moitié du puits, demi-palier d'un quart.
    fn shaft_plates() -> (Wall, Vec<Plate>) {
        let shaft = Wall::new([0.0, 0.0, 5.3], [4.0, 6.0, 10.4], 0.0, Material::Glass).unwrap();
        let plates = vec![
            Plate { top: 0.0, bottom: f32::NEG_INFINITY, cover: 1.0 },
            Plate { top: 2.0, bottom: 1.8, cover: 0.25 },
            Plate { top: 4.0, bottom: 3.7, cover: 0.5 },
            Plate { top: 6.0, bottom: 5.8, cover: 0.25 },
            Plate { top: 8.0, bottom: 7.7, cover: 0.5 },
            Plate { top: f32::INFINITY, bottom: 10.5, cover: 1.0 },
        ];
        (shaft, plates)
    }

    /// Les paliers renvoient la voix de tout près, pas le fond du puits :
    /// au 1er étage (oreille à 5 m), le palier du dessous (4 m) et le
    /// demi-palier du dessus (5,8 m) ; le sol du rez-de-chaussée, plus loin,
    /// ne renvoie que ce qui a passé le jour.
    #[test]
    fn landings_echo() {
        let (shaft, plates) = shaft_plates();
        let l = Listener { pos: [0.0, -1.0, 5.0], heading: 0.0 };
        let sp = [0.0, 1.0, 5.0];
        let taps = shaft_sources(&shaft, &plates, 0.8, &l, sp, 1);
        let ms = |z: f32| ((4.0f32 + (2.0 * (5.0 - z)).powi(2)).sqrt() - 2.0) / SPEED_OF_SOUND * 1000.0;
        let find = |z: f32| taps.iter().find(|t| (t.delay_ms() - ms(z)).abs() < 0.05).copied();
        let landing = find(4.0).expect("palier du dessous");
        let half = find(5.8).expect("demi-palier du dessus");
        // Palier : 0,8 × 0,5 × (2 m / 2,8 m) ; demi-palier : 0,8 × 0,25 × 2 / 2,6.
        assert!((landing.gain() - 0.8 * 0.5 * 2.0 / 2.83).abs() < 0.02, "{landing:?}");
        assert!((half.gain() - 0.8 * 0.25 * 2.0 / 2.56).abs() < 0.02, "{half:?}");
        // Plus bas : le demi-palier (2 m), puis le sol, par le jour.
        let floor = find(0.0).expect("sol, par le jour");
        // Passé (aller et retour) le palier (moitié) puis le demi-palier (trois quarts).
        let through = 0.5f32.powi(2) * 0.75f32.powi(2);
        let d0 = (4.0f32 + 100.0).sqrt();
        assert!((floor.gain() - 0.8 * through * 2.0 / d0).abs() < 0.01, "{floor:?}");
        assert!(floor.gain() < landing.gain() / 5.0);
        // Quatre murs, et les six plaques : trois en dessous, trois au-dessus.
        assert_eq!(taps.iter().filter(|t| t.order == 1).count(), 10, "{taps:?}");
        // Second ordre : arêtes et aller-retour entre les deux paliers.
        let two = shaft_sources(&shaft, &plates, 0.8, &l, sp, 2);
        let flutter = ((4.0f32 + (2.0f32 * (5.8 - 4.0)).powi(2)).sqrt() - 2.0) / SPEED_OF_SOUND * 1000.0;
        assert!(two.iter().any(|t| t.order == 2 && (t.delay_ms() - flutter).abs() < 0.05), "aller-retour");
        assert!(two.len() > taps.len() + 8);
        // Puits tourné : mêmes retards.
        let rot = |p: [f32; 3]| {
            let (s, c) = 30f32.to_radians().sin_cos();
            [c * p[0] - s * p[1], s * p[0] + c * p[1], p[2]]
        };
        let shaft_r = Wall::new([0.0, 0.0, 5.3], [4.0, 6.0, 10.4], 30.0, Material::Glass).unwrap();
        let lr = Listener { pos: rot(l.pos), heading: 30.0 };
        let d: Vec<usize> = two.iter().map(|t| t.delay).collect();
        let dr: Vec<usize> = shaft_sources(&shaft_r, &plates, 0.8, &lr, rot(sp), 2).iter().map(|t| t.delay).collect();
        assert_eq!(d, dr);
    }

    /// Second ordre : 18 échos de plus (24 en tout), là où la géométrie les
    /// met : un coin (deux murs voisins) et un aller-retour entre deux murs
    /// opposés, avec réflectivité² ; même chose dans une pièce tournée.
    /// Avec un bruit blanc (sans corrélation entre les échos), l'énergie
    /// rendue suit la somme des gains au carré : le second ordre l'augmente.
    #[test]
    fn second_order_adds_energy() {
        let room = Wall::new([0.0, 0.0, 1.5], [4.0, 3.0, 3.0], 0.0, Material::Glass).unwrap();
        let l = Listener { pos: [0.0, 0.0, 1.0], heading: 0.0 };
        let energy = |order: u8| {
            let taps = image_sources(&room, 0.85, &l, [1.0, 0.5, 1.0], order);
            let predicted: f32 = taps.iter().map(|t| t.left * t.left).sum();
            let mut e = Early::default();
            let mut seed = 7u32;
            let (mut out, mut inp) = (0.0f64, 0.0f64);
            for f in 0..200 {
                let input: Vec<f32> = (0..FRAME)
                    .map(|_| {
                        seed ^= seed << 13;
                        seed ^= seed >> 17;
                        seed ^= seed << 5;
                        seed as f32 / u32::MAX as f32 * 2.0 - 1.0
                    })
                    .collect();
                let mut o = vec![0.0f32; FRAME * 2];
                e.process(&input, taps.clone(), 16_000.0, &mut o);
                if f > 20 {
                    out += o.iter().step_by(2).map(|v| (*v as f64).powi(2)).sum::<f64>();
                    inp += input.iter().map(|v| (*v as f64).powi(2)).sum::<f64>();
                }
            }
            (predicted, (out / inp) as f32)
        };
        let (p1, m1) = energy(1);
        let (p2, m2) = energy(2);
        assert!(p2 > p1 * 2.0, "{p1} {p2}");
        // Le filtre d'amortissement mange un peu des aigus : 70 à 100 % du prévu.
        assert!(m1 > p1 * 0.7 && m1 < p1 * 1.05, "ordre 1 : {m1} / {p1}");
        assert!(m2 > p2 * 0.7 && m2 < p2 * 1.05, "ordre 2 : {m2} / {p2}");
    }

    #[test]
    fn second_order_images() {
        let l = Listener { pos: [0.0, 0.0, 1.0], heading: 0.0 };
        let first = image_sources(&room(0.0), 0.8, &l, [2.0, 0.0, 1.0], 1);
        let both = image_sources(&room(0.0), 0.8, &l, [2.0, 0.0, 1.0], 2);
        assert_eq!(both.len(), 24, "{both:?}");
        assert_eq!(both.iter().filter(|t| t.order == 1).count(), 6);
        // Les échos à un rebond n'ont pas changé.
        let f: Vec<(usize, u8)> = both.iter().filter(|t| t.order == 1).map(|t| (t.delay, t.order)).collect();
        assert_eq!(f, first.iter().map(|t| (t.delay, t.order)).collect::<Vec<_>>());
        let find = |d: f32| {
            let ms = (d - 2.0) / SPEED_OF_SOUND * 1000.0;
            both.iter().filter(|t| t.order == 2).find(|t| (t.delay_ms() - ms).abs() < 0.05).copied()
        };
        // Coin (+x, +y) : reflet en (8, 6), à 10 m.
        let corner = find(10.0).expect("écho du coin");
        assert!((corner.gain() - 0.64 * 2.0 / 10.0).abs() < 0.02, "coin : {}", corner.gain());
        // Aller-retour sur l'axe x (+x puis −x) : reflet en x = −20 + 2 = −18.
        let back_forth = find(18.0).expect("aller-retour");
        assert!((back_forth.gain() - 0.64 * 2.0 / 18.0).abs() < 0.02);
        assert!(back_forth.left > back_forth.right, "vient de l'ouest");
        // Rotation : mêmes retards.
        let rot = |p: [f32; 3]| {
            let (s, c) = 25f32.to_radians().sin_cos();
            [c * p[0] - s * p[1], s * p[0] + c * p[1], p[2]]
        };
        let r = image_sources(&room(25.0), 0.8, &Listener { pos: rot(l.pos), heading: 25.0 }, rot([2.0, 0.0, 1.0]), 2);
        assert_eq!(r.iter().map(|t| t.delay).collect::<Vec<_>>(), both.iter().map(|t| t.delay).collect::<Vec<_>>());
        // Parois molles : les échos trop faibles (< -40 dB) sont ignorés.
        assert!(image_sources(&room(0.0), 0.05, &l, [2.0, 0.0, 1.0], 2).len() < 6);
    }

    /// Une impulsion ressort aux bons retards, avec les bons gains.
    #[test]
    fn impulse_comes_back_at_each_tap() {
        let mut e = Early::default();
        let taps = vec![Tap { delay: 300, left: 0.5, right: 0.0, order: 1 }, Tap { delay: 1500, left: 0.0, right: 0.25, order: 1 }];
        let mut out = Vec::new();
        for f in 0..4 {
            let mut input = vec![0.0f32; FRAME];
            if f == 0 {
                input[0] = 1.0;
            }
            let mut o = vec![0.0f32; FRAME * 2];
            e.process(&input, taps.clone(), 16_000.0, &mut o);
            out.extend(o);
        }
        // Première trame en fondu depuis « aucun écho » : l'écho à 300 tombe
        // à 300/960 de la trame. Retrouvé à son retard, au bon côté.
        let peak_l = (0..FRAME * 4).max_by(|a, b| out[2 * a].abs().total_cmp(&out[2 * b].abs())).unwrap();
        let peak_r = (0..FRAME * 4).max_by(|a, b| out[2 * a + 1].abs().total_cmp(&out[2 * b + 1].abs())).unwrap();
        assert!((300..304).contains(&peak_l), "gauche à {peak_l}");
        assert!((1500..1504).contains(&peak_r), "droite à {peak_r}");
        assert!((out[2 * peak_r + 1] - 0.25).abs() < 0.05, "{}", out[2 * peak_r + 1]);
    }

    /// L'orateur se déplace : les retards changent sans saut dans le son.
    #[test]
    fn moving_does_not_click() {
        let mut e = Early::default();
        let mut phase = 0.0f32;
        let mut last = 0.0f32;
        let mut worst = 0.0f32;
        for f in 0..40 {
            let input = crate::tone(&mut phase, 300.0, 0.5, FRAME);
            let delay = if f % 2 == 0 { 400 } else { 1300 };
            let mut o = vec![0.0f32; FRAME * 2];
            e.process(&input, vec![Tap { delay, left: 0.5, right: 0.5, order: 1 }], 16_000.0, &mut o);
            for s in o.iter().step_by(2) {
                if f > 1 {
                    worst = worst.max((s - last).abs());
                }
                last = *s;
            }
        }
        // Une sinusoïde de 300 Hz d'amplitude 0,5 varie d'au plus ~0,02 par
        // échantillon ; un saut de retard brutal donnerait jusqu'à 1.
        assert!(worst < 0.05, "saut de {worst}");
        // Plus d'échos : extinction en fondu, puis plus rien n'est calculé.
        let mut o = vec![0.0f32; FRAME * 2];
        e.process(&[0.0; FRAME], Vec::new(), 16_000.0, &mut o);
        assert!(!e.active);
    }
}
