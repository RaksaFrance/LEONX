//! Audio du chat vocal LEONX, côté client.
//!
//! - [`codec`] : Opus en Rust pur (voix, 24 kb/s, FEC), décodeur protégé
//!   contre les paquets forgés.
//! - [`jitter`] : tampon de gigue par orateur (ordre, pertes, latence bornée).
//! - [`vad`] : détection de voix (n'émettre que quand on parle).
//! - [`fx`] : voix 3D (proximité), effets radio et téléphone.
//! - [`Engine`] : le tout assemblé, sans thread ni périphérique : micro →
//!   paquets, paquets → son mixé. Le client l'alimente toutes les 20 ms.
//! - `device` (fonctionnalité `device`) : micro et haut-parleurs (cpal).
//!
//! Le serveur ne décode jamais rien : il relaie des paquets, et choisit qui
//! les reçoit (voir `voice.rs` du serveur).

pub mod codec;
#[cfg(feature = "device")]
pub mod device;
pub mod fx;
pub mod jitter;
pub mod resample;
pub mod vad;
pub mod wav;

use codec::{Decoder, Encoder};
pub use fx::Listener;
use leonx_protocol::VoiceTarget;
use jitter::{JitterBuffer, Pull};
use std::collections::BTreeMap;
use vad::Vad;

/// Fréquence d'échantillonnage interne (celle d'Opus).
pub const SAMPLE_RATE: u32 = 48_000;
/// Une trame : 20 ms à 48 kHz, mono (la sortie est stéréo : `2 * FRAME`).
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
    /// Trames et canal de chacune (proximité, radio, appel).
    jitter: JitterBuffer<(Vec<u8>, VoiceTarget)>,
    decoder: Decoder,
    /// Volume décidé par le serveur (distance), 0 à 255.
    gain: u8,
    /// Canal de la dernière trame jouée ; None : n'est pas en train de parler.
    playing: Option<VoiceTarget>,
    spatial: fx::Spatial,
    radio: fx::Radio,
    phone: fx::Phone,
}

/// Effets activés (réglage du joueur).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Effects {
    /// Voix de proximité placée dans l'espace (sinon : au centre).
    pub spatial: bool,
    /// Effets radio et téléphone (sinon : voix telle quelle).
    pub radio: bool,
}

impl Default for Effects {
    fn default() -> Self {
        Self { spatial: true, radio: true }
    }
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
    /// Position et orientation du joueur local (voix 3D).
    pub listener: Option<Listener>,
    /// Dernière position connue de chaque joueur.
    positions: BTreeMap<u32, [f32; 3]>,
    pub effects: Effects,
    /// Volume de la radio et du téléphone, en % (0 à 200).
    pub radio_volume: u8,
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
            listener: None,
            positions: BTreeMap::new(),
            effects: Effects::default(),
            radio_volume: 100,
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
    pub fn receive(&mut self, from: u32, seq: u32, target: VoiceTarget, gain: u8, data: Vec<u8>) {
        let s = self.speakers.entry(from).or_insert_with(|| Speaker {
            jitter: JitterBuffer::new(JITTER_TARGET, JITTER_MAX),
            decoder: Decoder::new(),
            gain,
            playing: None,
            spatial: fx::Spatial::default(),
            radio: fx::Radio::default(),
            phone: fx::Phone::default(),
        });
        s.gain = gain;
        s.jitter.push(seq, (data, target));
    }

    /// Position d'un joueur (pour la voix 3D). Positions invalides ignorées.
    pub fn set_position(&mut self, id: u32, pos: [f32; 3]) {
        if pos.iter().all(|c| c.is_finite()) {
            self.positions.insert(id, pos);
        }
    }

