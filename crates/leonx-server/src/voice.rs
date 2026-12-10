//! Chat vocal : le serveur relaie les trames audio (compressées par le
//! client, jamais décodées ici) et décide seul qui les entend.
//!
//! Le client dit seulement *sur quel canal* il parle (proximité, radio,
//! appel). Il ne peut ni choisir ses auditeurs, ni s'attribuer un canal
//! radio, ni rejoindre un appel : tout cela vient des scripts serveur.
//! C'est la différence avec un serveur Mumble ouvert, où un client modifié
//! peut rejoindre n'importe quel canal pour écouter.

use leonx_protocol::{PlayerId, Vec3, VoiceTarget};
use serde::Deserialize;
use std::collections::BTreeMap;

/// Section `[voice]` de `server.toml`.
#[derive(Deserialize, Debug, Clone)]
#[serde(default, deny_unknown_fields)]
pub struct VoiceConfig {
    pub enabled: bool,
    /// Portées de la voix de proximité, en mètres (chuchoter, parler, crier).
    pub ranges: Vec<f32>,
    /// Portée au départ (indice dans `ranges`).
    pub default_level: u8,
    /// Un joueur mort peut-il parler ?
    pub dead_can_talk: bool,
    /// Participants au plus par appel.
    pub max_call_size: usize,
    /// Plus grand numéro de canal radio accepté.
    pub max_radio_channel: u32,
}

impl Default for VoiceConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            ranges: vec![3.0, 8.0, 20.0],
            default_level: 1,
            dead_can_talk: false,
            max_call_size: 8,
            max_radio_channel: 9999,
        }
    }
}

/// Plus grande portée acceptée (au-delà, la voix de proximité deviendrait
/// une radio globale).
pub const MAX_RANGE: f32 = 100.0;
/// Portées au plus.
pub const MAX_LEVELS: usize = 8;

impl VoiceConfig {
    /// Corrige une configuration invalide (au démarrage) ; renvoie les
    /// problèmes trouvés pour les journaliser.
    pub fn sanitize(&mut self) -> Vec<String> {
        let mut issues = Vec::new();
        let before = self.ranges.len();
        self.ranges.retain(|r| r.is_finite() && *r > 0.0);
        self.ranges.truncate(MAX_LEVELS);
        for r in &mut self.ranges {
            *r = r.min(MAX_RANGE);
        }
        if self.ranges.len() != before {
            issues.push("voice.ranges : valeurs invalides ignorées".into());
        }
        if self.ranges.is_empty() {
            self.ranges = VoiceConfig::default().ranges;
            issues.push("voice.ranges vide : valeurs par défaut".into());
        }
        if self.default_level as usize >= self.ranges.len() {
            self.default_level = (self.ranges.len() - 1) as u8;
            issues.push("voice.default_level hors limites".into());
        }
        self.max_call_size = self.max_call_size.clamp(2, 64);
        issues
    }

    pub fn range(&self, level: u8) -> f32 {
        self.ranges.get(level as usize).or(self.ranges.last()).copied().unwrap_or(8.0)
    }
}

/// État vocal d'un joueur.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct VoiceState {
    pub level: u8,
    /// Canal radio, attribué par un script serveur.
    pub radio: Option<u32>,
    /// Appel en cours (voir [`Calls`]).
    pub call: Option<u32>,
    /// Rendu muet par le serveur (sanction, file d'attente…).
    pub muted: bool,
}

impl VoiceState {
    pub fn new(cfg: &VoiceConfig) -> Self {
        Self { level: cfg.default_level, ..Default::default() }
    }
}

/// Pourquoi une trame n'est pas relayée (rien n'est renvoyé au client : il
/// connaît son état par `VoiceConfig`).
#[derive(Debug, PartialEq, Eq)]
pub enum Silenced {
    Disabled,
    Muted,
    Dead,
    NoRadio,
    NoCall,
}

/// Le joueur peut-il parler sur ce canal ?
pub fn can_speak(cfg: &VoiceConfig, state: &VoiceState, dead: bool, target: VoiceTarget) -> Result<(), Silenced> {
    if !cfg.enabled {
        return Err(Silenced::Disabled);
    }
    if state.muted {
        return Err(Silenced::Muted);
    }
    if dead && !cfg.dead_can_talk {
        return Err(Silenced::Dead);
    }
    match target {
        VoiceTarget::Proximity => Ok(()),
        VoiceTarget::Radio if state.radio.is_none() => Err(Silenced::NoRadio),
        VoiceTarget::Call if state.call.is_none() => Err(Silenced::NoCall),
        _ => Ok(()),
    }
}

