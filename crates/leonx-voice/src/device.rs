//! Micro et haut-parleurs (cpal : WASAPI sous Windows).
//!
//! Les flux audio vivent dans leur propre thread (certains systèmes ne
//! permettent pas de les déplacer). Les fonctions de rappel du système ne
//! font que copier dans des files bornées : jamais de calcul lourd, jamais
//! d'attente, sinon le son craque. L'encodage et le décodage se font
//! ailleurs, toutes les 20 ms.

use crate::resample::{to_mono, Resampler};
use crate::SAMPLE_RATE;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, Sample, SampleFormat, SizedSample, StreamConfig};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};

/// Son du micro gardé au plus (500 ms) si personne ne le lit.
const MAX_CAPTURED: usize = SAMPLE_RATE as usize / 2;
/// Son à jouer en attente au plus (200 ms) : au-delà, la latence grossirait.
const MAX_QUEUED_MS: usize = 200;

/// Noms des périphériques (entrées, sorties).
pub fn list() -> (Vec<String>, Vec<String>) {
    let host = cpal::default_host();
    let names = |devs: Result<Vec<cpal::Device>, cpal::Error>| -> Vec<String> {
        devs.map(|d| d.iter().filter_map(|d| d.description().ok().map(|x| x.name().to_string())).collect())
            .unwrap_or_default()
    };
    let inputs = names(host.input_devices().map(|d| d.collect()));
    let outputs = names(host.output_devices().map(|d| d.collect()));
    (inputs, outputs)
}

/// Périphérique ouvert.
#[derive(Debug, Clone)]
pub struct DeviceInfo {
    pub name: String,
    pub sample_rate: u32,
    pub channels: u16,
}

struct Shared {
    captured: Mutex<VecDeque<f32>>,
    /// Son à jouer, à la fréquence du haut-parleur, stéréo (gauche, droite).
    playback: Mutex<VecDeque<[f32; 2]>>,
    /// Erreurs signalées par le système (périphérique débranché…).
    errors: AtomicU64,
    underruns: AtomicU64,
}

/// Micro et haut-parleur ouverts ; fermés quand cette valeur est libérée.
pub struct Devices {
    shared: Arc<Shared>,
    stop: Option<mpsc::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
    pub input: Option<DeviceInfo>,
    pub output: Option<DeviceInfo>,
    /// Périphérique qui n'a pas pu s'ouvrir (l'autre marche).
    pub warnings: Vec<String>,
    out_resampler: Mutex<[Resampler; 2]>,
    out_rate: u32,
}

impl Devices {
    /// Ouvre le micro et/ou le haut-parleur par défaut. Il suffit que l'un
    /// des deux s'ouvre (sans micro, on écoute quand même) ; les problèmes
    /// de l'autre sont dans `warnings`.
    pub fn open(input: bool, output: bool) -> Result<Devices, String> {
        let shared = Arc::new(Shared {
            captured: Mutex::new(VecDeque::new()),
            playback: Mutex::new(VecDeque::new()),
            errors: AtomicU64::new(0),
            underruns: AtomicU64::new(0),
        });
        let (ready_tx, ready_rx) = mpsc::channel();
        let (stop_tx, stop_rx) = mpsc::channel::<()>();
        let sh = shared.clone();
        let thread = std::thread::Builder::new()
            .name("leonx-audio".into())
            .spawn(move || {
                let host = cpal::default_host();
                let mut streams = Vec::new();
                let mut infos = (None, None);
                let mut warnings = Vec::new();
                if input {
                    match open_input(&host, sh.clone()) {
                        Ok((s, info)) => {
                            streams.push(s);
                            infos.0 = Some(info);
                        }
                        Err(e) => warnings.push(format!("micro : {e}")),
                    }
                }
                if output {
                    match open_output(&host, sh.clone()) {
                        Ok((s, info)) => {
                            streams.push(s);
                            infos.1 = Some(info);
                        }
                        Err(e) => warnings.push(format!("haut-parleur : {e}")),
                    }
                }
                let failed = streams.is_empty();
                let result = if failed { Err(warnings.join(" ; ")) } else { Ok((infos, warnings)) };
                let _ = ready_tx.send(result);
                if failed {
                    return;
                }
                // Les flux restent ouverts jusqu'à l'arrêt.
                let _ = stop_rx.recv();
                drop(streams);
            })
            .map_err(|e| e.to_string())?;
        let ((input, output), warnings) = ready_rx.recv().map_err(|_| "thread audio arrêté".to_string())??;
        let out_rate = output.as_ref().map(|o: &DeviceInfo| o.sample_rate).unwrap_or(SAMPLE_RATE);
        Ok(Devices {
            shared,
            stop: Some(stop_tx),
            thread: Some(thread),
            input,
            output,
            warnings,
            out_resampler: Mutex::new([Resampler::new(SAMPLE_RATE, out_rate), Resampler::new(SAMPLE_RATE, out_rate)]),
            out_rate,
        })
    }

    /// Son capté depuis le dernier appel (mono, 48 kHz).
    pub fn take_captured(&self) -> Vec<f32> {
        self.shared.captured.lock().unwrap().drain(..).collect()
    }

