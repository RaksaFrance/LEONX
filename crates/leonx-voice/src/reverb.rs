//! Réverbération des pièces.
//!
//! Une voix dans un garage, une salle de bain ou un tunnel ne sonne pas
//! comme dehors : le son rebondit sur les parois et traîne. Les resources
//! décrivent les pièces (boîtes, comme les murs) avec leur acoustique, et le
//! client ajoute la traîne qui va avec.
//!
//! L'algorithme est un réseau de 8 lignes à retard bouclées (FDN, matrice de
//! Householder). Le temps de réverbération (RT60 : temps pour perdre 60 dB)
//! fixe le gain de chaque ligne ; un passe-bas dans la boucle fait mourir les
//! aigus plus vite (parois molles, meubles) ; la sortie est stéréo et
//! décorrélée (un son diffus, qui vient de partout). Coût fixe et faible :
//! quelques opérations par échantillon et par pièce active.

use crate::SAMPLE_RATE;

/// Acoustique d'une pièce.
#[derive(Debug, Clone, PartialEq)]
pub struct Acoustics {
    /// Nom (préréglage, ou « sur mesure »).
    pub name: String,
    /// Temps de réverbération, en secondes (0,1 à 8).
    pub rt60: f32,
    /// Niveau de la réverbération, en dB (-40 à 0).
    pub wet_db: f32,
    /// Au-dessus, les aigus s'éteignent plus vite, en Hz (500 à 16 000).
    pub damping: f32,
    /// Retard avant la réverbération, en ms (0 à 100) : grand dans les
    /// grandes salles.
    pub predelay_ms: f32,
    /// Taille relative de la pièce (0,5 à 2) : espacement des échos.
    pub size: f32,
    /// Part du son renvoyée par les parois (0 à 0,95) : premières
    /// réflexions. Carrelage : beaucoup ; pièce meublée : peu.
    pub reflectivity: f32,
}

/// Préréglages : (nom, RT60, niveau, amortissement, pré-retard, taille).
pub const PRESETS: &[(&str, f32, f32, f32, f32, f32)] = &[
    ("piece", 0.4, -14.0, 6_000.0, 4.0, 0.6),
    ("salle_de_bain", 0.9, -9.0, 9_000.0, 3.0, 0.5),
    ("couloir", 0.8, -12.0, 5_000.0, 8.0, 0.8),
    ("garage", 1.6, -10.0, 4_000.0, 15.0, 1.2),
    ("entrepot", 2.8, -9.0, 3_500.0, 30.0, 1.8),
    ("tunnel", 2.2, -8.0, 3_000.0, 20.0, 1.5),
    ("eglise", 3.5, -8.0, 5_000.0, 40.0, 2.0),
    ("cage_escalier", 2.0, -8.0, 4_500.0, 10.0, 1.4),
];

/// Réflectivité des parois de chaque préréglage.
const REFLECTIVITY: &[(&str, f32)] = &[
    ("piece", 0.45),
    ("salle_de_bain", 0.85),
    ("couloir", 0.65),
    ("garage", 0.75),
    ("entrepot", 0.7),
    ("tunnel", 0.8),
    ("eglise", 0.75),
    ("cage_escalier", 0.8),
];

impl Acoustics {
    /// Réflectivité des parois (0 à 0,95).
    pub fn with_reflectivity(mut self, r: f32) -> Result<Self, String> {
        if !r.is_finite() || !(0.0..=0.95).contains(&r) {
            return Err("réflectivité invalide (0 à 0,95)".into());
        }
        self.reflectivity = r;
        Ok(self)
    }

    /// `piece`, `salle_de_bain`, `couloir`, `garage`, `entrepot`, `tunnel`,
    /// `eglise`, `cage_escalier` (ou en anglais : room, bathroom, hallway,
    /// garage, warehouse, tunnel, church, stairwell).
    pub fn preset(name: &str) -> Option<Self> {
        let key = match name {
            "pièce" | "room" => "piece",
            "bathroom" | "sdb" => "salle_de_bain",
            "hallway" | "corridor" => "couloir",
            "parking" => "garage",
            "entrepôt" | "warehouse" | "hangar" => "entrepot",
            "église" | "church" | "hall" => "eglise",
            "stairwell" | "escalier" => "cage_escalier",
            n => n,
        };
        PRESETS.iter().find(|p| p.0 == key).map(|&(n, rt60, wet_db, damping, predelay_ms, size)| Acoustics {
            name: n.to_string(),
            rt60,
            wet_db,
            damping,
            predelay_ms,
            size,
            reflectivity: REFLECTIVITY.iter().find(|r| r.0 == n).map_or(0.6, |r| r.1),
        })
    }

