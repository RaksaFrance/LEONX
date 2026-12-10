//! Effets du chat vocal : voix 3D (proximité), radio et téléphone.
//!
//! Tout est calculé par le client à partir de ce qu'il sait déjà (sa
//! position, son orientation, la position des autres joueurs) : rien de plus
//! ne passe par le réseau, et le serveur reste seul à décider qui entend qui.
//!
//! Convention d'orientation : celle de GTA. Cap 0 = nord (+Y), 90 = ouest
//! (-X), sens inverse des aiguilles d'une montre.

use crate::SAMPLE_RATE;
use std::f32::consts::{FRAC_PI_4, PI, SQRT_2};

// --- Filtres ------------------------------------------------------------------

/// Filtre du second ordre (formules RBJ), forme transposée.
#[derive(Clone, Copy, Debug)]
pub struct Biquad {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
    z1: f32,
    z2: f32,
}

impl Biquad {
    fn new(b: [f32; 3], a: [f32; 3]) -> Self {
        Self { b0: b[0] / a[0], b1: b[1] / a[0], b2: b[2] / a[0], a1: a[1] / a[0], a2: a[2] / a[0], z1: 0.0, z2: 0.0 }
    }

    fn params(fc: f32, q: f32) -> (f32, f32) {
        let w0 = 2.0 * PI * fc / SAMPLE_RATE as f32;
        (w0.cos(), w0.sin() / (2.0 * q))
    }

    pub fn lowpass(fc: f32, q: f32) -> Self {
        let (c, alpha) = Self::params(fc, q);
        Self::new([(1.0 - c) / 2.0, 1.0 - c, (1.0 - c) / 2.0], [1.0 + alpha, -2.0 * c, 1.0 - alpha])
    }

    pub fn highpass(fc: f32, q: f32) -> Self {
        let (c, alpha) = Self::params(fc, q);
        Self::new([(1.0 + c) / 2.0, -(1.0 + c), (1.0 + c) / 2.0], [1.0 + alpha, -2.0 * c, 1.0 - alpha])
    }

    /// Nouvelle fréquence de coupure (passe-bas), sans perdre l'état du
    /// filtre : pas de clic quand elle change en cours de route.
    pub fn retune_lowpass(&mut self, fc: f32, q: f32) {
        let (z1, z2) = (self.z1, self.z2);
        *self = Self::lowpass(fc, q);
        self.z1 = z1;
        self.z2 = z2;
    }

    #[inline]
    pub fn process(&mut self, x: f32) -> f32 {
        let y = self.b0 * x + self.z1;
        self.z1 = self.b1 * x - self.a1 * y + self.z2;
        self.z2 = self.b2 * x - self.a2 * y;
        // Pas de nombres dénormaux (très lents) dans les queues de filtre.
        if self.z1.abs() < 1e-20 {
            self.z1 = 0.0;
        }
        if self.z2.abs() < 1e-20 {
            self.z2 = 0.0;
        }
        y
    }
}

/// Passe-bas du premier ordre (fréquence modifiable à chaque trame).
#[derive(Clone, Copy, Debug, Default)]
struct OnePole {
    a: f32,
    y: f32,
}

impl OnePole {
    fn set(&mut self, fc: f32) {
        self.a = 1.0 - (-2.0 * PI * fc / SAMPLE_RATE as f32).exp();
    }

    #[inline]
    fn process(&mut self, x: f32) -> f32 {
        self.y += self.a * (x - self.y);
        if self.y.abs() < 1e-20 {
            self.y = 0.0;
        }
        self.y
    }
}

/// Filtre de bande (passe-haut puis passe-bas, 4e ordre chacun).
#[derive(Clone, Debug)]
struct Band {
    hp: [Biquad; 2],
    lp: [Biquad; 2],
}

impl Band {
    fn new(low: f32, high: f32) -> Self {
        // Butterworth 4e ordre : deux étages de Q 0,54 et 1,31.
        Self {
            hp: [Biquad::highpass(low, 0.541), Biquad::highpass(low, 1.307)],
            lp: [Biquad::lowpass(high, 0.541), Biquad::lowpass(high, 1.307)],
        }
    }

