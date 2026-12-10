//! Conversion de fréquence d'échantillonnage (interpolation linéaire, en
//! continu d'un bloc à l'autre). Les micros tournent souvent à 44,1 kHz,
//! Opus à 48 kHz. Suffisant pour la voix (bande utile sous 8 kHz).

pub struct Resampler {
    /// Pas : échantillons d'entrée par échantillon de sortie.
    step: f64,
    /// Position dans l'entrée, relative à `prev`.
    pos: f64,
    prev: f32,
}

impl Resampler {
    pub fn new(from: u32, to: u32) -> Self {
        Self { step: from.max(1) as f64 / to.max(1) as f64, pos: 0.0, prev: 0.0 }
    }

    pub fn is_identity(&self) -> bool {
        self.step == 1.0
    }

    /// Convertit un bloc d'entrée ; ajoute le résultat à `out`.
    pub fn process(&mut self, input: &[f32], out: &mut Vec<f32>) {
        if self.is_identity() {
            out.extend_from_slice(input);
            return;
        }
        // Échantillon i de l'entrée étendue : prev (i = 0) puis input.
        let at = |i: usize| if i == 0 { self.prev } else { input[i - 1] };
        let len = input.len();
        while self.pos + 1.0 <= len as f64 {
            let i = self.pos.floor() as usize;
            let frac = (self.pos - i as f64) as f32;
            out.push(at(i) * (1.0 - frac) + at(i + 1) * frac);
            self.pos += self.step;
        }
        if let Some(last) = input.last() {
            self.prev = *last;
        }
        self.pos -= len as f64;
    }
}

/// Mélange les canaux d'un bloc entrelacé en mono.
pub fn to_mono(input: &[f32], channels: usize, out: &mut Vec<f32>) {
    if channels <= 1 {
        out.extend_from_slice(input);
        return;
    }
    out.extend(input.chunks_exact(channels).map(|c| c.iter().sum::<f32>() / channels as f32));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_rate_and_continuity() {
        let mut r = Resampler::new(44_100, 48_000);
        let mut out = Vec::new();
        let input: Vec<f32> = (0..44_100).map(|i| (i as f32 * 0.001).sin()).collect();
        for chunk in input.chunks(441) {
            r.process(chunk, &mut out);
        }
        // Une seconde d'entrée donne une seconde de sortie (à un échantillon près).
        assert!((out.len() as i64 - 48_000).abs() <= 2, "{}", out.len());
        // Pas de saut entre les blocs : signal lent, écarts minuscules.
        assert!(out.windows(2).all(|w| (w[0] - w[1]).abs() < 0.01));
        let mut mono = Vec::new();
        to_mono(&[1.0, 0.0, 0.5, 0.5], 2, &mut mono);
        assert_eq!(mono, vec![0.5, 0.5]);
    }
}