/// Volume selon la distance : 255 tout près, 64 à la limite de portée.
pub fn gain(distance: f32, range: f32) -> u8 {
    let t = (distance / range.max(0.1)).clamp(0.0, 1.0);
    (255.0 - 191.0 * t).round() as u8
}

/// Un auditeur possible.
pub struct Listener<'a> {
    pub id: PlayerId,
    pub pos: Vec3,
    pub state: &'a VoiceState,
}

/// Qui entend le joueur `from`, et à quel volume. Ne contient jamais
/// l'orateur lui-même.
pub fn recipients<'a>(
    cfg: &VoiceConfig,
    from: &Listener<'_>,
    target: VoiceTarget,
    others: impl Iterator<Item = Listener<'a>>,
) -> Vec<(PlayerId, u8)> {
    let others = others.filter(|l| l.id != from.id);
    match target {
        VoiceTarget::Proximity => {
            let range = cfg.range(from.state.level);
            others
                .filter_map(|l| {
                    let d = l.pos.distance(from.pos);
                    (d <= range).then(|| (l.id, gain(d, range)))
                })
                .collect()
        }
        VoiceTarget::Radio => match from.state.radio {
            Some(ch) => others.filter(|l| l.state.radio == Some(ch)).map(|l| (l.id, 255)).collect(),
            None => Vec::new(),
        },
        VoiceTarget::Call => match from.state.call {
            Some(c) => others.filter(|l| l.state.call == Some(c)).map(|l| (l.id, 255)).collect(),
            None => Vec::new(),
        },
    }
}

/// Appels en cours. Un joueur est dans un appel au plus.
#[derive(Debug, Default)]
pub struct Calls {
    next: u32,
    calls: BTreeMap<u32, Vec<PlayerId>>,
}

impl Calls {
    /// Nouvel appel. Les participants quittent leur appel précédent : les
    /// appels ainsi réduits à moins de deux personnes sont terminés, et
    /// renvoyés (id, joueurs restants) pour prévenir ces joueurs.
    pub fn start(&mut self, players: &[PlayerId], max: usize) -> Result<(u32, Vec<(u32, Vec<PlayerId>)>), String> {
        let mut members: Vec<PlayerId> = Vec::new();
        for p in players {
            if !members.contains(p) {
                members.push(*p);
            }
        }
        if members.len() < 2 {
            return Err("un appel demande au moins deux joueurs".into());
        }
        if members.len() > max {
            return Err(format!("{max} participants au plus"));
        }
        let mut ended = Vec::new();
        for p in &members {
            if let Some(e) = self.leave(*p) {
                ended.push(e);
            }
        }
        self.next = self.next.wrapping_add(1).max(1);
        while self.calls.contains_key(&self.next) {
            self.next = self.next.wrapping_add(1).max(1);
        }
        self.calls.insert(self.next, members);
        Ok((self.next, ended))
    }

    /// Termine un appel ; renvoie ses participants.
    pub fn end(&mut self, id: u32) -> Option<Vec<PlayerId>> {
        self.calls.remove(&id)
    }

    /// Le joueur quitte son appel. Si moins de deux personnes restent,
    /// l'appel se termine : renvoie (id, joueurs restants à prévenir).
    pub fn leave(&mut self, player: PlayerId) -> Option<(u32, Vec<PlayerId>)> {
        let id = self.call_of(player)?;
        let members = self.calls.get_mut(&id)?;
        members.retain(|p| *p != player);
        if members.len() < 2 {
            let rest = self.calls.remove(&id).unwrap_or_default();
            return Some((id, rest));
        }
        None
    }

    pub fn call_of(&self, player: PlayerId) -> Option<u32> {
        self.calls.iter().find(|(_, m)| m.contains(&player)).map(|(id, _)| *id)
    }

