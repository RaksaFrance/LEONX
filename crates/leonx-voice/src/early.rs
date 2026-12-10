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
//! (placée en stéréo comme la voix 3D). Six échos du premier ordre ; la
//! traîne de la réverbération prend la suite.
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

/// Un écho : retard (échantillons) et gains gauche / droite.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Tap {
    pub delay: usize,
    pub left: f32,
    pub right: f32,
}

impl Tap {
    pub fn delay_ms(&self) -> f32 {
        self.delay as f32 * 1000.0 / SAMPLE_RATE as f32
    }

    pub fn gain(&self) -> f32 {
        ((self.left * self.left + self.right * self.right) / 2.0).sqrt()
    }
}

/// Échos du premier ordre d'un orateur pour un auditeur, tous deux dans la
/// pièce `room` (boîte), de réflectivité `reflectivity`.
pub fn image_sources(room: &Wall, reflectivity: f32, listener: &Listener, speaker: [f32; 3]) -> Vec<Tap> {
    let (l, s) = (room.to_local(listener.pos), room.to_local(speaker));
    let dist = |a: [f32; 3], b: [f32; 3]| ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)).sqrt();
    let direct = dist(l, s).max(MIN_DIRECT);
    let r = reflectivity.clamp(0.0, 0.95);
    let mut taps = Vec::with_capacity(6);
    for axis in 0..3 {
        for side in [-1.0f32, 1.0] {
            let mut img = s;
            // Reflet à travers la face (axe, côté) : x' = 2·(±h) − x.
            img[axis] = 2.0 * side * room.half[axis] - s[axis];
            let d = dist(l, img);
            let delay = ((d - direct) / SPEED_OF_SOUND * SAMPLE_RATE as f32) as usize;
            if d <= direct || delay == 0 || delay >= MAX_DELAY {
                continue;
            }
            let gain = r * direct / d;
            let (pan, front) = direction(listener, room.from_local(img));
            let theta = FRAC_PI_4 * (1.0 + 0.8 * pan.clamp(-1.0, 1.0));
            // Écho venu de derrière : un peu plus faible (l'oreille est tournée).
            let back = if front < 0.0 { 1.0 + 0.25 * front } else { 1.0 };
            taps.push(Tap { delay, left: theta.cos() * SQRT_2 * gain * back, right: theta.sin() * SQRT_2 * gain * back });
        }
    }
    taps.sort_by_key(|t| t.delay);
    taps
}

/// Échos d'un orateur : ligne à retard et jeu d'échos courant.
#[derive(Debug, Clone)]
pub struct Early {
    buf: Vec<f32>,
    pos: usize,
    taps: Vec<Tap>,
    active: bool,
    /// Amortissement des aigus (parois) : état du passe-bas, gauche / droite.
    lp: [f32; 2],
}

impl Default for Early {
    fn default() -> Self {
        Self { buf: vec![0.0; MAX_DELAY + crate::FRAME], pos: 0, taps: Vec::new(), active: false, lp: [0.0; 2] }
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
            self.lp = [0.0; 2];
            self.active = true;
        }
        let n = self.buf.len();
        let start = self.pos;
        for (i, x) in frame.iter().enumerate() {
            self.buf[(start + i) % n] = if x.is_finite() { *x } else { 0.0 };
        }
        self.pos = (start + frame.len()) % n;
        let a = (-std::f32::consts::TAU * damping.clamp(500.0, 16_000.0) / SAMPLE_RATE as f32).exp();
        let len = frame.len().max(1) as f32;
        let read = |taps: &[Tap], i: usize| {
            taps.iter().fold((0.0, 0.0), |(l, r), t| {
                let v = self.buf[(start + i + n - t.delay) % n];
                (l + v * t.left, r + v * t.right)
            })
        };
        for i in 0..frame.len() {
            // Fondu de l'ancien jeu d'échos vers le nouveau.
            let w = (i as f32 + 0.5) / len;
            let (ol, or) = read(&self.taps, i);
            let (nl, nr) = read(&taps, i);
            let (l, r) = (ol * (1.0 - w) + nl * w, or * (1.0 - w) + nr * w);
            self.lp[0] = (1.0 - a) * l + a * self.lp[0];
            self.lp[1] = (1.0 - a) * r + a * self.lp[1];
            if let Some(o) = out.get_mut(2 * i..2 * i + 2) {
                o[0] += self.lp[0];
                o[1] += self.lp[1];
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
        let taps = image_sources(&room(0.0), 0.8, &l, [2.0, 0.0, 1.0]);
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
        let taps_r = image_sources(&room(40.0), 0.8, &lr, rot([2.0, 0.0, 1.0]));
        let d: Vec<usize> = taps.iter().map(|t| t.delay).collect();
        let dr: Vec<usize> = taps_r.iter().map(|t| t.delay).collect();
        assert_eq!(d, dr);
        // Pièce immense : les échos trop tardifs sont laissés à la traîne.
        let hall = Wall::new([0.0, 0.0, 1.0], [400.0, 400.0, 4.0], 0.0, Material::Glass).unwrap();
        assert_eq!(image_sources(&hall, 0.8, &l, [2.0, 0.0, 1.0]).len(), 2);
    }

    /// Une impulsion ressort aux bons retards, avec les bons gains.
    #[test]
    fn impulse_comes_back_at_each_tap() {
        let mut e = Early::default();
        let taps = vec![Tap { delay: 300, left: 0.5, right: 0.0 }, Tap { delay: 1500, left: 0.0, right: 0.25 }];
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
            e.process(&input, vec![Tap { delay, left: 0.5, right: 0.5 }], 16_000.0, &mut o);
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
