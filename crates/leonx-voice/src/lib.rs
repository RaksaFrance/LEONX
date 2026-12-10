//! Audio du chat vocal LEONX, côté client.
//!
//! - [`codec`] : Opus en Rust pur (voix, 24 kb/s, FEC), décodeur protégé
//!   contre les paquets forgés.
//! - [`jitter`] : tampon de gigue par orateur (ordre, pertes, latence bornée).
//! - [`vad`] : détection de voix (n'émettre que quand on parle).
//! - [`Engine`] : le tout assemblé, sans thread ni périphérique : micro →
//!   paquets, paquets → son mixé. Le client l'alimente toutes les 20 ms.
//! - `device` (fonctionnalité `device`) : micro et haut-parleurs (cpal).
//!
//! Le serveur ne décode jamais rien : il relaie des paquets, et choisit qui
//! les reçoit (voir `voice.rs` du serveur).

pub mod codec;
#[cfg(feature = "device")]
pub mod device;
pub mod jitter;
pub mod resample;
pub mod vad;
pub mod wav;

use codec::{Decoder, Encoder};
use jitter::{JitterBuffer, Pull};
use std::collections::BTreeMap;
use vad::Vad;

/// Fréquence d'échantillonnage interne (celle d'Opus).
pub const SAMPLE_RATE: u32 = 48_000;
/// Une trame : 20 ms à 48 kHz, mono.
pub const FRAME: usize = 960;
/// Taille maximale d'un paquet (celle qu'accepte le serveur).
pub const MAX_PACKET: usize = leonx_protocol::MAX_VOICE_FRAME;
/// Trames tamponnées avant de jouer un orateur (60 ms).
pub const JITTER_TARGET: usize = 3;
/// Au-delà (300 ms), les plus vieilles trames sont jetées.
pub const JITTER_MAX: usize = 15;
/// Échantillons du micro en attente au plus (une seconde) : si le client ne
/// suit pas, on jette plutôt que d'accumuler du retard.
const MAX_PENDING: usize = SAMPLE_RATE as usize;

/// Quand le micro émet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputMode {
    /// Jamais.
    Off,
    /// Seulement touche enfoncée (par défaut : rien ne part sans geste du joueur).
    PushToTalk,
    /// Dès que le joueur parle (détection de voix).
    Voice,
}

impl InputMode {
    pub fn name(self) -> &'static str {
        match self {
            InputMode::Off => "off",
            InputMode::PushToTalk => "ptt",
            InputMode::Voice => "vad",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "off" => Some(InputMode::Off),
            "ptt" => Some(InputMode::PushToTalk),
            "vad" | "voix" => Some(InputMode::Voice),
            _ => None,
        }
    }
}

struct Speaker {
    jitter: JitterBuffer,
    decoder: Decoder,
    /// Volume décidé par le serveur (distance), 0 à 255.
    gain: u8,
}

/// Compteurs (affichés par `!voix`, utiles pour régler le réseau).
#[derive(Debug, Default, Clone, Copy)]
pub struct Stats {
    pub frames_sent: u64,
    pub bytes_sent: u64,
    pub received: u64,
    pub played: u64,
    /// Trames perdues reconstruites par la FEC.
    pub recovered: u64,
    /// Trames perdues masquées.
    pub concealed: u64,
    pub late: u64,
    pub dropped: u64,
    /// Paquets refusés par le décodeur (forgés ou abîmés).
    pub invalid: u64,
}

pub struct Engine {
    encoder: Encoder,
    vad: Vad,
    pub mode: InputMode,
    /// Touche « parler » enfoncée (mode PushToTalk).
    pub ptt: bool,
    /// Émet quel que soit le mode (source de test : fichier, sinusoïde).
    pub forced: bool,
    pending: Vec<f32>,
    transmitting: bool,
    seq: u32,
    speakers: BTreeMap<u32, Speaker>,
    /// Volume choisi par le joueur pour chaque orateur, en % (0 : muet pour moi).
    volumes: BTreeMap<u32, u8>,
    sent: (u64, u64),
    /// Statistiques des orateurs partis.
    gone: Stats,
    frame: Vec<f32>,
}

impl Default for Engine {
    fn default() -> Self {
        Self::new()
    }
}

impl Engine {
    pub fn new() -> Self {
        Self {
            encoder: Encoder::new(codec::DEFAULT_BITRATE),
            vad: Vad::default(),
            mode: InputMode::PushToTalk,
            ptt: false,
            forced: false,
            pending: Vec::with_capacity(FRAME * 2),
            transmitting: false,
            seq: 0,
            speakers: BTreeMap::new(),
            volumes: BTreeMap::new(),
            sent: (0, 0),
            gone: Stats::default(),
            frame: vec![0.0; FRAME],
        }
    }