    #[inline]
    fn process(&mut self, x: f32) -> f32 {
        let mut y = x;
        for f in self.hp.iter_mut().chain(self.lp.iter_mut()) {
            y = f.process(y);
        }
        y
    }
}

// --- Voix 3D ------------------------------------------------------------------

/// Position et orientation de celui qui écoute.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Listener {
    pub pos: [f32; 3],
    /// Cap en degrés (convention GTA, voir le module).
    pub heading: f32,
}

/// Direction d'une source pour l'auditeur : (`pan` de -1 = à gauche à
/// 1 = à droite, `front` de -1 = derrière à 1 = devant).
pub fn direction(listener: &Listener, source: [f32; 3]) -> (f32, f32) {
    let (dx, dy) = (source[0] - listener.pos[0], source[1] - listener.pos[1]);
    let dist = (dx * dx + dy * dy).sqrt();
    if !dist.is_finite() || dist < 0.3 || !listener.heading.is_finite() {
        return (0.0, 1.0);
    }
    let h = listener.heading.to_radians();
    let (fwd, right) = ((-h.sin(), h.cos()), (h.cos(), h.sin()));
    ((dx * right.0 + dy * right.1) / dist, (dx * fwd.0 + dy * fwd.1) / dist)
}

/// Fréquence au-dessus de laquelle les filtres ne changent plus rien.
pub(crate) const OPEN: f32 = 16_000.0;
/// Oreille opposée à la source : la tête fait écran aux aigus.
const SHADOW: f32 = 2_500.0;
/// Source derrière : son plus sourd.
const BEHIND: f32 = 4_000.0;
/// Part de panoramique : jamais une oreille complètement muette (casque).
const PAN_WIDTH: f32 = 0.8;

/// Spatialisation d'un orateur : panoramique à puissance constante, écran de
/// la tête sur l'oreille opposée, son plus sourd derrière. Les gains passent
/// en douceur d'une trame à l'autre (sinon on entendrait des clics quand un
/// joueur tourne).
#[derive(Clone, Debug)]
pub struct Spatial {
    gains: Option<(f32, f32)>,
    left: OnePole,
    right: OnePole,
    back: OnePole,
}

impl Default for Spatial {
    fn default() -> Self {
        Self { gains: None, left: OnePole::default(), right: OnePole::default(), back: OnePole::default() }
    }
}

impl Spatial {
    /// Ajoute `mono` (une trame) à `out` (stéréo entrelacée), au volume `gain`.
    pub fn process(&mut self, mono: &[f32], pan: f32, front: f32, gain: f32, out: &mut [f32]) {
        let pan = pan.clamp(-1.0, 1.0);
        let theta = FRAC_PI_4 * (1.0 + PAN_WIDTH * pan);
        let target = (theta.cos() * SQRT_2 * gain, theta.sin() * SQRT_2 * gain);
        let start = self.gains.unwrap_or(target);
        self.gains = Some(target);
        // Fréquences de coupure (échelle logarithmique).
        let shadow = OPEN * (SHADOW / OPEN).powf(pan.abs());
        let (fl, fr) = if pan > 0.0 { (shadow, OPEN) } else { (OPEN, shadow) };
        self.left.set(fl);
        self.right.set(fr);
        self.back.set(if front < 0.0 { OPEN * (BEHIND / OPEN).powf(-front) } else { OPEN });
        let n = mono.len().max(1) as f32;
        for (i, x) in mono.iter().enumerate() {
            let t = i as f32 / n;
            let gl = start.0 + (target.0 - start.0) * t;
            let gr = start.1 + (target.1 - start.1) * t;
            let x = self.back.process(*x);
            out[2 * i] += self.left.process(x) * gl;
            out[2 * i + 1] += self.right.process(x) * gr;
        }
    }
}

