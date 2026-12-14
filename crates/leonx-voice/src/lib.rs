//! Audio du chat vocal LEONX, côté client.
//!
//! - [`codec`] : Opus en Rust pur (voix, 24 kb/s, FEC), décodeur protégé
//!   contre les paquets forgés.
//! - [`jitter`] : tampon de gigue par orateur (ordre, pertes, latence bornée).
//! - [`vad`] : détection de voix (n'émettre que quand on parle).
//! - [`fx`] : voix 3D (proximité), effets radio et téléphone.
//! - [`occlusion`] : murs et volumes fermés qui étouffent la voix.
//! - [`reverb`] : réverbération des pièces (garage, salle de bain, tunnel…).
//! - [`early`] : premières réflexions (échos des parois proches).
//! - [`apm`] : nettoyage du micro (écho, bruit, gain automatique).
//! - [`Engine`] : le tout assemblé, sans thread ni périphérique : micro →
//!   paquets, paquets → son mixé. Le client l'alimente toutes les 20 ms.
//! - `device` (fonctionnalité `device`) : micro et haut-parleurs (cpal).
//!
//! Le serveur ne décode jamais rien : il relaie des paquets, et choisit qui
//! les reçoit (voir `voice.rs` du serveur).

pub mod apm;
pub mod codec;
pub mod early;
#[cfg(feature = "device")]
pub mod device;
pub mod fx;
pub mod jitter;
pub mod occlusion;
pub mod resample;
pub mod reverb;
pub mod vad;
pub mod wav;

pub use apm::{NoiseLevel, Settings as Processing};
use codec::{Decoder, Encoder};
pub use fx::Listener;
pub use occlusion::{Door, Material, Muffle, Room, Wall};
pub use reverb::Acoustics;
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
    occluder: occlusion::Occluder,
    /// Dernier calcul d'occlusion : (auditeur, orateur, génération du monde, chemin).
    occlusion: Option<([f32; 3], [f32; 3], u64, occlusion::Path)>,
    /// Pièce où il se trouve : (position, génération du monde, pièce).
    room: Option<([f32; 3], u64, Option<u32>)>,
    early: early::Early,
}

/// Effets activés (réglage du joueur).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Effects {
    /// Voix de proximité placée dans l'espace (sinon : au centre).
    pub spatial: bool,
    /// Effets radio et téléphone (sinon : voix telle quelle).
    pub radio: bool,
    /// Voix étouffée par les murs.
    pub occlusion: bool,
    /// Réverbération des pièces.
    pub reverb: bool,
    /// Premières réflexions (échos des parois quand on est dans la même pièce).
    pub reflections: bool,
    /// Rebonds par écho : 1 (6 échos) ou 2 (24 échos, par défaut).
    pub reflection_order: u8,
}