    pub fn custom(rt60: f32, wet_db: f32, damping: f32, predelay_ms: f32, size: f32) -> Result<Self, String> {
        let ok = |v: f32, lo: f32, hi: f32| v.is_finite() && (lo..=hi).contains(&v);
        if !(ok(rt60, 0.1, 8.0) && ok(wet_db, -40.0, 0.0) && ok(damping, 500.0, 16_000.0) && ok(predelay_ms, 0.0, 100.0) && ok(size, 0.5, 2.0)) {
            return Err("acoustique invalide : rt60 0,1 à 8 s, wet -40 à 0 dB, damping 500 à 16000 Hz, predelay 0 à 100 ms, size 0,5 à 2".into());
        }
        Ok(Acoustics { name: "sur mesure".into(), rt60, wet_db, damping, predelay_ms, size, reflectivity: 0.6 })
    }
}

const LINES: usize = 8;
/// Longueurs de base des lignes (nombres premiers, ~21 à 62 ms) : des
/// longueurs sans diviseur commun évitent les résonances métalliques.
const BASE: [usize; LINES] = [1031, 1327, 1523, 1871, 2053, 2311, 2687, 2999];
/// Signes d'injection et de sortie (décorrélation gauche / droite).
const SIGN_IN: [f32; LINES] = [1.0, -1.0, 1.0, 1.0, -1.0, 1.0, -1.0, -1.0];

pub struct Reverb {
    lines: Vec<Vec<f32>>,
    pos: [usize; LINES],
    gain: [f32; LINES],
    lp: [f32; LINES],
    damp: f32,
    pre: Vec<f32>,
    pre_pos: usize,
    wet: f32,
    /// Énergie récente de la sortie (pour savoir si la traîne est finie).
    energy: f32,
}

impl Reverb {
    pub fn new(a: &Acoustics) -> Self {
        let rate = SAMPLE_RATE as f32;
        let size = a.size.clamp(0.5, 2.0);
        let rt60 = a.rt60.clamp(0.1, 8.0);
        let lens: Vec<usize> = BASE.iter().map(|b| ((*b as f32 * size) as usize).max(64)).collect();
        let mut gain = [0.0; LINES];
        for (g, len) in gain.iter_mut().zip(&lens) {
            // Après RT60 secondes, -60 dB : chaque passage perd sa part.
            *g = 10f32.powf(-3.0 * *len as f32 / (rt60 * rate));
        }
        let pre_len = ((a.predelay_ms.clamp(0.0, 100.0) / 1000.0 * rate) as usize).max(1);
        Self {
            lines: lens.iter().map(|l| vec![0.0; *l]).collect(),
            pos: [0; LINES],
            gain,
            lp: [0.0; LINES],
            damp: (-std::f32::consts::TAU * a.damping.clamp(500.0, 16_000.0) / rate).exp(),
            pre: vec![0.0; pre_len],
            pre_pos: 0,
            wet: 10f32.powf(a.wet_db.clamp(-40.0, 0.0) / 20.0),
            energy: 0.0,
        }
    }

    /// Ajoute à `out` (stéréo entrelacée) la réverbération de `input` (mono).
    pub fn process(&mut self, input: &[f32], out: &mut [f32]) {
        let k_out = self.wet * 0.5;
        let mut energy = 0.0;
        for (i, x) in input.iter().enumerate() {
            let x = if x.is_finite() { *x } else { 0.0 };
            let delayed = std::mem::replace(&mut self.pre[self.pre_pos], x);
            self.pre_pos = (self.pre_pos + 1) % self.pre.len();
            let mut s = [0.0f32; LINES];
            for (j, sj) in s.iter_mut().enumerate() {
                *sj = self.lines[j][self.pos[j]];
            }
            // Amortissement (aigus) et décroissance, puis mélange (Householder).
            let mut v = [0.0f32; LINES];
            let mut sum = 0.0;
            for j in 0..LINES {
                self.lp[j] = (1.0 - self.damp) * s[j] * self.gain[j] + self.damp * self.lp[j];
                if self.lp[j].abs() < 1e-20 {
                    self.lp[j] = 0.0;
                }
                v[j] = self.lp[j];
                sum += v[j];
            }
            let mix = sum * (2.0 / LINES as f32);
            for j in 0..LINES {
                let len = self.lines[j].len();
                self.lines[j][self.pos[j]] = v[j] - mix + delayed * SIGN_IN[j] * 0.35;
                self.pos[j] = (self.pos[j] + 1) % len;
            }
            let l = (s[0] - s[2] + s[4] - s[6]) * k_out;
            let r = (s[1] - s[3] + s[5] - s[7]) * k_out;
            if let Some(o) = out.get_mut(2 * i..2 * i + 2) {
                o[0] += l;
                o[1] += r;
            }
            energy += l * l + r * r;
        }
        self.energy = energy / input.len().max(1) as f32;
    }

