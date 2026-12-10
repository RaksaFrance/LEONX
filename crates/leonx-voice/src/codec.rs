//! Opus (implémentation en Rust pur : pas de libopus, pas de C).
//!
//! Le décodeur reçoit des données venues d'autres joueurs (relayées par le
//! serveur sans être décodées) : il doit résister à n'importe quoi. Une
//! erreur ou même une panique du codec est rattrapée : la trame est perdue,
//! le décodeur est réinitialisé, le jeu continue.

use crate::{FRAME, MAX_PACKET, SAMPLE_RATE};
use opus_pure::{Application, OpusDecoder, OpusEncoder};
use std::panic::{catch_unwind, AssertUnwindSafe};

/// Débit par défaut : 24 kb/s, la plage conseillée pour la voix mono.
pub const DEFAULT_BITRATE: i32 = 24_000;

pub struct Encoder {
    inner: OpusEncoder,
    buf: Vec<u8>,
}

impl Encoder {
    pub fn new(bitrate: i32) -> Self {
        let mut inner = OpusEncoder::new(SAMPLE_RATE as i32, 1, Application::Voip).expect("paramètres Opus valides");
        inner.bitrate_bps = bitrate.clamp(6_000, 64_000);
        // FEC : chaque paquet porte une copie à bas débit du précédent, ce
        // qui reconstitue une trame perdue bien mieux que le masquage seul.
        inner.use_inband_fec = true;
        inner.packet_loss_perc = 10;
        // 5 sur 10 : qualité quasi identique pour la voix, bien moins de calcul.
        inner.complexity = 5;
        // Budget d'octets = taille maximale acceptée par le serveur.
        Self { inner, buf: vec![0; MAX_PACKET] }
    }

    /// Encode une trame de 20 ms (960 échantillons à 48 kHz).
    pub fn encode(&mut self, frame: &[f32]) -> Option<Vec<u8>> {
        if frame.len() != FRAME {
            return None;
        }
        let buf = &mut self.buf;
        let inner = &mut self.inner;
        match catch_unwind(AssertUnwindSafe(|| inner.encode(frame, FRAME, buf))) {
            Ok(Ok(n)) if n > 0 => Some(self.buf[..n].to_vec()),
            Ok(_) => None,
            Err(_) => {
                self.reset();
                None
            }
        }
    }

    /// Nouveau départ (début d'une prise de parole).
    pub fn reset(&mut self) {
        let _ = self.inner.reset_state();
    }

    pub fn set_bitrate(&mut self, bitrate: i32) {
        self.inner.bitrate_bps = bitrate.clamp(6_000, 64_000);
    }
}

pub struct Decoder {
    inner: OpusDecoder,
    /// Trames refusées (données invalides ou codec en erreur).
    pub failures: u64,
}

impl Default for Decoder {
    fn default() -> Self {
        Self::new()
    }
}

impl Decoder {
    pub fn new() -> Self {
        Self { inner: OpusDecoder::new(SAMPLE_RATE as i32, 1).expect("paramètres Opus valides"), failures: 0 }
    }

    /// Décode un paquet. Faux (et `out` à zéro) si le paquet est invalide.
    pub fn decode(&mut self, packet: &[u8], out: &mut [f32]) -> bool {
        self.run(out, |d, out| d.decode(packet, FRAME, out))
    }

    /// Trame perdue sans rien pour la remplacer : masquage (le codec prolonge
    /// le son de façon naturelle au lieu d'un trou).
    pub fn conceal(&mut self, out: &mut [f32]) -> bool {
        self.run(out, |d, out| d.decode(&[], FRAME, out))
    }

    /// Trame perdue, mais la suivante est là : reconstruction par sa FEC.
    pub fn recover(&mut self, next: &[u8], out: &mut [f32]) -> bool {
        self.run(out, |d, out| d.decode_fec(next, FRAME, out))
    }

    fn run(&mut self, out: &mut [f32], f: impl FnOnce(&mut OpusDecoder, &mut [f32]) -> opus_pure::Result<usize>) -> bool {
        let out = &mut out[..FRAME];
        let inner = &mut self.inner;
        let ok = match catch_unwind(AssertUnwindSafe(|| f(inner, &mut *out))) {
            Ok(Ok(n)) => n == FRAME,
            Ok(Err(_)) => false,
            Err(_) => {
                let _ = self.inner.reset_state();
                false
            }
        };
        if ok {
            // Un paquet forgé ne doit pas pouvoir produire NaN ou un son à
            // détruire les oreilles.
            for s in out.iter_mut() {
                *s = if s.is_finite() { s.clamp(-2.0, 2.0) } else { 0.0 };
            }
        } else {
            self.failures += 1;
            out.fill(0.0);
        }
        ok
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tone;

    #[test]
    fn roundtrip_keeps_the_signal() {
        let mut enc = Encoder::new(DEFAULT_BITRATE);
        let mut dec = Decoder::new();
        let mut out = vec![0.0; FRAME];
        let mut phase = 0.0;
        let mut energy = 0.0;
        let mut sizes = Vec::new();
        for i in 0..50 {
            let frame = tone(&mut phase, 440.0, 0.3, FRAME);
            let p = enc.encode(&frame).expect("encodé");
            assert!(p.len() <= MAX_PACKET);
            sizes.push(p.len());
            assert!(dec.decode(&p, &mut out));
            if i > 10 {
                energy += out.iter().map(|s| s * s).sum::<f32>();
            }
        }
        let rms = (energy / (39.0 * FRAME as f32)).sqrt();
        assert!(rms > 0.1 && rms < 0.4, "rms {rms}");
        // ~24 kb/s : une soixantaine d'octets par trame de 20 ms.
        let avg = sizes.iter().sum::<usize>() / sizes.len();
        assert!((20..=160).contains(&avg), "taille moyenne {avg}");
        // Masquage et FEC produisent une trame complète.
        assert!(dec.conceal(&mut out));
        let p = enc.encode(&tone(&mut phase, 440.0, 0.3, FRAME)).unwrap();
        assert!(dec.recover(&p, &mut out));
    }

    /// Paquets forgés (un client modifié peut envoyer n'importe quoi) :
    /// jamais de panique, jamais de NaN.
    #[test]
    fn garbage_never_crashes() {
        let mut dec = Decoder::new();
        let mut out = vec![0.0; FRAME];
        let mut x: u32 = 0x1234_5678;
        for n in 0..3000 {
            let len = 1 + (n % MAX_PACKET);
            let packet: Vec<u8> = (0..len)
                .map(|_| {
                    x ^= x << 13;
                    x ^= x >> 17;
                    x ^= x << 5;
                    x as u8
                })
                .collect();
            dec.decode(&packet, &mut out);
            assert!(out.iter().all(|s| s.is_finite() && s.abs() <= 2.0));
        }
        dec.decode(&[], &mut out);
    }
}