    /// Ajoute 20 ms de son (stéréo entrelacée, 48 kHz) à jouer.
    pub fn play(&self, frame: &[f32]) {
        if self.output.is_none() {
            return;
        }
        let left: Vec<f32> = frame.iter().step_by(2).copied().collect();
        let right: Vec<f32> = frame.iter().skip(1).step_by(2).copied().collect();
        let (mut l, mut r) = (Vec::with_capacity(left.len() * 2), Vec::with_capacity(right.len() * 2));
        {
            let mut rs = self.out_resampler.lock().unwrap();
            rs[0].process(&left, &mut l);
            rs[1].process(&right, &mut r);
        }
        let converted = l.into_iter().zip(r).map(|(l, r)| [l, r]);
        let max = self.out_rate as usize * MAX_QUEUED_MS / 1000;
        let mut q = self.shared.playback.lock().unwrap();
        q.extend(converted);
        if q.len() > max {
            let excess = q.len() - max;
            q.drain(..excess);
        }
    }

    /// Son en attente de lecture, en millisecondes.
    pub fn queued_ms(&self) -> usize {
        self.shared.playback.lock().unwrap().len() * 1000 / self.out_rate.max(1) as usize
    }

    /// (erreurs du système, trous de lecture).
    pub fn problems(&self) -> (u64, u64) {
        (self.shared.errors.load(Ordering::Relaxed), self.shared.underruns.load(Ordering::Relaxed))
    }
}

impl Drop for Devices {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn device_name(d: &cpal::Device) -> String {
    d.description().map(|x| x.name().to_string()).unwrap_or_else(|_| "?".into())
}

fn open_input(host: &cpal::Host, sh: Arc<Shared>) -> Result<(cpal::Stream, DeviceInfo), String> {
    let device = host.default_input_device().ok_or("aucun micro")?;
    let supported = device.default_input_config().map_err(|e| e.to_string())?;
    let config = supported.config();
    let info = DeviceInfo { name: device_name(&device), sample_rate: config.sample_rate, channels: config.channels };
    let stream = match supported.sample_format() {
        SampleFormat::F32 => build_input::<f32>(&device, &config, sh),
        SampleFormat::I16 => build_input::<i16>(&device, &config, sh),
        SampleFormat::I32 => build_input::<i32>(&device, &config, sh),
        SampleFormat::U16 => build_input::<u16>(&device, &config, sh),
        other => return Err(format!("format {other:?} non pris en charge")),
    }?;
    stream.play().map_err(|e| e.to_string())?;
    Ok((stream, info))
}

fn build_input<T>(device: &cpal::Device, config: &StreamConfig, sh: Arc<Shared>) -> Result<cpal::Stream, String>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    let channels = config.channels as usize;
    let mut resampler = Resampler::new(config.sample_rate, SAMPLE_RATE);
    let (mut raw, mut mono, mut out) = (Vec::new(), Vec::new(), Vec::new());
    let errors = sh.clone();
    device
        .build_input_stream(
            config.clone(),
            move |data: &[T], _: &_| {
                raw.clear();
                raw.extend(data.iter().map(|s| f32::from_sample(*s)));
                mono.clear();
                to_mono(&raw, channels, &mut mono);
                out.clear();
                resampler.process(&mono, &mut out);
                // try_lock : ne jamais bloquer le thread audio du système.
                if let Ok(mut q) = sh.captured.try_lock() {
                    q.extend(out.iter().copied());
                    if q.len() > MAX_CAPTURED {
                        let excess = q.len() - MAX_CAPTURED;
                        q.drain(..excess);
                    }
                }
            },
            move |_| {
                errors.errors.fetch_add(1, Ordering::Relaxed);
            },
            None,
        )
        .map_err(|e| e.to_string())
}

fn open_output(host: &cpal::Host, sh: Arc<Shared>) -> Result<(cpal::Stream, DeviceInfo), String> {
    let device = host.default_output_device().ok_or("aucune sortie audio")?;
    let supported = device.default_output_config().map_err(|e| e.to_string())?;
    let config = supported.config();
    let info = DeviceInfo { name: device_name(&device), sample_rate: config.sample_rate, channels: config.channels };
    let stream = match supported.sample_format() {
        SampleFormat::F32 => build_output::<f32>(&device, &config, sh),
        SampleFormat::I16 => build_output::<i16>(&device, &config, sh),
        SampleFormat::I32 => build_output::<i32>(&device, &config, sh),
        SampleFormat::U16 => build_output::<u16>(&device, &config, sh),
        other => return Err(format!("format {other:?} non pris en charge")),
    }?;
    stream.play().map_err(|e| e.to_string())?;
    Ok((stream, info))
}

fn build_output<T>(device: &cpal::Device, config: &StreamConfig, sh: Arc<Shared>) -> Result<cpal::Stream, String>
where
    T: SizedSample + FromSample<f32>,
{
    let channels = config.channels as usize;
    let errors = sh.clone();
    device
        .build_output_stream(
            config.clone(),
            move |data: &mut [T], _: &_| {
                let mut q = sh.playback.try_lock().ok();
                let mut short = false;
                for frame in data.chunks_mut(channels.max(1)) {
                    let [l, r] = match q.as_mut().and_then(|q| q.pop_front()) {
                        Some(s) => s,
                        None => {
                            short = true;
                            [0.0, 0.0]
                        }
                    };
                    // Mono : les deux mélangés ; stéréo et plus : gauche et
                    // droite sur les deux premiers canaux.
                    for (c, x) in frame.iter_mut().enumerate() {
                        *x = T::from_sample(match (channels, c) {
                            (1, _) => (l + r) / 2.0,
                            (_, 0) => l,
                            (_, 1) => r,
                            _ => 0.0,
                        });
                    }
                }
                if short && q.as_ref().is_some_and(|q| q.is_empty()) {
                    sh.underruns.fetch_add(1, Ordering::Relaxed);
                }
            },
            move |_| {
                errors.errors.fetch_add(1, Ordering::Relaxed);
            },
            None,
        )
        .map_err(|e| e.to_string())
}
