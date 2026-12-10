//! Nettoyage du micro : suppression d'écho, de bruit, gain automatique.
//!
//! Repose sur `sonora`, portage en Rust pur du traitement audio de WebRTC
//! (celui des navigateurs) : AEC3 pour l'écho, suppresseur de bruit, AGC2
//! pour le gain, filtre passe-haut (souffle, ronflement du secteur).
//!
//! - L'écho : sans casque, ce qui sort des haut-parleurs repart dans le
//!   micro, et les autres s'entendent eux-mêmes avec un retard. On donne au
//!   traitement le son joué ([`Processor::render`]) ; il l'estime dans le
//!   micro et l'enlève, quel que soit le retard (jusqu'à 500 ms).
//! - Le bruit : ventilateur, clavier, rue. Atténué de 6 à 21 dB selon le
//!   niveau choisi.
//! - Le gain : un micro trop faible est remonté, un trop fort limité.
//!
//! Le traitement travaille par tranches de 10 ms ; une trame de 20 ms en
//! fait deux. S'il venait à paniquer, il est coupé (le son passe brut) et
//! l'échec est compté : la voix ne doit jamais faire tomber le jeu.

use crate::{FRAME, SAMPLE_RATE};
use sonora::config::{
    AdaptiveDigital, EchoCanceller, GainController2, HighPassFilter, NoiseSuppression,
    NoiseSuppressionLevel,
};
use sonora::{AudioProcessing, Config, StreamConfig};
use std::panic::{catch_unwind, AssertUnwindSafe};

/// Une tranche de traitement : 10 ms.
pub const CHUNK: usize = SAMPLE_RATE as usize / 100;

/// Niveau de suppression du bruit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoiseLevel {
    Off,
    /// ~6 dB.
    Low,
    /// ~12 dB (par défaut).
    Moderate,
    /// ~18 dB.
    High,
    /// ~21 dB.
    VeryHigh,
}

impl NoiseLevel {
    pub fn name(self) -> &'static str {
        match self {
            NoiseLevel::Off => "off",
            NoiseLevel::Low => "faible",
            NoiseLevel::Moderate => "moyen",
            NoiseLevel::High => "fort",
            NoiseLevel::VeryHigh => "max",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "off" | "non" | "0" => Some(NoiseLevel::Off),
            "faible" | "low" | "1" => Some(NoiseLevel::Low),
            "moyen" | "moderate" | "on" | "oui" | "2" => Some(NoiseLevel::Moderate),
            "fort" | "high" | "3" => Some(NoiseLevel::High),
            "max" | "very_high" | "4" => Some(NoiseLevel::VeryHigh),
            _ => None,
        }
    }

    /// 0 (coupé) à 4 (maximum), pour les scripts.
    pub fn index(self) -> u8 {
        self as u8
    }

    pub fn from_index(i: u8) -> Self {
        match i {
            0 => NoiseLevel::Off,
            1 => NoiseLevel::Low,
            2 => NoiseLevel::Moderate,
            3 => NoiseLevel::High,
            _ => NoiseLevel::VeryHigh,
        }
    }
}

/// Réglages du joueur.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Settings {
    /// Suppression d'écho (utile sans casque).
    pub echo: bool,
    pub noise: NoiseLevel,
    /// Gain automatique (micro trop faible ou trop fort).
    pub gain: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self { echo: true, noise: NoiseLevel::Moderate, gain: true }
    }
}

impl Settings {
    pub const OFF: Settings = Settings { echo: false, noise: NoiseLevel::Off, gain: false };

    pub fn any(&self) -> bool {
        self.echo || self.noise != NoiseLevel::Off || self.gain
    }