/// Ajoute `mono` au centre (radio, téléphone, ou position inconnue).
pub fn center(mono: &[f32], gain: f32, out: &mut [f32]) {
    for (i, x) in mono.iter().enumerate() {
        out[2 * i] += x * gain;
        out[2 * i + 1] += x * gain;
    }
}

// --- Radio --------------------------------------------------------------------

/// « Clic » de début d'émission (30 ms).
const CLICK: usize = SAMPLE_RATE as usize * 30 / 1000;
/// Souffle de fin d'émission (« kshh », 150 ms).
const TAIL: usize = SAMPLE_RATE as usize * 150 / 1000;
/// Saturation légère du talkie-walkie.
const DRIVE: f32 = 2.5;

/// Effet radio : bande étroite (350 - 2800 Hz), saturation, souffle de fond,
/// clic au début et souffle à la fin de chaque émission.
#[derive(Clone, Debug)]
pub struct Radio {
    band: Band,
    rng: u32,
    click: usize,
    tail: usize,
    phase: f32,
}

impl Default for Radio {
    fn default() -> Self {
        Self { band: Band::new(350.0, 2_800.0), rng: 0x2545_f491, click: 0, tail: 0, phase: 0.0 }
    }
}

impl Radio {
    fn noise(&mut self) -> f32 {
        self.rng ^= self.rng << 13;
        self.rng ^= self.rng >> 17;
        self.rng ^= self.rng << 5;
        (self.rng as f32 / u32::MAX as f32) * 2.0 - 1.0
    }

    /// Début d'une émission.
    pub fn start(&mut self) {
        self.click = CLICK;
        self.tail = 0;
    }

    /// Fin d'une émission.
    pub fn stop(&mut self) {
        self.tail = TAIL;
    }

    /// Reste du son à jouer après la fin (souffle).
    pub fn has_tail(&self) -> bool {
        self.tail > 0
    }

    /// Applique l'effet à une trame (sur place).
    pub fn process(&mut self, frame: &mut [f32]) {
        let step = 2.0 * PI * 1_600.0 / SAMPLE_RATE as f32;
        for x in frame.iter_mut() {
            let mut s = *x + self.noise() * 0.015;
            if self.click > 0 {
                let env = self.click as f32 / CLICK as f32;
                s += self.phase.sin() * 0.25 * env;
                self.phase = (self.phase + step) % (2.0 * PI);
                self.click -= 1;
            }
            let y = self.band.process(s);
            // Saturation douce : gain 1,3 pour les sons faibles, plafond pour les forts.
            *x = (DRIVE * y).tanh() / DRIVE * 1.3;
        }
    }

    /// Souffle de fin d'émission ; faux quand il est terminé.
    pub fn render_tail(&mut self, frame: &mut [f32]) -> bool {
        if self.tail == 0 {
            return false;
        }
        for x in frame.iter_mut() {
            let env = self.tail as f32 / TAIL as f32;
            let s = if self.tail > 0 {
                self.tail -= 1;
                self.noise() * 0.35 * env
            } else {
                0.0
            };
            *x = self.band.process(s);
        }
        true
    }
}

// --- Téléphone ----------------------------------------------------------------

/// Effet téléphone : bande 300 - 3400 Hz (celle du réseau téléphonique),
/// sans saturation ni souffle.
#[derive(Clone, Debug)]
pub struct Phone {
    band: Band,
}

impl Default for Phone {
    fn default() -> Self {
        Self { band: Band::new(300.0, 3_400.0) }
    }
}

