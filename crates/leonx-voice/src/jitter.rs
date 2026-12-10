//! Tampon de gigue : remet dans l'ordre les trames d'un orateur et les rend
//! au rythme de la lecture (une toutes les 20 ms), quels que soient les
//! retards et les pertes du réseau.
//!
//! - Au début d'une prise de parole, on attend `target` trames (60 ms par
//!   défaut) avant de jouer : de quoi absorber la gigue.
//! - Trame manquante : FEC si la suivante est là, sinon masquage.
//! - Plus rien pendant `MAX_CONCEAL` trames : fin de la prise de parole.
//! - Tampon trop plein (horloges qui dérivent, rafale) : les plus vieilles
//!   trames sont jetées pour revenir à `target`, la latence ne grossit pas.

use std::collections::BTreeMap;

/// Trames masquées au plus avant de considérer que l'orateur s'est tu.
pub const MAX_CONCEAL: u32 = 3;
/// Écart de numéros au-delà duquel l'orateur a redémarré (reconnexion).
const RESYNC: u32 = 1000;

/// Ce qu'il faut jouer pour les 20 ms suivantes.
#[derive(Debug, PartialEq, Eq)]
pub enum Pull<T = Vec<u8>> {
    Packet(T),
    /// Trame perdue ; reconstruire avec la FEC de ce paquet (le suivant).
    Recover(T),
    /// Trame perdue, rien pour la reconstruire : masquage.
    Conceal,
    /// Rien à jouer.
    Silence,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct JitterStats {
    pub received: u64,
    pub played: u64,
    pub recovered: u64,
    pub concealed: u64,
    /// Arrivées après leur tour (déjà jouées ou masquées).
    pub late: u64,
    /// Jetées : en double, ou tampon trop plein.
    pub dropped: u64,
}

pub struct JitterBuffer<T = Vec<u8>> {
    /// Numéro → paquet. Les numéros sont rangés relativement à `next`.
    packets: BTreeMap<u32, T>,
    /// Prochaine trame à jouer ; hors lecture, plancher (rien d'avant ne
    /// sera plus joué). None : rien encore joué.
    next: Option<u32>,
    playing: bool,
    /// Tirages à vide depuis le dernier paquet (en lecture), ou attente
    /// avant de démarrer.
    misses: u32,
    waited: u32,
    target: usize,
    max: usize,
    pub stats: JitterStats,
}

impl<T: Clone> JitterBuffer<T> {
    /// `target` : trames tamponnées avant de jouer ; `max` : au-delà, on jette.
    pub fn new(target: usize, max: usize) -> Self {
        let target = target.max(1);
        Self {
            packets: BTreeMap::new(),
            next: None,
            playing: false,
            misses: 0,
            waited: 0,
            target,
            max: max.max(target + 1),
            stats: JitterStats::default(),
        }
    }

    pub fn push(&mut self, seq: u32, packet: T) {
        self.stats.received += 1;
        match self.next.map(|n| seq.wrapping_sub(n) as i32 as i64) {
            Some(off) if off.unsigned_abs() > RESYNC as u64 => {
                // L'orateur a redémarré : on repart de zéro.
                self.packets.clear();
                self.next = None;
                self.playing = false;
            }
            Some(off) if off < 0 => {
                self.stats.late += 1;
                return;
            }
            _ => {}
        }
        if self.packets.contains_key(&seq) {
            self.stats.dropped += 1;
            return;
        }
        self.packets.insert(seq, packet);
        self.trim();
    }

    /// Trames en attente, dans l'ordre de lecture.
    fn ordered(&self) -> Vec<u32> {
        let Some(first) = self.packets.keys().next() else { return Vec::new() };
        let n = self.next.unwrap_or(first.wrapping_sub(RESYNC));
        let mut v: Vec<u32> = self.packets.keys().copied().collect();
        v.sort_by_key(|s| s.wrapping_sub(n));
        v
    }

    fn trim(&mut self) {
        if self.packets.len() <= self.max {
            return;
        }
        let order = self.ordered();
        let excess = self.packets.len() - self.target;
        for seq in &order[..excess] {
            self.packets.remove(seq);
            self.stats.dropped += 1;
        }
        self.next = order.get(excess).copied();
    }