    /// Son du micro (mono, 48 kHz, de -1 à 1). Renvoie les paquets à
    /// envoyer : (numéro, données).
    pub fn capture(&mut self, samples: &[f32]) -> Vec<(u32, Vec<u8>)> {
        self.pending.extend(samples.iter().map(|s| if s.is_finite() { s.clamp(-1.0, 1.0) } else { 0.0 }));
        if self.pending.len() > MAX_PENDING {
            let excess = self.pending.len() - MAX_PENDING;
            self.pending.drain(..excess);
        }
        let mut out = Vec::new();
        while self.pending.len() >= FRAME {
            let frame: Vec<f32> = self.pending.drain(..FRAME).collect();
            let voice = self.vad.process(&frame);
            let on = self.forced
                || match self.mode {
                InputMode::Off => false,
                InputMode::PushToTalk => self.ptt,
                InputMode::Voice => voice,
            };
            if !on {
                self.transmitting = false;
                continue;
            }
            if !self.transmitting {
                // Nouvelle prise de parole : pas de reste de la précédente.
                self.encoder.reset();
                self.transmitting = true;
            }
            if let Some(packet) = self.encoder.encode(&frame) {
                self.seq = self.seq.wrapping_add(1);
                self.sent.0 += 1;
                self.sent.1 += packet.len() as u64;
                out.push((self.seq, packet));
            }
        }
        out
    }

    /// Paquet reçu du serveur.
    pub fn receive(&mut self, from: u32, seq: u32, gain: u8, data: Vec<u8>) {
        let s = self.speakers.entry(from).or_insert_with(|| Speaker {
            jitter: JitterBuffer::new(JITTER_TARGET, JITTER_MAX),
            decoder: Decoder::new(),
            gain,
        });
        s.gain = gain;
        s.jitter.push(seq, data);
    }

    /// Les 20 ms suivantes de son, tous les orateurs mélangés.
    pub fn render(&mut self) -> Vec<f32> {
        let mut mix = vec![0.0f32; FRAME];
        for (id, s) in &mut self.speakers {
            let ok = match s.jitter.pull() {
                Pull::Packet(p) => s.decoder.decode(&p, &mut self.frame),
                Pull::Recover(next) => s.decoder.recover(&next, &mut self.frame),
                Pull::Conceal => s.decoder.conceal(&mut self.frame),
                Pull::Silence => continue,
            };
            let volume = self.volumes.get(id).copied().unwrap_or(100) as f32 / 100.0;
            let k = s.gain as f32 / 255.0 * volume;
            if !ok || k == 0.0 {
                continue;
            }
            for (m, x) in mix.iter_mut().zip(&self.frame) {
                *m += x * k;
            }
        }
        for m in &mut mix {
            *m = soft_clip(*m);
        }
        mix
    }

    /// Le joueur est parti : on oublie son décodeur.
    pub fn forget(&mut self, id: u32) {
        if let Some(s) = self.speakers.remove(&id) {
            add(&mut self.gone, &s);
        }
        self.volumes.remove(&id);
    }

    /// Volume d'un orateur pour ce joueur seulement (0 à 200 %).
    pub fn set_volume(&mut self, id: u32, percent: u8) {
        self.volumes.insert(id, percent.min(200));
    }

    pub fn volume(&self, id: u32) -> u8 {
        self.volumes.get(&id).copied().unwrap_or(100)
    }

    /// Orateurs entendus en ce moment.
    pub fn talking(&self) -> Vec<u32> {
        self.speakers.iter().filter(|(_, s)| s.jitter.is_playing()).map(|(id, _)| *id).collect()
    }

    pub fn is_transmitting(&self) -> bool {
        self.transmitting
    }

    /// Niveau du micro (0 à 1), pour un vu-mètre.
    pub fn input_level(&self) -> f32 {
        self.vad.level
    }

    pub fn set_bitrate(&mut self, bitrate: i32) {
        self.encoder.set_bitrate(bitrate);
    }

    pub fn stats(&self) -> Stats {
        let mut st = self.gone;
        st.frames_sent = self.sent.0;
        st.bytes_sent = self.sent.1;
        for s in self.speakers.values() {
            add(&mut st, s);
        }
        st
    }
}

fn add(st: &mut Stats, s: &Speaker) {
    let j = s.jitter.stats;
    st.received += j.received;
    st.played += j.played;
    st.recovered += j.recovered;
    st.concealed += j.concealed;
    st.late += j.late;
    st.dropped += j.dropped;
    st.invalid += s.decoder.failures;
}