impl Default for Effects {
    fn default() -> Self {
        Self { spatial: true, radio: true, occlusion: true, reverb: true, reflections: true, reflection_order: 2 }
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
    /// Pannes du nettoyage du micro (le son est alors passé brut).
    pub processing_failures: u64,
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
    /// Nettoyage du micro (écho, bruit, gain).
    apm: apm::Processor,
    mono: Vec<f32>,
    /// Murs et volumes fermés (voir [`occlusion`]).
    pub world: occlusion::World,
    /// Occlusion ajoutée par le client (habitacle de véhicule fermé).
    auto_muffle: BTreeMap<u32, Muffle>,
    /// Occlusion imposée par un script, pour un joueur : (resource, effet).
    script_muffle: BTreeMap<u32, (String, Muffle)>,
    /// Réverbérations en cours, par pièce.
    rooms_fx: BTreeMap<u32, RoomFx>,
    listener_room: Option<([f32; 3], u64, Option<u32>)>,
    scratch: Vec<f32>,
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
            apm: apm::Processor::default(),
            mono: vec![0.0; FRAME],
            world: occlusion::World::default(),
            auto_muffle: BTreeMap::new(),
            script_muffle: BTreeMap::new(),
            rooms_fx: BTreeMap::new(),
            listener_room: None,
            scratch: vec![0.0; FRAME],
        }
    }

    /// Son du micro (mono, 48 kHz, de -1 à 1), nettoyé (écho, bruit, gain)
    /// avant d'être encodé. Renvoie les paquets à envoyer : (numéro, données).
    pub fn capture(&mut self, samples: &[f32]) -> Vec<(u32, Vec<u8>)> {
        self.capture_with(samples, true)
    }

    /// Son déjà propre (fichier, sinusoïde de test) : envoyé sans nettoyage.
    pub fn capture_clean(&mut self, samples: &[f32]) -> Vec<(u32, Vec<u8>)> {
        self.capture_with(samples, false)
    }

    fn capture_with(&mut self, samples: &[f32], process: bool) -> Vec<(u32, Vec<u8>)> {
        self.pending.extend(samples.iter().map(|s| if s.is_finite() { s.clamp(-1.0, 1.0) } else { 0.0 }));
        if self.pending.len() > MAX_PENDING {
            let excess = self.pending.len() - MAX_PENDING;
            self.pending.drain(..excess);
        }
        let mut out = Vec::new();
        while self.pending.len() >= FRAME {
            let mut frame: Vec<f32> = self.pending.drain(..FRAME).collect();
            if process {
                // Avant la détection de voix : l'écho et le bruit ne la déclenchent plus.
                self.apm.capture(&mut frame);
            }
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
            occluder: occlusion::Occluder::default(),
            occlusion: None,
            room: None,
            early: early::Early::default(),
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
        let world = &self.world;
        let listener = self.listener;
        let lroom = listener.and_then(|l| room_cached(world, &mut self.listener_room, l.pos));
        if !fx.reverb {
            self.rooms_fx.clear();
        }
        for r in self.rooms_fx.values_mut() {
            r.input.fill(0.0);
            r.sent = false;
        }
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
                VoiceTarget::Proximity => {
                    // Réverbération : la voix fait sonner la pièce de l'orateur…
                    let sroom = self.positions.get(id).and_then(|p| room_cached(world, &mut s.room, *p));
                    if let (true, Some(r)) = (fx.reverb, sroom) {
                        send(&mut self.rooms_fx, world, r, &self.frame, k);
                    }
                    // Premières réflexions : seulement dans la même pièce (sinon,
                    // les murs entre nous les rendent inaudibles).
                    // Dans le puits d'une cage d'escalier : paliers et demi-paliers.
                    let same = sroom.filter(|r| lroom == Some(*r));
                    let same_room = same.and_then(|r| world.room(r));
                    let taps = match (fx.reflections, &listener, same_room, self.positions.get(id)) {
                        (true, Some(l), Some(room), Some(pos)) => match (same.and_then(|r| world.stairwell(r)), same.and_then(|r| world.stair(r))) {
                            (Some(w), _) => early::shaft_sources(&room.area, w.plates(), room.acoustics.reflectivity, l, *pos, fx.reflection_order),
                            // Dans la volée : ses deux parois (les marches
                            // viennent plus bas).
                            (_, Some(st)) => early::stairs_walls(st, room.acoustics.reflectivity, l, *pos, fx.reflection_order),
                            _ => early::image_sources(&room.area, room.acoustics.reflectivity, l, *pos, fx.reflection_order),
                        },
                        _ => Vec::new(),
                    };
                    // Un escalier simple tout près, sans rien entre nous : ses
                    // marches et sa pente renvoient la voix.
                    let mut taps = taps;
                    let mut stairs_echo = false;
                    if let (true, Some(l), Some(pos)) = (fx.reflections, &listener, self.positions.get(id)) {
                        let near = world.stairs_around(l.pos, *pos);
                        if !near.is_empty() && world.between(l.pos, *pos).0.is_clear() {
                            for st in near {
                                taps.extend(early::stairs_sources(st, l, *pos));
                                stairs_echo = true;
                            }
                            taps.sort_by(|a, b| a.delay.cmp(&b.delay).then(a.order.cmp(&b.order)));
                        }
                    }
                    let damping = same_room.map_or(if stairs_echo { 8_000.0 } else { 16_000.0 }, |r| r.acoustics.damping);
                    for (o, x) in self.scratch.iter_mut().zip(&self.frame) {
                        *o = x * k;
                    }
                    s.early.process(&self.scratch, taps, damping, &mut mix);
                    // D'où la voix semble venir : de l'orateur, ou de la porte
                    // qu'elle contourne.
                    let mut from = self.positions.get(id).copied();
                    if fx.occlusion {
                        let path = match (&listener, self.positions.get(id)) {
                            (Some(l), Some(pos)) => occlusion_cached(world, &mut s.occlusion, l.pos, *pos),
                            _ => occlusion::Path::CLEAR,
                        };
                        if let Some(v) = path.via {
                            from = Some(v.point);
                        }
                        let mut m = path.muffle;
                        if let Some(a) = self.auto_muffle.get(id) {
                            m.add(*a);
                        }
                        if let Some((_, sm)) = self.script_muffle.get(id) {
                            m.add(*sm);
                        }
                        s.occluder.process(&mut self.frame, m);
                    }
                    // … et celle de l'auditeur, telle qu'elle y arrive (étouffée).
                    if let (true, Some(r)) = (fx.reverb, lroom) {
                        if sroom != Some(r) {
                            send(&mut self.rooms_fx, world, r, &self.frame, k);
                        }
                    }
                    match (fx.spatial, &listener, from) {
                    (true, Some(l), Some(pos)) => {
                        let (pan, front) = fx::direction(l, pos);
                        s.spatial.process(&self.frame, pan, front, k, &mut mix);
                    }
                    _ => fx::center(&self.frame, k, &mut mix),
                    }
                }
            }
        }
        // Traînes des pièces : pleines dans la mienne, étouffées par les murs
        // ailleurs. Une pièce oubliée quand sa traîne est éteinte.
        let mut wet = vec![0.0f32; FRAME * 2];
        let mut side = vec![0.0f32; FRAME];
        for (rid, r) in &mut self.rooms_fx {
            wet.fill(0.0);
            r.reverb.process(&r.input, &mut wet);
            r.idle = if r.sent { 0 } else { r.idle + 1 };
            let muffle = match (world.room(*rid), &listener) {
                (Some(room), Some(l)) if Some(*rid) != lroom && fx.occlusion => {
                    world.hear(l.pos, world.room_point(*rid, l.pos).unwrap_or(room.area.center)).muffle
                }
                _ => Muffle::CLEAR,
            };
            for (ch, occl) in r.occluders.iter_mut().enumerate() {
                for (i, v) in side.iter_mut().enumerate() {
                    *v = wet[2 * i + ch];
                }
                occl.process(&mut side, muffle);
                for (i, v) in side.iter().enumerate() {
                    mix[2 * i + ch] += v;
                }
            }
        }
        self.rooms_fx.retain(|rid, r| world.room(*rid).is_some() && (r.idle < 50 || !r.reverb.is_silent()));
        for m in &mut mix {
            *m = soft_clip(*m);
        }
        // Ce qui va sortir des haut-parleurs : la référence de l'écho.
        for (m, lr) in self.mono.iter_mut().zip(mix.chunks_exact(2)) {
            *m = (lr[0] + lr[1]) / 2.0;
        }
        self.apm.render(&self.mono);
        mix
    }

    /// Occlusion automatique d'un joueur (habitacle fermé…), None : aucune.
    pub fn set_auto_muffle(&mut self, id: u32, m: Option<Muffle>) {
        match m {
            Some(m) if !m.is_clear() => self.auto_muffle.insert(id, m),
            _ => self.auto_muffle.remove(&id),
        };
    }

    /// Occlusion imposée par une resource pour un joueur (s'ajoute aux murs).
    pub fn set_script_muffle(&mut self, owner: &str, id: u32, m: Option<Muffle>) {
        match m {
            Some(m) => {
                self.script_muffle.insert(id, (owner.to_string(), m));
            }
            None => {
                self.script_muffle.remove(&id);
            }
        }
    }

    /// Retire tout ce qu'une resource a posé (murs, occlusions imposées).
    pub fn remove_owner(&mut self, owner: &str) -> usize {
        let before = self.script_muffle.len();
        self.script_muffle.retain(|_, (o, _)| o != owner);
        self.world.remove_owner(owner) + before - self.script_muffle.len()
    }

    /// Resources qui ont posé des murs ou des occlusions.
    pub fn occlusion_owners(&self) -> Vec<String> {
        let mut o = self.world.owners();
        o.extend(self.script_muffle.values().map(|(o, _)| o.clone()));
        o.sort();
        o.dedup();
        o
    }

    /// Pièce où se trouve le joueur local (réverbération).
    pub fn listener_room(&self) -> Option<u32> {
        self.listener.and_then(|l| self.world.room_at(l.pos))
    }

    /// Échos en cours de la voix d'un joueur (premières réflexions).
    pub fn reflections(&self, id: u32) -> Vec<early::Tap> {
        self.speakers.get(&id).map(|s| s.early.taps().to_vec()).unwrap_or_default()
    }

    /// Réverbérations en cours (pièces qui sonnent).
    pub fn active_rooms(&self) -> usize {
        self.rooms_fx.len()
    }

    /// Ce que subit la voix d'un joueur en ce moment : murs (et parois
    /// passées, porte contournée), plus habitacle et script. None : position
    /// inconnue.
    pub fn occlusion(&self, id: u32) -> Option<occlusion::Path> {
        let l = self.listener?;
        let pos = self.positions.get(&id)?;
        let mut p = self.world.hear(l.pos, *pos);
        if let Some(a) = self.auto_muffle.get(&id) {
            p.muffle.add(*a);
        }
        if let Some((_, sm)) = self.script_muffle.get(&id) {
            p.muffle.add(*sm);
        }
        Some(p)
    }

    /// Le joueur est parti : on oublie son décodeur.
    pub fn forget(&mut self, id: u32) {
        if let Some(s) = self.speakers.remove(&id) {
            add(&mut self.gone, &s);
        }
        self.volumes.remove(&id);
        self.positions.remove(&id);
        self.auto_muffle.remove(&id);
        self.script_muffle.remove(&id);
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

    /// Réglages du nettoyage du micro.
    pub fn set_processing(&mut self, s: Processing) {
        self.apm.set(s);
    }

    pub fn processing(&self) -> Processing {
        self.apm.settings()
    }

    /// Le nettoyage tourne (réglé, et pas en panne).
    pub fn processing_active(&self) -> bool {
        self.apm.is_active()
    }

    /// Retard estimé haut-parleur → micro, en ms (files d'attente des
    /// périphériques) : aide la suppression d'écho à converger.
    pub fn set_echo_delay(&mut self, ms: i32) {
        self.apm.set_delay(ms);
    }

    pub fn echo_stats(&self) -> apm::EchoStats {
        self.apm.echo_stats()
    }

    pub fn set_bitrate(&mut self, bitrate: i32) {
        self.encoder.set_bitrate(bitrate);
    }

    pub fn stats(&self) -> Stats {
        let mut st = self.gone;
        st.frames_sent = self.sent.0;
        st.bytes_sent = self.sent.1;
        st.processing_failures = self.apm.failures;
        for s in self.speakers.values() {
            add(&mut st, s);
        }
        st
    }
}

