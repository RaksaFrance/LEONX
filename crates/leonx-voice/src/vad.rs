//! Détection de voix : n'émettre que quand le joueur parle (le reste du
//! temps, rien ne part sur le réseau).
//!
//! Énergie de chaque trame comparée au bruit de fond, suivi en continu
//! (ventilateur, clavier) ; on continue d'émettre 300 ms après la dernière
//! trame de voix pour ne pas couper les fins de mots.

/// Trames émises après la dernière trame de voix (15 × 20 ms).
const HANGOVER: u32 = 15;
/// En dessous, c'est du silence quel que soit le bruit de fond (-50 dBFS).
const MIN_LEVEL: f32 = 0.003;
/// Au-dessus du bruit de fond (×4 ≈ +12 dB) : de la voix.
const RATIO: f32 = 4.0;

pub struct Vad {
    floor: f32,
    hang: u32,
    /// Niveau de la dernière trame (0 à 1), pour un vu-mètre.
    pub level: f32,
}

impl Default for Vad {
    fn default() -> Self {
        Self { floor: MIN_LEVEL, hang: 0, level: 0.0 }
    }
}

pub fn rms(frame: &[f32]) -> f32 {
    if frame.is_empty() {
        return 0.0;
    }
    (frame.iter().map(|s| s * s).sum::<f32>() / frame.len() as f32).sqrt()
}

impl Vad {
    /// Vrai si la trame doit être émise.
    pub fn process(&mut self, frame: &[f32]) -> bool {
        let level = rms(frame);
        self.level = level.min(1.0);
        let voice = level > MIN_LEVEL && level > self.floor * RATIO;
        // Le bruit de fond descend vite, monte lentement (la voix ne doit
        // pas devenir le « bruit de fond »).
        if level < self.floor {
            self.floor = (self.floor * 0.9 + level * 0.1).max(MIN_LEVEL / 4.0);
        } else if !voice {
            self.floor = self.floor * 0.995 + level * 0.005;
        } else {
            self.floor *= 1.0005;
        }
        if voice {
            self.hang = HANGOVER;
            true
        } else if self.hang > 0 {
            self.hang -= 1;
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{tone, FRAME};

    #[test]
    fn speaks_over_noise_and_hangs_over() {
        let mut vad = Vad::default();
        let mut x: u32 = 1;
        let mut noise = || {
            (0..FRAME)
                .map(|_| {
                    x = x.wrapping_mul(1_103_515_245).wrapping_add(12345);
                    ((x >> 16) as f32 / 32768.0 - 1.0) * 0.01
                })
                .collect::<Vec<f32>>()
        };
        // Bruit seul : jamais émis (après adaptation).
        let sent = (0..100).filter(|_| vad.process(&noise())).count();
        assert!(sent < 5, "bruit émis {sent} fois");
        // Voix : émise tout de suite.
        let mut phase = 0.0;
        assert!(vad.process(&tone(&mut phase, 200.0, 0.2, FRAME)));
        // Fin de mot : encore HANGOVER trames, puis plus rien.
        let tail = (0..HANGOVER + 5).filter(|_| vad.process(&noise())).count() as u32;
        assert_eq!(tail, HANGOVER);
    }
}