    pub fn members(&self, id: u32) -> Option<&[PlayerId]> {
        self.calls.get(&id).map(Vec::as_slice)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn st(level: u8, radio: Option<u32>, call: Option<u32>) -> VoiceState {
        VoiceState { level, radio, call, muted: false }
    }

    #[test]
    fn proximity_uses_speaker_range_and_distance_gain() {
        let cfg = VoiceConfig::default();
        let me = st(1, None, None); // 8 m
        let (near, edge, far) = (st(0, None, None), st(0, None, None), st(2, None, None));
        let from = Listener { id: 1, pos: Vec3::new(0.0, 0.0, 0.0), state: &me };
        let others = vec![
            Listener { id: 1, pos: Vec3::new(0.0, 0.0, 0.0), state: &me },
            Listener { id: 2, pos: Vec3::new(1.0, 0.0, 0.0), state: &near },
            Listener { id: 3, pos: Vec3::new(8.0, 0.0, 0.0), state: &edge },
            // Sa propre portée (20 m) ne compte pas : c'est celle de l'orateur.
            Listener { id: 4, pos: Vec3::new(15.0, 0.0, 0.0), state: &far },
        ];
        let r = recipients(&cfg, &from, VoiceTarget::Proximity, others.into_iter());
        assert_eq!(r.len(), 2);
        assert_eq!(r[0].0, 2);
        assert!(r[0].1 > 220);
        assert_eq!(r[1], (3, 64));
    }

    #[test]
    fn radio_and_call_reach_only_their_members() {
        let cfg = VoiceConfig::default();
        let me = st(1, Some(911), Some(5));
        let cop = st(1, Some(911), None);
        let civ = st(1, Some(1), Some(5));
        let nobody = st(1, None, None);
        let from = Listener { id: 1, pos: Vec3::default(), state: &me };
        let list = || {
            vec![
                Listener { id: 2, pos: Vec3::new(5000.0, 0.0, 0.0), state: &cop },
                Listener { id: 3, pos: Vec3::new(1.0, 0.0, 0.0), state: &civ },
                Listener { id: 4, pos: Vec3::new(1.0, 0.0, 0.0), state: &nobody },
            ]
            .into_iter()
        };
        assert_eq!(recipients(&cfg, &from, VoiceTarget::Radio, list()), vec![(2, 255)]);
        assert_eq!(recipients(&cfg, &from, VoiceTarget::Call, list()), vec![(3, 255)]);
        // Sans canal, rien n'est relayé, même si le client prétend parler à la radio.
        let alone = Listener { id: 4, pos: Vec3::default(), state: &nobody };
        assert!(recipients(&cfg, &alone, VoiceTarget::Radio, list()).is_empty());
        assert_eq!(can_speak(&cfg, &nobody, false, VoiceTarget::Radio), Err(Silenced::NoRadio));
        assert_eq!(can_speak(&cfg, &nobody, false, VoiceTarget::Call), Err(Silenced::NoCall));
        assert_eq!(can_speak(&cfg, &me, true, VoiceTarget::Proximity), Err(Silenced::Dead));
        let muted = VoiceState { muted: true, ..me.clone() };
        assert_eq!(can_speak(&cfg, &muted, false, VoiceTarget::Proximity), Err(Silenced::Muted));
    }

    #[test]
    fn calls_lifecycle() {
        let mut calls = Calls::default();
        assert!(calls.start(&[1, 1], 8).is_err());
        assert!(calls.start(&[1, 2, 3], 2).is_err());
        let (a, ended) = calls.start(&[1, 2, 3], 8).unwrap();
        assert!(ended.is_empty());
        assert_eq!(calls.call_of(2), Some(a));
        // 1 et 2 partent dans un autre appel : le premier n'a plus que 3, il se termine.
        let (b, ended) = calls.start(&[1, 2], 8).unwrap();
        assert_ne!(a, b);
        assert_eq!(ended, vec![(a, vec![3])]);
        assert_eq!(calls.call_of(3), None);
        // Un raccroche : l'autre est prévenu.
        assert_eq!(calls.leave(1), Some((b, vec![2])));
        assert_eq!(calls.call_of(2), None);
        assert_eq!(calls.leave(2), None);
    }

    #[test]
    fn sanitize_fixes_bad_config() {
        let mut cfg = VoiceConfig { ranges: vec![f32::NAN, -1.0, 5000.0], default_level: 9, ..Default::default() };
        assert!(!cfg.sanitize().is_empty());
        assert_eq!(cfg.ranges, vec![MAX_RANGE]);
        assert_eq!(cfg.default_level, 0);
        assert_eq!(gain(0.0, 8.0), 255);
        assert_eq!(gain(100.0, 8.0), 64);
    }
}