    /// Les 20 ms suivantes de son, tous les orateurs mélangés, en stéréo
    /// entrelacée (gauche, droite, gauche…).
    pub fn render(&mut self) -> Vec<f32> {
        let mut mix = vec![0.0f32; FRAME * 2];
        let fx = self.effects;
        let radio_k = self.radio_volume as f32 / 100.0;
        for (id, s) in &mut self.speakers {
            let volume = self.volumes.get(id).copied().unwrap_or(100) as f32 / 100.0;
            let (ok, target) = match s.jitter.pull() {
                Pull::Packet((p, t)) => (s.decoder.decode(&p, &mut self.frame), Some(t)),
                Pull::Recover((next, t)) => (s.decoder.recover(&next, &mut self.frame), Some(t)),
                Pull::Conceal => (s.decoder.conceal(&mut self.frame), s.playing),
                Pull::Silence => (false, None),
            };
            // Début et fin d'émission radio : clic, puis souffle.
            if s.playing != target {
                if s.playing == Some(VoiceTarget::Radio) && fx.radio {
                    s.radio.stop();
                }
                if target == Some(VoiceTarget::Radio) && fx.radio {
                    s.radio.start();
                }
                s.playing = target;
            }
            let Some(target) = target else {
                if s.radio.render_tail(&mut self.frame) {
                    fx::center(&self.frame, radio_k * volume, &mut mix);
                }
                continue;
            };
            let k = s.gain as f32 / 255.0 * volume;
            if !ok || k == 0.0 {
                continue;
            }
            match target {
                VoiceTarget::Radio if fx.radio => {
                    s.radio.process(&mut self.frame);
                    fx::center(&self.frame, k * radio_k, &mut mix);
                }
                VoiceTarget::Call if fx.radio => {
                    s.phone.process(&mut self.frame);
                    fx::center(&self.frame, k * radio_k, &mut mix);
                }
                VoiceTarget::Radio | VoiceTarget::Call => fx::center(&self.frame, k * radio_k, &mut mix),
                VoiceTarget::Proximity => match (fx.spatial, &self.listener, self.positions.get(id)) {
                    (true, Some(l), Some(pos)) => {
                        let (pan, front) = fx::direction(l, *pos);
                        s.spatial.process(&self.frame, pan, front, k, &mut mix);
                    }
                    _ => fx::center(&self.frame, k, &mut mix),
                },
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
        self.positions.remove(&id);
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

/// Analyse d'un enregistrement stéréo : niveaux gauche et droit, et
/// fréquence dominante du mélange des deux.
pub fn analyze_stereo(interleaved: &[f32]) -> (f32, f32, Option<f32>) {
    let left: Vec<f32> = interleaved.iter().step_by(2).copied().collect();
    let right: Vec<f32> = interleaved.iter().skip(1).step_by(2).copied().collect();
    let mono: Vec<f32> = left.iter().zip(&right).map(|(l, r)| (l + r) / 2.0).collect();
    let loud = |ch: &[f32]| {
        let frames: Vec<&[f32]> = ch.chunks(FRAME).filter(|c| vad::rms(c) > 0.005).collect();
        let n: usize = frames.iter().map(|c| c.len()).sum();
        if n == 0 {
            0.0
        } else {
            (frames.iter().flat_map(|c| c.iter()).map(|s| s * s).sum::<f32>() / n as f32).sqrt()
        }
    };
    (loud(&left), loud(&right), analyze(&mono).1)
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
                        bob.receive(1, seq, VoiceTarget::Proximity, 255, p);
                        if let Some((s, q)) = held.take() {
                            bob.receive(1, s, VoiceTarget::Proximity, 255, q);
                        }
                    }
                }
            }
            heard.extend(bob.render());
        }
        let st = bob.stats();
        assert!(st.recovered + st.concealed >= 9, "{st:?}");
        assert_eq!(st.late, 0, "le tampon a absorbé le désordre : {st:?}");
        let (rms, _, freq) = analyze_stereo(&heard);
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
            b.receive(1, *seq, VoiceTarget::Proximity, 64, p.clone());
            b.receive(2, *seq, VoiceTarget::Proximity, 255, p.clone());
        }
        let out: Vec<f32> = (0..20).flat_map(|_| b.render()).collect();
        let (rms, _, _) = analyze_stereo(&out);
        // ~0,35 × 64/255 ≈ 0,09 ; le joueur 2 n'est pas entendu du tout.
        assert!(rms > 0.05 && rms < 0.13, "rms {rms}");
        assert_eq!(soft_clip(0.5), 0.5);
        assert!(soft_clip(5.0) <= 1.0);
    }

    fn talk(hz: f32, frames: usize) -> Vec<(u32, Vec<u8>)> {
        let mut a = Engine::new();
        a.forced = true;
        let mut phase = 0.0;
        a.capture(&tone(&mut phase, hz, 0.3, FRAME * frames))
    }

    /// Voix 3D : un joueur à l'est s'entend à droite face au nord, à gauche
    /// face au sud ; sans position connue, au centre.
    #[test]
    fn proximity_voice_is_placed_in_space() {
        let packets = talk(440.0, 30);
        let hear = |listener: Option<Listener>, spatial: bool| {
            let mut b = Engine::new();
            b.listener = listener;
            b.effects.spatial = spatial;
            b.set_position(7, [5.0, 0.0, 0.0]);
            // Un paquet toutes les 20 ms, comme sur le réseau.
            let mut out = Vec::new();
            for i in 0..35 {
                if let Some((seq, p)) = packets.get(i) {
                    b.receive(7, *seq, VoiceTarget::Proximity, 255, p.clone());
                }
                out.extend(b.render());
            }
            let (l, r, _) = analyze_stereo(&out);
            (l, r)
        };
        let (l, r) = hear(Some(Listener { pos: [0.0; 3], heading: 0.0 }), true);
        assert!(r > l * 3.0, "face au nord : g {l} d {r}");
        let (l, r) = hear(Some(Listener { pos: [0.0; 3], heading: 180.0 }), true);
        assert!(l > r * 3.0, "face au sud : g {l} d {r}");
        let (l, r) = hear(Some(Listener { pos: [0.0; 3], heading: 0.0 }), false);
        assert!((l - r).abs() < 0.01, "effet coupé : g {l} d {r}");
        let (l, r) = hear(None, true);
        assert!((l - r).abs() < 0.01);
    }

    /// Radio : au centre, bande étroite (un son grave passe mal), clic au
    /// début, souffle à la fin. Effets coupés : la voix telle quelle.
    #[test]
    fn radio_effect_and_squelch() {
        let low = talk(150.0, 30);
        let render = |effects: bool, target: VoiceTarget| {
            let mut b = Engine::new();
            b.effects.radio = effects;
            b.listener = Some(Listener { pos: [0.0; 3], heading: 0.0 });
            b.set_position(3, [5.0, 0.0, 0.0]);
            (0..45)
                .map(|i| {
                    if let Some((seq, p)) = low.get(i) {
                        b.receive(3, *seq, target, 255, p.clone());
                    }
                    b.render()
                })
                .collect::<Vec<Vec<f32>>>()
        };
        let frames = render(true, VoiceTarget::Radio);
        // Milieu de l.émission (ni clic ni souffle).
        let middle: Vec<f32> = frames[10..30].concat();
        let (l, r, _) = analyze_stereo(&middle);
        assert!((l - r).abs() < 0.01, "radio au centre : {l} {r}");
        let (dry, _, _) = analyze_stereo(&render(false, VoiceTarget::Radio)[10..30].concat());
        assert!(l < dry * 0.4, "150 Hz atténué par la radio : {l} contre {dry}");
        // Souffle après la fin : des trames non silencieuses après la dernière voix.
        let tail = frames.iter().rev().take_while(|f| vad::rms(f) < 1e-6).count();
        let audible = frames.iter().filter(|f| vad::rms(f) > 1e-6).count();
        assert!(audible >= 30 + 5, "voix + souffle : {audible} trames");
        assert!(tail > 0, "puis silence");
    }
}