/// Réverbérations en cours au plus : au-delà, les pièces de plus sont
/// ignorées (coût borné).
pub const MAX_ACTIVE_ROOMS: usize = 4;

struct RoomFx {
    reverb: reverb::Reverb,
    input: Vec<f32>,
    sent: bool,
    /// Trames sans voix envoyée.
    idle: u32,
    occluders: [occlusion::Occluder; 2],
}

/// Envoie une voix dans la réverbération d'une pièce.
fn send(rooms: &mut BTreeMap<u32, RoomFx>, world: &occlusion::World, room: u32, frame: &[f32], k: f32) {
    if !rooms.contains_key(&room) {
        let Some(r) = world.room(room) else { return };
        if rooms.len() >= MAX_ACTIVE_ROOMS {
            return;
        }
        rooms.insert(
            room,
            RoomFx {
                reverb: reverb::Reverb::new(&r.acoustics),
                input: vec![0.0; FRAME],
                sent: false,
                idle: 0,
                occluders: Default::default(),
            },
        );
    }
    let r = rooms.get_mut(&room).expect("présent");
    for (i, x) in r.input.iter_mut().zip(frame) {
        *i += x * k;
    }
    r.sent = true;
}

/// Pièce d'un point, recalculée s'il a bougé de plus de 10 cm ou si le
/// monde a changé.
fn room_cached(world: &occlusion::World, cache: &mut Option<([f32; 3], u64, Option<u32>)>, p: [f32; 3]) -> Option<u32> {
    if let Some((cp, g, r)) = *cache {
        if g == world.generation && (0..3).map(|i| (cp[i] - p[i]).powi(2)).sum::<f32>() < 0.01 {
            return r;
        }
    }
    let r = world.room_at(p);
    *cache = Some((p, world.generation, r));
    r
}