    /// Les 20 ms suivantes.
    pub fn pull(&mut self) -> Pull<T> {
        if !self.playing {
            if self.packets.is_empty() {
                return Pull::Silence;
            }
            // Démarre quand le tampon est assez rempli, ou après avoir
            // attendu aussi longtemps (prise de parole très courte).
            self.waited += 1;
            if self.packets.len() < self.target && (self.waited as usize) < self.target {
                return Pull::Silence;
            }
            self.playing = true;
            self.waited = 0;
            self.misses = 0;
            self.next = self.ordered().first().copied();
        }
        let n = self.next.expect("en lecture : prochaine trame connue");
        if let Some(p) = self.packets.remove(&n) {
            self.next = Some(n.wrapping_add(1));
            self.misses = 0;
            self.stats.played += 1;
            return Pull::Packet(p);
        }
        if self.packets.is_empty() {
            self.misses += 1;
            if self.misses > MAX_CONCEAL {
                // Fin de la prise de parole. Les trames masquées n'ont jamais
                // existé : la suivante reprend juste après la dernière reçue
                // (sinon ses premières trames passeraient pour « en retard »).
                self.playing = false;
                self.next = Some(n.wrapping_sub(MAX_CONCEAL));
                return Pull::Silence;
            }
        }
        self.next = Some(n.wrapping_add(1));
        self.stats.concealed += 1;
        match self.packets.get(&n.wrapping_add(1)) {
            Some(p) => {
                self.stats.recovered += 1;
                self.stats.concealed -= 1;
                Pull::Recover(p.clone())
            }
            None => Pull::Conceal,
        }
    }

    pub fn is_playing(&self) -> bool {
        self.playing
    }

    pub fn buffered(&self) -> usize {
        self.packets.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(n: u8) -> Vec<u8> {
        vec![n]
    }

    #[test]
    fn reorders_and_waits_for_target() {
        let mut j = JitterBuffer::new(3, 10);
        j.push(11, p(11));
        j.push(10, p(10));
        assert_eq!(j.pull(), Pull::Silence);
        j.push(12, p(12));
        assert_eq!(j.pull(), Pull::Packet(p(10)));
        assert_eq!(j.pull(), Pull::Packet(p(11)));
        assert_eq!(j.pull(), Pull::Packet(p(12)));
        // Arrivée en retard : jetée.
        j.push(11, p(11));
        assert_eq!(j.stats.late, 1);
    }

    #[test]
    fn recovers_conceals_then_stops() {
        let mut j = JitterBuffer::new(1, 10);
        j.push(0, p(0));
        j.push(2, p(2));
        assert_eq!(j.pull(), Pull::Packet(p(0)));
        // 1 manque, 2 est là : FEC.
        assert_eq!(j.pull(), Pull::Recover(p(2)));
        assert_eq!(j.pull(), Pull::Packet(p(2)));
        // Plus rien : masquage MAX_CONCEAL fois, puis silence.
        for _ in 0..MAX_CONCEAL {
            assert_eq!(j.pull(), Pull::Conceal);
        }
        assert_eq!(j.pull(), Pull::Silence);
        assert!(!j.is_playing());
        // La prise de parole suivante continue la numérotation : rien n'est « en retard ».
        j.push(3, p(3));
        assert_eq!(j.pull(), Pull::Packet(p(3)));
        assert_eq!(j.stats.late, 0);
        // Reprise de parole plus loin.
        for _ in 0..=MAX_CONCEAL {
            j.pull();
        }
        j.push(40, p(40));
        assert_eq!(j.pull(), Pull::Packet(p(40)));
        assert_eq!(j.stats.recovered, 1);
    }

    #[test]
    fn overflow_keeps_latency_bounded_and_wraps() {
        let mut j = JitterBuffer::new(2, 5);
        let start = u32::MAX - 3;
        for i in 0..20u32 {
            j.push(start.wrapping_add(i), p(i as u8));
        }
        assert!(j.buffered() <= 5);
        // Les plus récentes sont gardées, dans l'ordre malgré le passage par 0.
        let first = match j.pull() {
            Pull::Packet(v) => v[0],
            other => panic!("{other:?}"),
        };
        assert!(first >= 15);
        assert_eq!(j.pull(), Pull::Packet(p(first + 1)));
        // Numéro très éloigné : l'orateur a redémarré.
        j.push(50_000, p(99));
        assert_eq!(j.buffered(), 1);
    }
}
