//! Chat vocal du client : boucle audio toutes les 20 ms.
//!
//! Micro (ou source de test) → nettoyage (écho, bruit, gain) → détection de
//! voix / touche → Opus → serveur.
//! Serveur → tampon de gigue par orateur → Opus → mixage → haut-parleur (ou
//! enregistrement WAV). Rien de lourd n'est fait dans la boucle de jeu.

use leonx_protocol::{ClientMsg, VoiceTarget};
use leonx_voice::{Engine, FRAME, SAMPLE_RATE};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc::UnboundedSender;

/// Durée maximale d'un fichier envoyé ou d'un enregistrement.
pub const MAX_SECS: u32 = 120;

/// Retard simulé entre le haut-parleur et le micro (`!micro-simule`).
const ROOM_DELAY_MS: usize = 80;

/// Son envoyé à la place du micro (outil de test).
enum Source {
    Tone { phase: f32, hz: f32, frames_left: u32 },
    Samples { samples: Vec<f32>, pos: usize },
    /// Voix synthétique (large bande, comme une vraie voix).
    Speech { voice: leonx_voice::Speech, frames_left: u32 },
    /// Micro simulé d'un joueur sans casque : sa voix (ou rien), du bruit de
    /// fond, et l'écho de ce qui sort de ses haut-parleurs. Passe par le
    /// nettoyage, comme un vrai micro.
    Simulated { voice: Option<leonx_voice::Speech>, frames_left: u32, noise: f32, echo: f32, rng: u32 },
}

impl Source {
    /// La trame suivante, et si elle doit être nettoyée (vrai micro).
    fn next_frame(&mut self, room: &mut VecDeque<f32>) -> Option<(Vec<f32>, bool)> {
        if let Source::Simulated { voice, frames_left, noise, echo, rng } = self {
            if *frames_left == 0 {
                return None;
            }
            *frames_left -= 1;
            let mut f = Vec::with_capacity(FRAME);
            for _ in 0..FRAME {
                *rng ^= *rng << 13;
                *rng ^= *rng >> 17;
                *rng ^= *rng << 5;
                let n = (*rng as f32 / u32::MAX as f32) * 2.0 - 1.0;
                let v = voice.as_mut().map_or(0.0, |v| v.next_sample().0);
                f.push(v + *noise * n + *echo * room.pop_front().unwrap_or(0.0));
            }
            return Some((f, true));
        }
        if let Source::Speech { voice, frames_left } = self {
            if *frames_left == 0 {
                return None;
            }
            *frames_left -= 1;
            return Some((voice.take(FRAME), false));
        }
        self.next_clean().map(|f| (f, false))
    }

    fn next_clean(&mut self) -> Option<Vec<f32>> {
        match self {
            Source::Speech { .. } | Source::Simulated { .. } => None,
            Source::Tone { phase, hz, frames_left } => {
                if *frames_left == 0 {
                    return None;
                }
                *frames_left -= 1;
                Some(leonx_voice::tone(phase, *hz, 0.3, FRAME))
            }
            Source::Samples { samples, pos } => {
                if *pos >= samples.len() {
                    return None;
                }
                let end = (*pos + FRAME).min(samples.len());
                let mut f = samples[*pos..end].to_vec();
                f.resize(FRAME, 0.0);
                *pos = end;
                Some(f)
            }
        }
    }
}

/// Graine des sources de test : chaque joueur a sa propre « voix ».
fn rand_seed() -> u32 {
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    t.subsec_nanos() ^ (std::process::id() << 7) | 1
}

struct Recorder {
    path: PathBuf,
    samples: Vec<f32>,
    frames_left: u32,
}

pub struct VoiceIo {
    pub engine: Engine,
    /// Canal de la parole en cours (proximité, radio, appel).
    pub target: VoiceTarget,
    pub devices: Option<leonx_voice::device::Devices>,
    source: Option<(Source, VoiceTarget)>,
    recorder: Option<Recorder>,
    /// Son joué, en attente de « revenir » dans le micro simulé.
    room: VecDeque<f32>,
    /// Pertes simulées à la réception, en % (outil de test).
    pub loss: u8,
    rng: u32,
}

impl Default for VoiceIo {
    fn default() -> Self {
        Self {
            engine: Engine::new(),
            target: VoiceTarget::Proximity,
            devices: None,
            source: None,
            recorder: None,
            room: VecDeque::new(),
            loss: 0,
            rng: 0x9e37_79b9,
        }
    }
}

impl VoiceIo {
    pub fn receive(&mut self, from: u32, seq: u32, target: VoiceTarget, gain: u8, data: Vec<u8>) {
        if self.loss > 0 {
            self.rng ^= self.rng << 13;
            self.rng ^= self.rng >> 17;
            self.rng ^= self.rng << 5;
            if (self.rng % 100) < self.loss as u32 {
                return;
            }
        }
        self.engine.receive(from, seq, target, gain, data);
    }

    /// Parle avec une sinusoïde pendant `secs` secondes.
    pub fn speak_tone(&mut self, secs: f32, hz: f32, target: VoiceTarget) {
        let frames = (secs.clamp(0.02, MAX_SECS as f32) * 50.0) as u32;
        self.source = Some((Source::Tone { phase: 0.0, hz, frames_left: frames }, target));
    }

    /// Parle avec une voix synthétique pendant `secs` secondes.
    pub fn speak_speech(&mut self, secs: f32, target: VoiceTarget) {
        let frames = (secs.clamp(0.02, MAX_SECS as f32) * 50.0) as u32;
        self.source = Some((Source::Speech { voice: leonx_voice::Speech::new(rand_seed()), frames_left: frames }, target));
    }