    fn config(&self) -> Config {
        Config {
            high_pass_filter: Some(HighPassFilter::default()),
            echo_canceller: self.echo.then(|| EchoCanceller { transparent_mode: sonora::config::TransparentModeType::Hmm, ..Default::default() }),
            noise_suppression: (self.noise != NoiseLevel::Off).then(|| NoiseSuppression {
                level: match self.noise {
                    NoiseLevel::Low => NoiseSuppressionLevel::Low,
                    NoiseLevel::High => NoiseSuppressionLevel::High,
                    NoiseLevel::VeryHigh => NoiseSuppressionLevel::VeryHigh,
                    _ => NoiseSuppressionLevel::Moderate,
                },
                ..Default::default()
            }),
            gain_controller2: self.gain.then(|| GainController2 {
                adaptive_digital: Some(AdaptiveDigital {
                    // Pas plus de +30 dB : au-delà, on remonte surtout le bruit.
                    max_gain_db: 30.0,
                    // Part de 0 dB (et non +15) : le gain ne monte que pendant la
                    // parole, sinon un joueur silencieux enverrait son bruit amplifié.
                    initial_gain_db: 0.0,
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        }
    }
}

/// Mesures de la suppression d'écho.
#[derive(Debug, Default, Clone, Copy)]
pub struct EchoStats {
    /// Atténuation de l'écho (ERLE), en dB.
    pub erle_db: Option<f64>,
    /// Retard estimé entre le haut-parleur et le micro, en ms.
    pub delay_ms: Option<i32>,
}

pub struct Processor {
    settings: Settings,
    /// None : tout est coupé, ou le traitement a paniqué.
    apm: Option<Box<AudioProcessing>>,
    delay_ms: i32,
    out: Vec<f32>,
    inp: Vec<f32>,
    /// Paniques du traitement (le son passe alors brut).
    pub failures: u64,
}

impl Default for Processor {
    fn default() -> Self {
        Self::new(Settings::default())
    }
}

impl Processor {
    pub fn new(settings: Settings) -> Self {
        let mut p = Self { settings, apm: None, delay_ms: 0, out: vec![0.0; CHUNK], inp: vec![0.0; CHUNK], failures: 0 };
        p.build();
        p
    }

    fn build(&mut self) {
        self.apm = None;
        if !self.settings.any() {
            return;
        }
        let stream = StreamConfig::new(SAMPLE_RATE, 1);
        let settings = self.settings;
        let built = catch_unwind(|| {
            AudioProcessing::builder()
                .config(settings.config())
                .capture_config(stream)
                .render_config(stream)
                .build()
        });
        match built {
            Ok(mut apm) => {
                let _ = apm.set_stream_delay_ms(self.delay_ms);
                self.apm = Some(Box::new(apm));
            }
            Err(_) => self.failures += 1,
        }
    }

    pub fn settings(&self) -> Settings {
        self.settings
    }

    /// Change les réglages (le traitement repart de zéro).
    pub fn set(&mut self, settings: Settings) {
        if settings != self.settings || (self.apm.is_none() && settings.any()) {
            self.settings = settings;
            self.build();
        }
    }

    pub fn is_active(&self) -> bool {
        self.apm.is_some()
    }

    /// Retard approximatif entre le son donné à [`Self::render`] et son retour
    /// dans le micro (file du haut-parleur + file du micro). L'AEC3 affine
    /// lui-même ; borné à 0..500 ms.
    pub fn set_delay(&mut self, ms: i32) {
        let ms = ms.clamp(0, 500);
        if ms != self.delay_ms {
            self.delay_ms = ms;
            if let Some(apm) = &mut self.apm {
                let _ = apm.set_stream_delay_ms(ms);
            }
        }
    }

    /// Nettoie une trame du micro, sur place (mono, 48 kHz).
    pub fn capture(&mut self, frame: &mut [f32]) {
        // Jamais de valeur absurde dans le traitement (NaN, hors de -1..1).
        for s in frame.iter_mut() {
            *s = sanitize(*s);
        }
        let Some(apm) = &mut self.apm else { return };
        let out = &mut self.out;
        let ok = catch_unwind(AssertUnwindSafe(|| {
            for chunk in frame.chunks_exact_mut(CHUNK) {
                if apm.process_capture_f32(&[chunk], &mut [out.as_mut_slice()]).is_ok() {
                    for (c, o) in chunk.iter_mut().zip(out.iter()) {
                        *c = sanitize(*o);
                    }
                }
            }
        }));
        if ok.is_err() {
            self.fail();
        }
    }

    /// Son joué aux haut-parleurs (mono, 48 kHz) : la référence de l'écho.
    pub fn render(&mut self, played: &[f32]) {
        if !self.settings.echo {
            return;
        }
        let Some(apm) = &mut self.apm else { return };
        let (out, inp) = (&mut self.out, &mut self.inp);
        let ok = catch_unwind(AssertUnwindSafe(|| {
            for chunk in played.chunks_exact(CHUNK) {
                for (i, s) in inp.iter_mut().zip(chunk) {
                    *i = sanitize(*s);
                }
                let _ = apm.process_render_f32(&[inp.as_slice()], &mut [out.as_mut_slice()]);
            }
        }));
        if ok.is_err() {
            self.fail();
        }
    }

    fn fail(&mut self) {
        self.failures += 1;
        self.apm = None;
    }

    pub fn echo_stats(&self) -> EchoStats {
        match &self.apm {
            Some(apm) if self.settings.echo => {
                let s = apm.statistics();
                EchoStats { erle_db: s.echo_return_loss_enhancement, delay_ms: s.delay_ms }
            }
            _ => EchoStats::default(),
        }
    }
}

fn sanitize(s: f32) -> f32 {
    if s.is_finite() { s.clamp(-1.0, 1.0) } else { 0.0 }
}

const _: () = assert!(FRAME % CHUNK == 0);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vad::rms;

    /// Bruit blanc reproductible.
    struct Noise(u32);
    impl Noise {
        fn next(&mut self) -> f32 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 17;
            self.0 ^= self.0 << 5;
            (self.0 as f32 / u32::MAX as f32) * 2.0 - 1.0
        }
    }

    /// Le micro ne capte que le haut-parleur : après convergence, l'écho
    /// envoyé est atténué de plus de 20 dB, quels que soient le volume et le
    /// retard (que le traitement trouve seul : aucun retard n'est indiqué).
    #[test]
    fn echo_is_removed() {
        for (level, delay_ms) in [(0.3, 20), (0.3, 150), (0.6, 80), (1.0, 50), (1.0, 120), (2.0, 80)] {
            let mut p = Processor::new(Settings { echo: true, noise: NoiseLevel::Off, gain: false });
            let mut voice = crate::Speech::new(delay_ms as u32 * 7 + 1);
            let mut played = vec![0.0f32; SAMPLE_RATE as usize * delay_ms / 1000];
            let (mut before, mut after) = (Vec::new(), Vec::new());
            for f in 0..300 {
                let far: Vec<f32> = voice.take(FRAME).into_iter().map(|s| s * level).collect();
                let mut mic: Vec<f32> = played.drain(..FRAME).map(|s| s * 0.5).collect();
                let raw = mic.clone();
                p.capture(&mut mic);
                p.render(&far);
                played.extend_from_slice(&far);
                if f >= 200 {
                    before.extend(raw);
                    after.extend(mic);
                }
            }
            let gain_db = 20.0 * (rms(&after).max(1e-9) / rms(&before)).log10();
            assert!(gain_db < -20.0, "volume {level}, retard {delay_ms} ms : écho atténué de {:.1} dB seulement", -gain_db);
            assert_eq!(p.failures, 0);
        }
        // Coupé : rien ne change.
        let mut p = Processor::default();
        p.set(Settings::OFF);
        let mut x = vec![0.1f32; FRAME];
        p.capture(&mut x);
        assert!(x.iter().all(|&s| s == 0.1));
        assert!(!p.is_active());
    }

    /// Voix + bruit de fond, niveau moyen : le bruit (mesuré dans les
    /// silences) baisse nettement, la voix bien moins (son souffle, proche
    /// d'un bruit, est un peu atténué aussi).
    #[test]
    fn noise_is_suppressed_speech_kept() {
        let run = |level: NoiseLevel| {
            let mut p = Processor::new(Settings { echo: false, noise: level, gain: false });
            let mut n = Noise(12345);
            let mut speech = crate::Speech::new(99);
            let (mut gap, mut voice) = (Vec::new(), Vec::new());
            for f in 0..300 {
                let frame: Vec<(f32, f32)> = (0..FRAME).map(|_| speech.next_sample()).collect();
                let mut mic: Vec<f32> = frame.iter().map(|(s, _)| s + 0.03 * n.next()).collect();
                p.capture(&mut mic);
                if f >= 100 {
                    for (m, (_, env)) in mic.iter().zip(&frame) {
                        if *env == 0.0 {
                            gap.push(*m)
                        } else if *env > 0.6 {
                            voice.push(*m)
                        }
                    }
                }
            }
            (rms(&gap), rms(&voice))
        };
        let (noise_off, voice_off) = run(NoiseLevel::Off);
        let (noise_on, voice_on) = run(NoiseLevel::Moderate);
        let db = |a: f32, b: f32| 20.0 * (a.max(1e-9) / b).log10();
        let noise_cut = db(noise_on, noise_off);
        let voice_cut = db(voice_on, voice_off);
        assert!(noise_cut < -10.0, "bruit : {noise_cut:.1} dB");
        assert!(voice_cut > -6.0, "voix : {voice_cut:.1} dB");
        assert!(voice_cut - noise_cut > 8.0, "bruit {noise_cut:.1} dB, voix {voice_cut:.1} dB");
    }

    /// Un micro trop faible est remonté par le gain automatique.
    #[test]
    fn quiet_microphone_is_raised() {
        let mut speech = crate::Speech::new(5);
        let mut p = Processor::new(Settings { echo: false, noise: NoiseLevel::Off, gain: true });
        let (mut raw, mut out) = (Vec::new(), Vec::new());
        for f in 0..400 {
            let mut mic: Vec<f32> = speech.take(FRAME).into_iter().map(|s| s * 0.05).collect();
            let r = mic.clone();
            p.capture(&mut mic);
            if f >= 300 {
                raw.extend(r);
                out.extend(mic);
            }
        }
        let db = 20.0 * (rms(&out) / rms(&raw)).log10();
        assert!(db > 6.0, "gain {db:.1} dB");
    }

    #[test]
    fn hostile_input_is_harmless() {
        let mut p = Processor::default();
        let mut n = Noise(7);
        for _ in 0..50 {
            let mut x: Vec<f32> = (0..FRAME).map(|_| n.next() * 1e6).collect();
            x[3] = f32::NAN;
            x[9] = f32::INFINITY;
            p.render(&x);
            p.capture(&mut x);
            assert!(x.iter().all(|s| s.is_finite() && s.abs() <= 1.0));
        }
        // Trame de taille bizarre : ignorée sans erreur.
        p.capture(&mut [0.0; 17]);
        p.set_delay(-5);
        p.set_delay(100_000);
        assert_eq!(p.failures, 0);
    }
}