impl Phone {
    pub fn process(&mut self, frame: &mut [f32]) {
        for x in frame.iter_mut() {
            *x = self.band.process(*x) * 1.2;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{tone, vad::rms, FRAME};

    fn level(f: &mut dyn FnMut(&mut [f32]), hz: f32) -> f32 {
        let mut phase = 0.0;
        let mut last = 0.0;
        for _ in 0..20 {
            let mut frame = tone(&mut phase, hz, 0.3, FRAME);
            f(&mut frame);
            last = rms(&frame);
        }
        last
    }

    #[test]
    fn direction_follows_gta_heading() {
        // Face au nord, une source à l'est est à droite, une au nord devant.
        let north = Listener { pos: [0.0, 0.0, 0.0], heading: 0.0 };
        let (pan, front) = direction(&north, [5.0, 0.0, 0.0]);
        assert!(pan > 0.99 && front.abs() < 0.01, "{pan} {front}");
        let (pan, front) = direction(&north, [0.0, 5.0, 0.0]);
        assert!(pan.abs() < 0.01 && front > 0.99);
        // Face au sud (180) : l'est est à gauche, le nord derrière.
        let south = Listener { heading: 180.0, ..north };
        let (pan, _) = direction(&south, [5.0, 0.0, 0.0]);
        assert!(pan < -0.99);
        let (_, front) = direction(&south, [0.0, 5.0, 0.0]);
        assert!(front < -0.99);
        // Face à l'ouest (90) : le sud est à gauche.
        let west = Listener { heading: 90.0, ..north };
        assert!(direction(&west, [0.0, -5.0, 0.0]).0 < -0.99);
        // Même position : au centre.
        assert_eq!(direction(&north, [0.0, 0.0, 0.0]), (0.0, 1.0));
    }

    #[test]
    fn spatial_pans_and_muffles() {
        let mut phase = 0.0;
        let mono = tone(&mut phase, 440.0, 0.5, FRAME);
        let side = |pan: f32| {
            let mut s = Spatial::default();
            let mut out = vec![0.0; FRAME * 2];
            for _ in 0..3 {
                out.fill(0.0);
                s.process(&mono, pan, 1.0, 1.0, &mut out);
            }
            let l: Vec<f32> = out.iter().step_by(2).copied().collect();
            let r: Vec<f32> = out.iter().skip(1).step_by(2).copied().collect();
            (rms(&l), rms(&r))
        };
        let (l, r) = side(1.0);
        assert!(r > l * 4.0, "à droite : g {l} d {r}");
        let (l, r) = side(-1.0);
        assert!(l > r * 4.0);
        let (l, r) = side(0.0);
        assert!((l - r).abs() < 0.01 && (l - 0.35).abs() < 0.03, "centre {l} {r}");
        // Derrière : les aigus sont atténués, pas les graves.
        let behind = |hz: f32| {
            let mut s = Spatial::default();
            let mut ph = 0.0;
            let mut out = vec![0.0; FRAME * 2];
            for _ in 0..5 {
                out.fill(0.0);
                s.process(&tone(&mut ph, hz, 0.5, FRAME), 0.0, -1.0, 1.0, &mut out);
            }
            rms(&out)
        };
        assert!(behind(8_000.0) < behind(300.0) * 0.6);
    }

    #[test]
    fn radio_is_narrow_and_has_squelch() {
        let mut radio = Radio::default();
        let low = level(&mut |f| radio.process(f), 120.0);
        let mut radio = Radio::default();
        let mid = level(&mut |f| radio.process(f), 1_000.0);
        let mut radio = Radio::default();
        let high = level(&mut |f| radio.process(f), 7_000.0);
        assert!(mid > 0.2, "1 kHz passe : {mid}");
        assert!(low < mid * 0.15, "120 Hz coupé : {low} / {mid}");
        assert!(high < mid * 0.15, "7 kHz coupé : {high} / {mid}");
        // Souffle de fin : ~150 ms, puis plus rien.
        radio.stop();
        let mut frames = 0;
        let mut f = vec![0.0; FRAME];
        while radio.render_tail(&mut f) {
            assert!(rms(&f) > 0.0);
            frames += 1;
        }
        assert_eq!(frames, 8);
        // Téléphone : 1 kHz passe, 100 Hz non.
        let mut phone = Phone::default();
        let p_mid = level(&mut |f| phone.process(f), 1_000.0);
        let mut phone = Phone::default();
        let p_low = level(&mut |f| phone.process(f), 100.0);
        assert!(p_mid > 0.2 && p_low < p_mid * 0.15, "{p_low} {p_mid}");
    }
}