/// Occlusion entre l'auditeur et un orateur, recalculée seulement si l'un
/// d'eux a bougé de plus de 10 cm ou si les murs ont changé.
fn occlusion_cached(
    world: &occlusion::World,
    cache: &mut Option<([f32; 3], [f32; 3], u64, occlusion::Path)>,
    a: [f32; 3],
    b: [f32; 3],
) -> occlusion::Path {
    let near = |p: [f32; 3], q: [f32; 3]| (0..3).map(|i| (p[i] - q[i]).powi(2)).sum::<f32>() < 0.01;
    if let Some((ca, cb, g, p)) = *cache {
        if g == world.generation && near(ca, a) && near(cb, b) {
            return p;
        }
    }
    let p = world.hear(a, b);
    *cache = Some((a, b, world.generation, p));
    p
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

/// « Voix » synthétique pour les tests : toutes les 50 ms, force et hauteur
/// tirées au hasard (reproductible), avec glissements, harmoniques, souffle,
/// et des silences (un tiers du temps). Assez peu régulière pour ressembler
/// à une vraie voix : un signal trop périodique trompe l'estimation du
/// retard de la suppression d'écho, ce que la parole ne fait pas.
#[derive(Debug, Clone)]
pub struct Speech {
    n: usize,
    rng: u32,
    phase: f32,
    env: (f32, f32),
    f0: (f32, f32),
}

const SPEECH_SLOT: usize = SAMPLE_RATE as usize / 20;

impl Speech {
    pub fn new(seed: u32) -> Self {
        Self { n: 0, rng: seed | 1, phase: 0.0, env: (0.0, 0.0), f0: (180.0, 180.0) }
    }

    fn rand(&mut self) -> f32 {
        self.rng ^= self.rng << 13;
        self.rng ^= self.rng >> 17;
        self.rng ^= self.rng << 5;
        self.rng as f32 / u32::MAX as f32
    }

    /// Échantillon suivant, et l'enveloppe (0 : silence complet).
    pub fn next_sample(&mut self) -> (f32, f32) {
        let pos = self.n % SPEECH_SLOT;
        if pos == 0 {
            self.env.0 = self.env.1;
            self.env.1 = if self.rand() < 0.35 { 0.0 } else { 0.4 + 0.6 * self.rand() };
            self.f0.0 = self.f0.1;
            self.f0.1 = if self.env.0 == 0.0 { 110.0 + 150.0 * self.rand() } else { self.f0.0 * (0.85 + 0.3 * self.rand()) };
        }
        self.n += 1;
        let t = pos as f32 / SPEECH_SLOT as f32;
        let env = self.env.0 + (self.env.1 - self.env.0) * t;
        let f0 = (self.f0.0 + (self.f0.1 - self.f0.0) * t).clamp(80.0, 400.0);
        self.phase = (self.phase + std::f32::consts::TAU * f0 / SAMPLE_RATE as f32) % std::f32::consts::TAU;
        let p = self.phase;
        let voiced = p.sin() + 0.5 * (2.0 * p).sin() + 0.3 * (3.0 * p).sin() + 0.2 * (4.0 * p).sin();
        let breath = self.rand() * 2.0 - 1.0;
        (env * (0.11 * voiced + 0.07 * breath), env)
    }

    pub fn take(&mut self, n: usize) -> Vec<f32> {
        (0..n).map(|_| self.next_sample().0).collect()
    }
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
            for (seq, p) in alice.capture_clean(&input) {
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
        assert!(a.capture_clean(&tone(&mut phase, 300.0, 0.5, FRAME * 3)).is_empty());
        a.ptt = true;
        let packets = a.capture_clean(&tone(&mut phase, 300.0, 0.5, FRAME * 20));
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
        a.capture_clean(&tone(&mut phase, hz, 0.3, FRAME * frames))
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

    /// Un mur de béton entre deux joueurs : la voix perd plus de 20 dB ;
    /// effet coupé par le joueur, ou mur retiré : elle revient. Une occlusion
    /// imposée par un script s'ajoute.
    #[test]
    fn walls_muffle_proximity_voice() {
        let mut voice = Speech::new(4);
        let packets: Vec<(u32, Vec<u8>)> = {
            let mut a = Engine::new();
            a.forced = true;
            a.capture_clean(&voice.take(FRAME * 60))
        };
        let hear = |setup: &dyn Fn(&mut Engine)| {
            let mut b = Engine::new();
            b.listener = Some(Listener { pos: [0.0; 3], heading: 0.0 });
            b.set_position(5, [0.0, 4.0, 0.0]);
            setup(&mut b);
            let mut out = Vec::new();
            for (i, (seq, p)) in packets.iter().enumerate() {
                b.receive(5, *seq, VoiceTarget::Proximity, 255, p.clone());
                let f = b.render();
                if i >= 20 {
                    out.extend(f);
                }
            }
            vad::rms(&out)
        };
        let wall = |e: &mut Engine| {
            e.world.add("r", Wall::segment([-5.0, 2.0], [5.0, 2.0], -1.0, 4.0, 0.3, Material::Concrete).unwrap()).unwrap();
        };
        let db = |x: f32, r: f32| 20.0 * (x / r).log10();
        let free = hear(&|_| {});
        let behind = hear(&wall);
        assert!(db(behind, free) < -20.0, "mur : {:.1} dB", db(behind, free));
        let off = hear(&|e: &mut Engine| {
            wall(e);
            e.effects.occlusion = false;
        });
        assert!(db(off, free).abs() < 0.5, "effet coupé : {:.1} dB", db(off, free));
        let removed = hear(&|e: &mut Engine| {
            wall(e);
            assert_eq!(e.remove_owner("r"), 1);
        });
        assert!(db(removed, free).abs() < 0.5);
        let scripted = hear(&|e: &mut Engine| e.set_script_muffle("s", 5, Some(Material::Vehicle.muffle())));
        assert!(db(scripted, free) < -5.0, "habitacle : {:.1} dB", db(scripted, free));
    }

    /// Réverbération : une phrase dans un garage laisse une traîne après la
    /// dernière syllabe ; dehors, non. Depuis l'extérieur du garage (murs de
    /// béton), la traîne arrive étouffée. Effet coupé : pas de traîne.
    #[test]
    fn rooms_reverberate() {
        let mut voice = Speech::new(8);
        let mut packets: Vec<(u32, Vec<u8>)> = {
            let mut a = Engine::new();
            a.forced = true;
            a.capture_clean(&voice.take(FRAME * 50))
        };
        packets.truncate(50);
        let garage = [15.0f32, 0.0, 1.0];
        let tail = |listener: [f32; 3], speaker: [f32; 3], setup: &dyn Fn(&mut Engine)| {
            let mut b = Engine::new();
            b.listener = Some(Listener { pos: listener, heading: 0.0 });
            b.set_position(5, speaker);
            b.world.add_room("r", Room::new(garage, [8.0, 8.0, 4.0], 0.0, Acoustics::preset("garage").unwrap()).unwrap()).unwrap();
            b.world.add("r", Wall::new(garage, [8.0, 8.0, 4.0], 0.0, Material::Concrete).unwrap()).unwrap();
            setup(&mut b);
            let mut frames = Vec::new();
            for i in 0..110 {
                if let Some((seq, p)) = packets.get(i) {
                    b.receive(5, *seq, VoiceTarget::Proximity, 255, p.clone());
                }
                frames.push(b.render());
            }
            // Voix : trames 10 à 50 ; traîne : 20 à 50 trames après la fin
            // (le tampon de gigue et le masquage sont passés).
            (vad::rms(&frames[10..50].concat()), vad::rms(&frames[75..105].concat()), b.active_rooms())
        };
        let none = |_: &mut Engine| {};
        let (out_voice, out_tail, _) = tail([0.0, 0.0, 0.0], [3.0, 0.0, 0.0], &none);
        let (in_voice, in_tail, active) = tail([13.0, 0.0, 0.0], [17.0, 0.0, 0.0], &none);
        let (_, through_tail, _) = tail([7.0, 0.0, 0.0], [12.0, 0.0, 0.0], &none);
        let (_, off_tail, _) = tail([13.0, 0.0, 0.0], [17.0, 0.0, 0.0], &|e: &mut Engine| e.effects.reverb = false);
        let db = |x: f32, r: f32| 20.0 * (x.max(1e-7) / r).log10();
        assert!(out_tail < 1e-4, "dehors : traîne {out_tail}");
        assert!(off_tail < 1e-4, "effet coupé : traîne {off_tail}");
        assert!(db(in_tail, in_voice) > -45.0, "garage : traîne à {:.1} dB de la voix", db(in_tail, in_voice));
        assert!(db(through_tail, in_tail) < -15.0, "derrière le mur : {:.1} dB", db(through_tail, in_tail));
        assert!(through_tail > 1e-6, "derrière le mur : traîne entendue quand même");
        assert_eq!(active, 1);
        assert!((db(in_voice, out_voice)).abs() < 6.0);
    }

    /// Une cage d'escalier résonne toute seule (sans pièce déclarée) :
    /// traîne dans le puits ; depuis un étage, par le palier : la même si le
    /// puits est ouvert, bien plus faible derrière sa paroi de béton.
    #[test]
    fn stairwell_reverberates() {
        let mut voice = Speech::new(8);
        let mut packets: Vec<(u32, Vec<u8>)> = {
            let mut a = Engine::new();
            a.forced = true;
            a.capture_clean(&voice.take(FRAME * 50))
        };
        packets.truncate(50);
        let tail = |listener: [f32; 3], speaker: [f32; 3], closed: bool| {
            let mut b = Engine::new();
            b.listener = Some(Listener { pos: listener, heading: 0.0 });
            b.set_position(5, speaker);
            for f in [4.0, 8.0] {
                b.world.add("r", Wall::new([10.0, 0.0, f - 0.15], [30.0, 20.0, 0.3], 0.0, Material::Concrete).unwrap()).unwrap();
            }
            b.world.add_stairwell("r", occlusion::Stairwell::new([0.0, 0.0], [4.0, 6.0], 0.0, vec![0.0, 4.0, 8.0], 0.8).unwrap()).unwrap();
            if closed {
                // Paroi du puits côté x > 0, sur les trois niveaux.
                b.world.add("r", Wall::segment([2.1, -3.0], [2.1, 3.0], 0.0, 12.0, 0.2, Material::Concrete).unwrap()).unwrap();
            }
            let mut frames = Vec::new();
            for i in 0..110 {
                if let Some((seq, p)) = packets.get(i) {
                    b.receive(5, *seq, VoiceTarget::Proximity, 255, p.clone());
                }
                frames.push(b.render());
            }
            (vad::rms(&frames[10..50].concat()), vad::rms(&frames[75..105].concat()), b.listener_room())
        };
        let db = |x: f32, r: f32| 20.0 * (x.max(1e-7) / r).log10();
        let (in_voice, in_tail, room) = tail([0.5, 1.0, 5.0], [-0.5, -1.0, 1.0], false);
        assert!(room.is_some(), "dans le puits");
        assert!(db(in_tail, in_voice) > -40.0, "puits : traîne à {:.1} dB de la voix", db(in_tail, in_voice));
        let (_, floor_tail, room) = tail([5.0, 0.0, 5.0], [-0.5, -1.0, 1.0], false);
        assert!(room.is_none());
        assert!(db(floor_tail, in_tail).abs() < 3.0, "depuis l'étage, puits ouvert : {:.1} dB", db(floor_tail, in_tail));
        let (_, closed_tail, _) = tail([5.0, 0.0, 5.0], [-0.5, -1.0, 1.0], true);
        assert!(closed_tail > 1e-6 && db(closed_tail, floor_tail) < -15.0, "cage fermée : {:.1} dB", db(closed_tail, floor_tail));
    }

    /// Dans le puits d'une cage, les échos viennent des paliers : au 1er
    /// étage, le premier écho vertical arrive bien plus tôt que celui d'une
    /// boîte de même taille (sol à 5 m plus bas, plafond à 9 m plus haut).
    #[test]
    fn stairwell_echoes_off_the_landings() {
        let mut voice = Speech::new(10);
        let packets: Vec<(u32, Vec<u8>)> = {
            let mut a = Engine::new();
            a.forced = true;
            a.capture_clean(&voice.take(FRAME * 30))
        };
        let run = |well: bool| {
            let mut b = Engine::new();
            b.effects.reverb = false;
            b.effects.reflection_order = 1;
            b.listener = Some(Listener { pos: [0.0, -1.0, 5.0], heading: 0.0 });
            b.set_position(5, [0.0, 1.0, 5.0]);
            if well {
                b.world.add_stairwell("r", occlusion::Stairwell::new([0.0, 0.0], [4.0, 6.0], 0.0, vec![0.0, 4.0, 8.0, 12.0], 0.8).unwrap()).unwrap();
            } else {
                b.world.add_room("r", Room::new([0.0, 0.0, 7.3], [4.0, 6.0, 14.4], 0.0, Acoustics::preset("cage_escalier").unwrap()).unwrap()).unwrap();
            }
            let mut taps = Vec::new();
            for (i, (seq, p)) in packets.iter().enumerate() {
                b.receive(5, *seq, VoiceTarget::Proximity, 255, p.clone());
                b.render();
                if i == 20 {
                    taps = b.reflections(5);
                }
            }
            taps
        };
        let (well, boxed) = (run(true), run(false));
        // Premier écho : le palier du dessous (2,8 m de chemin pour 2 m,
        // 2,4 ms) ; dans la boîte, les murs latéraux (4,5 m, 7,2 ms).
        let first = |t: &[early::Tap]| t.iter().map(|t| t.delay_ms()).fold(f32::MAX, f32::min);
        assert!(first(&well) < 3.0, "palier du dessous : {} ms", first(&well));
        assert!(first(&boxed) > 6.0, "boîte : {} ms", first(&boxed));
        assert!(well.len() > boxed.len(), "{} contre {}", well.len(), boxed.len());
    }

    /// Au rez-de-chaussée d'une cage, sous une volée droite déclarée : plus
    /// de demi-palier supposé à 2 m, le premier écho vertical vient du sol
    /// (2,4 ms) et non plus du dessous du demi-palier (1,6 ms).
    #[test]
    fn straight_flight_in_stairwell() {
        let mut voice = Speech::new(13);
        let packets: Vec<(u32, Vec<u8>)> = {
            let mut a = Engine::new();
            a.forced = true;
            a.capture_clean(&voice.take(FRAME * 30))
        };
        let run = |flight: bool| {
            let mut b = Engine::new();
            b.effects.reverb = false;
            b.effects.reflection_order = 1;
            b.listener = Some(Listener { pos: [0.5, -1.0, 1.0], heading: 0.0 });
            b.set_position(5, [0.5, 1.0, 1.0]);
            b.world.add_stairwell("r", occlusion::Stairwell::new([0.0, 0.0], [4.0, 6.0], 0.0, vec![0.0, 4.0, 8.0], 0.8).unwrap()).unwrap();
            if flight {
                b.world.add_stairs("r", occlusion::Stairs::new([-1.2, -2.5, 0.0], [-1.2, 2.5, 4.0], 1.5, 0.6).unwrap()).unwrap();
            }
            let mut taps = Vec::new();
            for (i, (seq, p)) in packets.iter().enumerate() {
                b.receive(5, *seq, VoiceTarget::Proximity, 255, p.clone());
                b.render();
                if i == 20 {
                    taps = b.reflections(5);
                }
            }
            taps
        };
        let first = |t: &[early::Tap]| t.iter().map(|t| t.delay_ms()).fold(f32::MAX, f32::min);
        let (assumed, declared) = (run(false), run(true));
        assert!((first(&assumed) - 1.6).abs() < 0.15, "demi-palier supposé : {} ms", first(&assumed));
        assert!((first(&declared) - 2.4).abs() < 0.15, "sol : {} ms", first(&declared));
    }

    /// Sur un escalier hors de toute pièce, la volée résonne ; dans une
    /// salle, c'est la salle qui sonne, sauf si l'escalier a son acoustique.
    #[test]
    fn simple_stairs_reverb() {
        let mut voice = Speech::new(12);
        let mut packets: Vec<(u32, Vec<u8>)> = {
            let mut a = Engine::new();
            a.forced = true;
            a.capture_clean(&voice.take(FRAME * 50))
        };
        packets.truncate(50);
        let run = |hall: bool, acoustics: bool, reverb: bool| {
            let mut b = Engine::new();
            b.effects.reverb = reverb;
            b.listener = Some(Listener { pos: [0.0, 1.0, 1.6], heading: 0.0 });
            b.set_position(5, [0.0, 3.5, 3.1]);
            let mut st = occlusion::Stairs::new([0.0, 0.0, 0.0], [0.0, 5.0, 3.0], 1.5, 0.6).unwrap();
            if acoustics {
                st = st.with_acoustics(Acoustics::preset("cage_escalier").unwrap());
            }
            let sid = b.world.add_stairs("r", st).unwrap();
            let hid = hall.then(|| b.world.add_room("r", Room::new([0.0, 0.0, 4.0], [30.0, 30.0, 8.0], 0.0, Acoustics::preset("eglise").unwrap()).unwrap()).unwrap());
            let mut frames = Vec::new();
            for i in 0..110 {
                if let Some((seq, p)) = packets.get(i) {
                    b.receive(5, *seq, VoiceTarget::Proximity, 255, p.clone());
                }
                frames.push(b.render());
            }
            (vad::rms(&frames[10..50].concat()), vad::rms(&frames[60..90].concat()), b.listener_room(), sid, hid)
        };
        let db = |x: f32, r: f32| 20.0 * (x.max(1e-7) / r).log10();
        let (v, tail, room, sid, _) = run(false, false, true);
        assert_eq!(room, Some(sid), "la volée");
        assert!(db(tail, v) > -45.0, "traîne à {:.1} dB", db(tail, v));
        let (_, dry, _, _, _) = run(false, false, false);
        assert!(db(dry, tail) < -20.0, "sans réverbération : {:.1} dB", db(dry, tail));
        let (_, _, room, _, hid) = run(true, false, true);
        assert_eq!(room, hid, "la salle");
        let (_, _, room, sid, _) = run(true, true, true);
        assert_eq!(room, Some(sid), "cage fermée");
    }

    /// Au pied d'un escalier simple (sans pièce), ses marches renvoient la
    /// voix ; un mur entre les deux joueurs, ou l'effet coupé : rien.
    #[test]
    fn simple_stairs_echo() {
        let mut voice = Speech::new(11);
        let packets: Vec<(u32, Vec<u8>)> = {
            let mut a = Engine::new();
            a.forced = true;
            a.capture_clean(&voice.take(FRAME * 30))
        };
        let run = |wall: bool, reflections: bool| {
            let mut b = Engine::new();
            b.effects.reflections = reflections;
            b.listener = Some(Listener { pos: [0.0, -2.0, 1.0], heading: 0.0 });
            b.set_position(5, [1.5, -2.5, 1.0]);
            b.world.add_stairs("r", occlusion::Stairs::new([0.0, 0.0, 0.0], [0.0, 5.0, 3.0], 1.5, 0.6).unwrap()).unwrap();
            if wall {
                b.world.add("r", Wall::segment([0.8, -5.0], [0.8, -1.0], 0.0, 3.0, 0.2, Material::Concrete).unwrap()).unwrap();
            }
            let mut taps = Vec::new();
            for (i, (seq, p)) in packets.iter().enumerate() {
                b.receive(5, *seq, VoiceTarget::Proximity, 255, p.clone());
                b.render();
                if i == 20 {
                    taps = b.reflections(5);
                }
            }
            taps
        };
        let taps = run(false, true);
        assert!(taps.len() >= 8, "{taps:?}");
        assert!(taps.iter().all(|t| t.order == 1));
        assert!(run(true, true).is_empty(), "mur entre nous");
        assert!(run(false, false).is_empty(), "effet coupé");
    }

    /// Premières réflexions : dans la même salle de bain, six échos à un
    /// rebond (le premier après quelques ms), 24 avec le second ordre ;
    /// réglage coupé ou pièces différentes : aucun.
    #[test]
    fn early_reflections_in_the_same_room() {
        let mut voice = Speech::new(9);
        let packets: Vec<(u32, Vec<u8>)> = {
            let mut a = Engine::new();
            a.forced = true;
            a.capture_clean(&voice.take(FRAME * 40))
        };
        let run = |speaker: [f32; 3], reflections: bool, order: u8| {
            let mut b = Engine::new();
            b.effects.reverb = false; // les échos seuls
            b.effects.reflections = reflections;
            b.effects.reflection_order = order;
            b.listener = Some(Listener { pos: [0.0, 0.0, 1.0], heading: 0.0 });
            b.set_position(5, speaker);
            b.world.add_room("r", Room::new([0.0, 0.0, 1.5], [4.0, 3.0, 3.0], 0.0, Acoustics::preset("salle_de_bain").unwrap()).unwrap()).unwrap();
            let mut out = Vec::new();
            let mut taps = Vec::new();
            for (i, (seq, p)) in packets.iter().enumerate() {
                b.receive(5, *seq, VoiceTarget::Proximity, 255, p.clone());
                let f = b.render();
                if i >= 10 {
                    out.extend(f);
                }
                if i == 20 {
                    taps = b.reflections(5);
                }
            }
            (out, taps)
        };
        let (with, taps) = run([1.0, 0.5, 1.0], true, 1);
        let (without, none) = run([1.0, 0.5, 1.0], false, 2);
        let (with2, taps2) = run([1.0, 0.5, 1.0], true, 2);
        assert_eq!(taps.len(), 6, "{taps:?}");
        assert_eq!(taps2.len(), 24);
        assert_eq!(taps2.iter().filter(|t| t.order == 2).count(), 18);
        assert!(none.is_empty());
        assert!(taps[0].delay_ms() > 1.0 && taps[0].delay_ms() < 15.0, "premier écho {} ms", taps[0].delay_ms());
        // Les échos seuls (avec − sans, le reste est identique) : quelques dB
        // sous la voix directe. Leur somme avec elle ne change presque pas le
        // volume (filtrage en peigne : ils renforcent certaines fréquences et
        // en creusent d'autres), c'est la couleur et l'espace qui changent.
        let echoes: Vec<f32> = with.iter().zip(&without).map(|(a, b)| a - b).collect();
        let db = 20.0 * (vad::rms(&echoes) / vad::rms(&without)).log10();
        assert!(db > -10.0 && db < 0.0, "échos à {db:.1} dB de la voix");
        // Le second ordre change le signal réfléchi, sans l'emballer. Son
        // énergie avec une voix n'est pas forcément plus forte : 24 copies
        // corrélées d'un signal grave se renforcent ou s'annulent selon leurs
        // retards (la somme des gains au carré est vérifiée au bruit blanc
        // dans early).
        let echoes2: Vec<f32> = with2.iter().zip(&without).map(|(a, b)| a - b).collect();
        let db2 = 20.0 * (vad::rms(&echoes2) / vad::rms(&without)).log10();
        assert!(db2 > -12.0 && db2 < 3.0, "second ordre : {db2:.1} dB");
        let diff: Vec<f32> = echoes2.iter().zip(&echoes).map(|(a, b)| a - b).collect();
        let changed = 20.0 * (vad::rms(&diff) / vad::rms(&echoes)).log10();
        assert!(changed > -10.0, "le second ordre ne change rien : {changed:.1} dB");
        // Orateur dehors (hors de la salle de bain) : aucun écho.
        let (_, outside) = run([10.0, 0.0, 1.0], true, 2);
        assert!(outside.is_empty());
    }

    /// Bob parle derrière un mur de béton, une porte ouverte un peu plus
    /// loin. Alice regarde vers l'ouest : Bob est sur sa droite, la porte
    /// sur sa gauche. On l'entend par la porte : plus fort qu'à travers le
    /// béton, et à gauche.
    #[test]
    fn voice_goes_around_the_door() {
        let mut voice = Speech::new(11);
        let packets: Vec<(u32, Vec<u8>)> = {
            let mut a = Engine::new();
            a.forced = true;
            a.capture_clean(&voice.take(FRAME * 40))
        };
        let run = |door: bool| {
            let mut b = Engine::new();
            b.effects.reverb = false;
            b.listener = Some(Listener { pos: [3.0, 2.0, 1.6], heading: 90.0 });
            b.set_position(5, [-3.0, 6.0, 1.6]);
            b.world.add("r", Wall::segment([0.0, -5.0], [0.0, 10.0], 0.0, 3.0, 0.3, Material::Concrete).unwrap()).unwrap();
            if door {
                let d = Wall::segment([0.0, -0.5], [0.0, 0.5], 0.0, 2.2, 0.5, Material::Wood).unwrap();
                b.world.add_door("r", Door::new(d, 1.0).unwrap()).unwrap();
            }
            let mut out = Vec::new();
            for (i, (seq, p)) in packets.iter().enumerate() {
                b.receive(5, *seq, VoiceTarget::Proximity, 255, p.clone());
                let f = b.render();
                if i >= 15 {
                    out.extend(f);
                }
            }
            let (l, r): (Vec<f32>, Vec<f32>) = out.chunks_exact(2).map(|c| (c[0], c[1])).unzip();
            (vad::rms(&l), vad::rms(&r), b.occlusion(5).unwrap())
        };
        let (wl, wr, wall) = run(false);
        let (dl, dr, door) = run(true);
        assert!(wall.via.is_none() && door.via.is_some(), "{door:?}");
        assert!(wr > wl, "à travers le mur : à droite, vers Bob");
        assert!(dl > dr, "par la porte : à gauche");
        let louder = 20.0 * ((dl * dl + dr * dr).sqrt() / (wl * wl + wr * wr).sqrt()).log10();
        let expected = door.muffle.db - wall.muffle.db;
        assert!(louder > 6.0 && (louder - expected).abs() < 4.0, "{louder:.1} dB de plus (prévu {expected:.1})");
    }

    /// Dans un couloir, la voix porte mieux : le gain du couloir s'entend
    /// (au-dessus de 0 dB), sans saturer.
    #[test]
    fn corridor_voice_carries() {
        let mut voice = Speech::new(13);
        let packets: Vec<(u32, Vec<u8>)> = {
            let mut a = Engine::new();
            a.forced = true;
            a.capture_clean(&voice.take(FRAME * 40))
        };
        let run = |corridor: bool| {
            let mut b = Engine::new();
            b.effects.reverb = false;
            b.listener = Some(Listener { pos: [1.0, 0.0, 1.6], heading: 0.0 });
            b.set_position(5, [11.0, 0.0, 1.6]);
            if corridor {
                b.world.add_corridor("r", occlusion::Corridor::new(vec![[0.0, 0.0], [30.0, 0.0]], 0.0, 2.0, 3.0, 0.65).unwrap()).unwrap();
            }
            let mut out = Vec::new();
            for (i, (seq, p)) in packets.iter().enumerate() {
                b.receive(5, *seq, VoiceTarget::Proximity, 255, p.clone());
                let f = b.render();
                if i >= 15 {
                    out.extend(f);
                }
            }
            (vad::rms(&out), out.iter().fold(0.0f32, |m, v| m.max(v.abs())), b.occlusion(5).unwrap())
        };
        let (open, _, _) = run(false);
        let (guided, peak, path) = run(true);
        let db = 20.0 * (guided / open).log10();
        assert!(path.muffle.db > 3.0, "{path:?}");
        assert!((db - path.muffle.db).abs() < 1.0, "{db:.1} dB entendus pour {:.1} prévus", path.muffle.db);
        assert!(peak <= 1.0);
    }

    /// Alice joue Bob sur ses haut-parleurs, sans casque : son micro le
    /// capte 60 ms plus tard. Sans nettoyage, Bob s'entend en écho ; avec,
    /// l'écho disparaît, et la voix d'Alice passe toujours.
    #[test]
    fn echo_does_not_go_back_to_the_speaker() {
        let run = |processing: Processing, alice_talks: bool, beside: bool| {
            let (mut alice, mut bob) = (Engine::new(), Engine::new());
            if beside {
                // Bob juste à droite d'Alice, en 3D, à mi-distance : le cas le
                // plus déséquilibré (et le moins fort) pour la référence.
                alice.listener = Some(Listener { pos: [0.0; 3], heading: 0.0 });
                alice.set_position(2, [4.0, 0.0, 0.0]);
            }
            let gain = if beside { 160 } else { 255 };
            bob.set_processing(Processing::OFF);
            alice.set_processing(processing);
            alice.set_echo_delay(60);
            alice.forced = true;
            bob.forced = true;
            let mut room = vec![0.0f32; SAMPLE_RATE as usize * 6 / 100];
            let mut heard = Vec::new();
            let (mut bob_voice, mut alice_voice) = (Speech::new(1), Speech::new(2));
            for f in 0..400 {
                let voice = bob_voice.take(FRAME);
                for (seq, p) in bob.capture_clean(&voice) {
                    alice.receive(2, seq, VoiceTarget::Proximity, gain, p);
                }
                let played = alice.render();
                room.extend(played.chunks_exact(2).map(|lr| (lr[0] + lr[1]) / 2.0 * 0.7));
                let mut mic: Vec<f32> = room.drain(..FRAME).collect();
                if alice_talks {
                    // Alice parle aussi, 1 s sur 2 (une autre voix).
                    let own = alice_voice.take(FRAME);
                    if (f / 50) % 2 == 1 {
                        for (m, v) in mic.iter_mut().zip(own) {
                            *m += 0.8 * v;
                        }
                    }
                }
                for (seq, p) in alice.capture(&mic) {
                    bob.receive(1, seq, VoiceTarget::Proximity, 255, p);
                }
                let out = bob.render();
                if f >= 250 {
                    heard.extend(out);
                }
            }
            let (l, r, _) = analyze_stereo(&heard);
            (l + r) / 2.0
        };
        for beside in [false, true] {
            let raw = run(Processing::OFF, false, beside);
            let clean = run(Processing::default(), false, beside);
            let db = 20.0 * (clean.max(1e-6) / raw).log10();
            assert!(raw > 0.01, "écho brut entendu : {raw}");
            assert!(db < -20.0, "écho ({}) : {db:.1} dB", if beside { "3D, à côté" } else { "au centre" });
        }
        let raw = run(Processing::OFF, false, false);
        // Alice parle par-dessus : sa voix arrive quand même.
        let both = run(Processing::default(), true, false);
        assert!(both > raw * 0.5, "voix d'Alice gardée : {both} (écho brut {raw})");
    }
}
