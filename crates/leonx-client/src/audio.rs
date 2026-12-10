//! Chat vocal du client : boucle audio toutes les 20 ms.
//!
//! Micro (ou source de test) → détection de voix / touche → Opus → serveur.
//! Serveur → tampon de gigue par orateur → Opus → mixage → haut-parleur (ou
//! enregistrement WAV). Rien de lourd n'est fait dans la boucle de jeu.

use leonx_protocol::{ClientMsg, VoiceTarget};
use leonx_voice::{Engine, FRAME, SAMPLE_RATE};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc::UnboundedSender;

/// Durée maximale d'un fichier envoyé ou d'un enregistrement.
pub const MAX_SECS: u32 = 120;

/// Son envoyé à la place du micro (outil de test).
enum Source {
    Tone { phase: f32, hz: f32, frames_left: u32 },
    Samples { samples: Vec<f32>, pos: usize },
}

impl Source {
    fn next_frame(&mut self) -> Option<Vec<f32>> {
        match self {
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
            match src.next_frame() {
                Some(f) => {
                    self.engine.forced = true;
                    packets = self.engine.capture(&f);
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
        if let Some(d) = &self.devices {
            d.play(&mixed);
        }
        if let Some(r) = &mut self.recorder {
            r.samples.extend_from_slice(&mixed);
            r.frames_left -= 1;
            if r.frames_left == 0 {
                let r = self.recorder.take().expect("présent");
                let (left, right, freq) = leonx_voice::analyze_stereo(&r.samples);
                let db = |x: f32| 20.0 * x.max(1e-6).log10();
                let (dl, dr) = (db(left), db(right));
                match leonx_voice::wav::write(&r.path, &r.samples, 2) {
                    Ok(()) => println!(
                        "[voix] enregistrement écrit : {} ({:.1} s, gauche {dl:.1} dBFS, droite {dr:.1} dBFS, fréquence dominante {})",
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