    /// Micro simulé pendant `secs` secondes : voix synthétique ou rien,
    /// bruit blanc (amplitude 0 à 1), écho du haut-parleur (gain 0 à 1,
    /// 80 ms de retard). Nettoyé comme un vrai micro.
    pub fn simulate_microphone(&mut self, secs: f32, voice: bool, noise: f32, echo: f32, target: VoiceTarget) {
        let frames = (secs.clamp(0.02, MAX_SECS as f32) * 50.0) as u32;
        self.room = std::iter::repeat_n(0.0, SAMPLE_RATE as usize * ROOM_DELAY_MS / 1000).collect();
        let voice = voice.then(|| leonx_voice::Speech::new(rand_seed()));
        let source = Source::Simulated { voice, frames_left: frames, noise, echo, rng: rand_seed() };
        self.source = Some((source, target));
    }

    /// Parle avec un fichier WAV.
    pub fn speak_wav(&mut self, path: &str, target: VoiceTarget) -> Result<f32, String> {
        let samples = leonx_voice::wav::read(std::path::Path::new(path), MAX_SECS)?;
        let secs = samples.len() as f32 / SAMPLE_RATE as f32;
        self.source = Some((Source::Samples { samples, pos: 0 }, target));
        Ok(secs)
    }

    /// Enregistre ce que le joueur entend pendant `secs` secondes.
    pub fn record(&mut self, path: &str, secs: f32) {
        let frames = (secs.clamp(0.02, MAX_SECS as f32) * 50.0) as u32;
        self.recorder = Some(Recorder { path: path.into(), samples: Vec::new(), frames_left: frames });
    }

    /// 20 ms : capture, envoi, mixage, lecture.
    fn frame(&mut self, out: &UnboundedSender<ClientMsg>) {
        let mut packets = Vec::new();
        let mut target = self.target;
        if let Some((src, t)) = &mut self.source {
            target = *t;
            match src.next_frame(&mut self.room) {
                Some((f, process)) => {
                    self.engine.forced = true;
                    packets = if process { self.engine.capture(&f) } else { self.engine.capture_clean(&f) };
                }
                None => {
                    self.engine.forced = false;
                    self.source = None;
                    println!("[voix] fin de la parole ({} trames envoyées au total)", self.engine.stats().frames_sent);
                }
            }
        }
        for (seq, data) in packets {
            let _ = out.send(ClientMsg::Voice { seq, target, data });
        }
        let mixed = self.engine.render();
        if let Some((Source::Simulated { .. }, _)) = &self.source {
            self.room.extend(mixed.chunks_exact(2).map(|lr| (lr[0] + lr[1]) / 2.0));
        }
        if let Some(d) = &self.devices {
            d.play(&mixed);
        }
        if let Some(r) = &mut self.recorder {
            r.samples.extend_from_slice(&mixed);
            r.frames_left -= 1;
            if r.frames_left == 0 {
                let r = self.recorder.take().expect("présent");
                let (left, right, freq) = leonx_voice::analyze_stereo(&r.samples);
                // Durée audible (au-dessus de -60 dBFS) : la traîne d'une pièce l'allonge.
                let audible = r.samples.chunks(FRAME * 2).filter(|c| leonx_voice::vad::rms(c) > 0.001).count() as f32 * 0.02;
                let db = |x: f32| 20.0 * x.max(1e-6).log10();
                let (dl, dr) = (db(left), db(right));
                match leonx_voice::wav::write(&r.path, &r.samples, 2) {
                    Ok(()) => println!(
                        "[voix] enregistrement écrit : {} ({:.1} s, gauche {dl:.1} dBFS, droite {dr:.1} dBFS, fréquence dominante {}, audible {audible:.2} s)",
                        r.path.display(),
                        r.samples.len() as f32 / 2.0 / SAMPLE_RATE as f32,
                        freq.map_or("aucune (silence)".into(), |f| format!("{f:.0} Hz"))
                    ),
                    Err(e) => println!("[voix] enregistrement impossible : {e}"),
                }
            }
        }
    }

    /// Son du micro arrivé depuis le dernier passage.
    fn microphone(&mut self, out: &UnboundedSender<ClientMsg>) {
        if self.source.is_some() {
            return;
        }
        let Some(d) = &self.devices else { return };
        if d.input.is_none() {
            return;
        }
        let captured = d.take_captured();
        // Retard approximatif haut-parleur → micro : file de sortie + une
        // trame côté micro. La suppression d'écho affine elle-même.
        let delay = d.queued_ms() as i32 + 20;
        self.engine.set_echo_delay(delay);
        let target = self.target;
        for (seq, data) in self.engine.capture(&captured) {
            let _ = out.send(ClientMsg::Voice { seq, target, data });
        }
    }
}

/// Boucle audio : cadencée par l'horloge (pas par le minuteur, imprécis
/// sous Windows) : on calcule combien de trames de 20 ms sont dues.
pub fn spawn(io: Arc<Mutex<VoiceIo>>, out: UnboundedSender<ClientMsg>) {
    tokio::spawn(async move {
        let start = Instant::now();
        let mut done: u64 = 0;
        let mut ticker = tokio::time::interval(Duration::from_millis(5));
        loop {
            ticker.tick().await;
            if out.is_closed() {
                break;
            }
            let due = start.elapsed().as_millis() as u64 / 20;
            if due <= done {
                continue;
            }
            // Client resté bloqué : on ne rattrape pas plus de 200 ms (sinon
            // une rafale de trames partirait d'un coup).
            if due - done > 10 {
                done = due - 10;
            }
            let mut io = io.lock().unwrap();
            io.microphone(&out);
            while done < due {
                io.frame(&out);
                done += 1;
            }
        }
    });
}
