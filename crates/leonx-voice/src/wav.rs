//! Fichiers WAV (PCM 16 bits ou flottant 32 bits) : enregistrer ce qu'on
//! entend, envoyer un fichier comme si on parlait. Outils de test.

use crate::resample::{to_mono, Resampler};
use crate::SAMPLE_RATE;
use std::io::{self, Write};
use std::path::Path;

/// Écrit des échantillons 48 kHz (entrelacés si `channels` > 1) en WAV PCM 16 bits.
pub fn write(path: &Path, samples: &[f32], channels: u16) -> io::Result<()> {
    let channels = channels.max(1);
    let data_len = (samples.len() * 2) as u32;
    let mut out = Vec::with_capacity(44 + samples.len() * 2);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&SAMPLE_RATE.to_le_bytes());
    out.extend_from_slice(&(SAMPLE_RATE * 2 * channels as u32).to_le_bytes());
    out.extend_from_slice(&(2 * channels).to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    for s in samples {
        out.extend_from_slice(&((s.clamp(-1.0, 1.0) * 32767.0) as i16).to_le_bytes());
    }
    std::fs::File::create(path)?.write_all(&out)
}

/// Lit un WAV (PCM 16 bits ou flottant 32 bits, toute fréquence, tout nombre
/// de canaux) et le convertit en mono 48 kHz. `max_secs` : au-delà, refusé.
pub fn read(path: &Path, max_secs: u32) -> Result<Vec<f32>, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if bytes.len() < 12 || &bytes[..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err("pas un fichier WAV".into());
    }
    let (mut fmt, mut data) = (None, None);
    let mut at = 12;
    while at + 8 <= bytes.len() {
        let id = &bytes[at..at + 4];
        let len = u32::from_le_bytes(bytes[at + 4..at + 8].try_into().unwrap()) as usize;
        let body = &bytes[at + 8..(at + 8).saturating_add(len).min(bytes.len())];
        match id {
            b"fmt " if body.len() >= 16 => fmt = Some(body),
            b"data" => data = Some(body),
            _ => {}
        }
        at = at + 8 + len + (len & 1);
    }
    let (fmt, data) = fmt.zip(data).ok_or("WAV incomplet (fmt ou data manquant)")?;
    let u16_at = |i: usize| u16::from_le_bytes([fmt[i], fmt[i + 1]]);
    let (format, channels, bits) = (u16_at(0), u16_at(2) as usize, u16_at(14));
    let rate = u32::from_le_bytes(fmt[4..8].try_into().unwrap());
    if channels == 0 || !(8_000..=192_000).contains(&rate) {
        return Err("WAV : canaux ou fréquence invalides".into());
    }
    let interleaved: Vec<f32> = match (format, bits) {
        (1, 16) => data.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]]) as f32 / 32768.0).collect(),
        (3, 32) => data.chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])).collect(),
        _ => return Err("WAV : seuls le PCM 16 bits et le flottant 32 bits sont lus".into()),
    };
    if interleaved.len() / channels > (rate * max_secs) as usize {
        return Err(format!("WAV trop long ({max_secs} s au plus)"));
    }
    let mut mono = Vec::new();
    to_mono(&interleaved, channels, &mut mono);
    let mut out = Vec::new();
    Resampler::new(rate, SAMPLE_RATE).process(&mono, &mut out);
    Ok(out.into_iter().map(|s| if s.is_finite() { s.clamp(-1.0, 1.0) } else { 0.0 }).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_then_read() {
        let path = std::env::temp_dir().join(format!("leonx-voice-test-{}.wav", std::process::id()));
        let samples: Vec<f32> = (0..4800).map(|i| (i as f32 * 0.05).sin() * 0.5).collect();
        write(&path, &samples, 1).unwrap();
        let back = read(&path, 10).unwrap();
        std::fs::remove_file(&path).ok();
        assert_eq!(back.len(), samples.len());
        assert!(back.iter().zip(&samples).all(|(a, b)| (a - b).abs() < 0.001));
        assert!(read(Path::new("introuvable.wav"), 10).is_err());
    }
}