    /// La traîne est éteinte (sous -90 dB).
    pub fn is_silent(&self) -> bool {
        self.energy < 1e-9
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::FRAME;

    /// Réponse à une impulsion (énergie gauche + droite par échantillon).
    fn impulse_response(a: &Acoustics, secs: f32) -> (Vec<f32>, Vec<f32>) {
        let mut r = Reverb::new(a);
        let n = (secs * SAMPLE_RATE as f32) as usize / FRAME;
        let (mut l, mut rr) = (Vec::new(), Vec::new());
        for f in 0..n {
            let mut input = vec![0.0f32; FRAME];
            if f == 0 {
                input[0] = 1.0;
            }
            let mut out = vec![0.0f32; FRAME * 2];
            r.process(&input, &mut out);
            l.extend(out.iter().step_by(2));
            rr.extend(out.iter().skip(1).step_by(2));
        }
        (l, rr)
    }

    /// RT60 mesuré par intégration de Schroeder, de -5 à -25 dB (×3), sous
    /// 1 kHz (comme on mesure une salle : aux fréquences moyennes ; les aigus,
    /// amortis, s'éteignent plus vite).
    fn measured_rt60(l: &[f32], r: &[f32]) -> f32 {
        let (mut fl, mut fr) = (crate::fx::Biquad::lowpass(1000.0, 0.707), crate::fx::Biquad::lowpass(1000.0, 0.707));
        let e: Vec<f64> = l
            .iter()
            .zip(r)
            .map(|(a, b)| {
                let (a, b) = (fl.process(*a), fr.process(*b));
                (a * a + b * b) as f64
            })
            .collect();
        let mut edc = vec![0.0f64; e.len()];
        let mut acc = 0.0;
        for i in (0..e.len()).rev() {
            acc += e[i];
            edc[i] = acc;
        }
        let db = |i: usize| 10.0 * (edc[i] / edc[0]).log10();
        let t5 = (0..e.len()).find(|&i| db(i) <= -5.0).unwrap();
        let t25 = (0..e.len()).find(|&i| db(i) <= -25.0).unwrap();
        (t25 - t5) as f32 / SAMPLE_RATE as f32 * 3.0
    }

    #[test]
    fn decay_matches_presets() {
        for name in ["piece", "garage", "eglise"] {
            let a = Acoustics::preset(name).unwrap();
            let (l, r) = impulse_response(&a, a.rt60 * 1.5 + 0.5);
            let rt = measured_rt60(&l, &r);
            assert!((rt - a.rt60).abs() < a.rt60 * 0.15, "{name} : RT60 {rt:.2} s, attendu {:.2}", a.rt60);
            // Son diffus : gauche et droite peu corrélées.
            let dot: f32 = l.iter().zip(&r).map(|(a, b)| a * b).sum();
            let n = (l.iter().map(|a| a * a).sum::<f32>() * r.iter().map(|b| b * b).sum::<f32>()).sqrt();
            assert!((dot / n).abs() < 0.5, "{name} : corrélation {}", dot / n);
        }
    }

    /// Bruit fort pendant longtemps : jamais d'emballement ; puis la traîne
    /// s'éteint.
    #[test]
    fn stable_and_dies_out() {
        let a = Acoustics::preset("eglise").unwrap();
        let mut r = Reverb::new(&a);
        let mut seed = 1u32;
        let mut peak = 0.0f32;
        for _ in 0..500 {
            let input: Vec<f32> = (0..FRAME)
                .map(|_| {
                    seed ^= seed << 13;
                    seed ^= seed >> 17;
                    seed ^= seed << 5;
                    seed as f32 / u32::MAX as f32 * 2.0 - 1.0
                })
                .collect();
            let mut out = vec![0.0; FRAME * 2];
            r.process(&input, &mut out);
            peak = out.iter().fold(peak, |p, v| p.max(v.abs()));
        }
        assert!(peak.is_finite() && peak < 4.0, "crête {peak}");
        let mut frames = 0;
        while !r.is_silent() {
            let mut out = vec![0.0; FRAME * 2];
            r.process(&[0.0; FRAME], &mut out);
            frames += 1;
            assert!(frames < 50 * 15, "traîne sans fin");
        }
        // Une église (3,5 s) met plusieurs secondes à s'éteindre.
        assert!(frames > 50 * 2, "{frames} trames");
        assert!(Acoustics::custom(20.0, 0.0, 1000.0, 0.0, 1.0).is_err());
        assert!(Acoustics::preset("inconnu").is_none());
        assert_eq!(Acoustics::preset("church").unwrap().name, "eglise");
    }
}