/// Écrêtage doux : transparent jusqu'à 0,8, puis compression vers 1 (deux
/// joueurs qui crient ensemble ne saturent pas).
pub fn soft_clip(x: f32) -> f32 {
    let a = x.abs();
    if a <= 0.8 {
        x
    } else {
        x.signum() * (0.8 + 0.2 * ((a - 0.8) / 0.2).tanh())
    }
}

/// Sinusoïde (outil de test : une « voix » synthétique).
pub fn tone(phase: &mut f32, hz: f32, amp: f32, n: usize) -> Vec<f32> {
    let step = std::f32::consts::TAU * hz / SAMPLE_RATE as f32;
    (0..n)
        .map(|_| {
            let s = phase.sin() * amp;
            *phase = (*phase + step) % std::f32::consts::TAU;
            s
        })
        .collect()
}

/// Analyse d'un enregistrement : niveau (RMS) et fréquence dominante
/// estimée par passages à zéro, sur les parties non silencieuses.
pub fn analyze(samples: &[f32]) -> (f32, Option<f32>) {
    let loud: Vec<&[f32]> = samples.chunks(FRAME).filter(|c| vad::rms(c) > 0.01).collect();
    let n: usize = loud.iter().map(|c| c.len()).sum();
    if n == 0 {
        return (vad::rms(samples), None);
    }
    let energy: f32 = loud.iter().flat_map(|c| c.iter()).map(|s| s * s).sum();
    let crossings: usize =
        loud.iter().map(|c| c.windows(2).filter(|w| (w[0] < 0.0) != (w[1] < 0.0)).count()).sum();
    let secs = n as f32 / SAMPLE_RATE as f32;
    ((energy / n as f32).sqrt(), Some(crossings as f32 / 2.0 / secs))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Deux moteurs reliés par un « réseau » qui perd et désordonne : le son
    /// arrive, à la bonne hauteur, et les pertes sont compensées.
    #[test]
    fn end_to_end_with_loss_and_reordering() {
        let mut alice = Engine::new();
        let mut bob = Engine::new();
        alice.mode = InputMode::Voice;
        let mut phase = 0.0;
        let mut heard = Vec::new();
        let mut held: Option<(u32, Vec<u8>)> = None;
        for i in 0..150 {
            // 2 s de voix puis 1 s de silence.
            let input = if i < 100 { tone(&mut phase, 440.0, 0.3, FRAME) } else { vec![0.0; FRAME] };
            for (seq, p) in alice.capture(&input) {
                match seq % 10 {
                    3 => continue, // perdu
                    5 => held = Some((seq, p)), // arrivera après le suivant
                    _ => {
                        bob.receive(1, seq, 255, p);
                        if let Some((s, q)) = held.take() {
                            bob.receive(1, s, 255, q);
                        }
                    }
                }
            }
            heard.extend(bob.render());
        }
        let st = bob.stats();
        assert!(st.recovered + st.concealed >= 9, "{st:?}");
        assert_eq!(st.late, 0, "le tampon a absorbé le désordre : {st:?}");
        let (rms, freq) = analyze(&heard);
        let freq = freq.expect("son reçu");
        assert!((freq - 440.0).abs() < 20.0, "fréquence {freq}");
        assert!(rms > 0.1, "rms {rms}");
        // La détection de voix a coupé l'émission pendant le silence.
        assert!(alice.stats().frames_sent < 125, "{:?}", alice.stats());
        assert!(bob.talking().is_empty());
    }

    #[test]
    fn push_to_talk_gain_and_volume() {
        let mut a = Engine::new();
        let mut phase = 0.0;
        // Mode par défaut : touche relâchée, rien ne part.
        assert!(a.capture(&tone(&mut phase, 300.0, 0.5, FRAME * 3)).is_empty());
        a.ptt = true;
        let packets = a.capture(&tone(&mut phase, 300.0, 0.5, FRAME * 20));
        assert_eq!(packets.len(), 20);
        // Même son reçu de deux joueurs : l'un loin (gain 64), l'autre coupé par moi.
        let mut b = Engine::new();
        b.set_volume(2, 0);
        for (seq, p) in &packets {
            b.receive(1, *seq, 64, p.clone());
            b.receive(2, *seq, 255, p.clone());
        }
        let out: Vec<f32> = (0..20).flat_map(|_| b.render()).collect();
        let (rms, _) = analyze(&out);
        // ~0,35 × 64/255 ≈ 0,09 ; le joueur 2 n'est pas entendu du tout.
        assert!(rms > 0.05 && rms < 0.13, "rms {rms}");
        assert_eq!(soft_clip(0.5), 0.5);
        assert!(soft_clip(5.0) <= 1.0);
    }
}
