use anyhow::{anyhow, bail, Context, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, Sample, SampleFormat, SampleRate, SizedSample, Stream, StreamConfig};
use ringbuf::{traits::Consumer, HeapCons};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;

#[derive(Debug, Clone)]
pub struct DeviceInfo {
    pub host: String,
    pub name: String,
    pub is_default: bool,
}

pub fn list_output_devices() -> Vec<DeviceInfo> {
    let host = cpal::default_host();
    let default_name = host.default_output_device().and_then(|d| d.name().ok());
    let mut out = Vec::new();
    if let Ok(devices) = host.output_devices() {
        for d in devices {
            if let Ok(name) = d.name() {
                let is_default = default_name.as_deref() == Some(name.as_str());
                out.push(DeviceInfo { host: host.id().name().to_string(), name, is_default });
            }
        }
    }
    out
}

pub fn default_device_name() -> Option<String> {
    cpal::default_host().default_output_device().and_then(|d| d.name().ok())
}

pub fn find_device(name: Option<&str>) -> Result<cpal::Device> {
    let host = cpal::default_host();
    match name {
        None => host
            .default_output_device()
            .ok_or_else(|| anyhow!("no default audio output device")),
        Some(n) => host
            .output_devices()?
            .find(|d| d.name().map(|x| x == n).unwrap_or(false))
            .ok_or_else(|| anyhow!("audio device not found: {n}")),
    }
}

#[derive(Debug, Clone)]
pub struct Range {
    pub channels: u16,
    pub min_rate: u32,
    pub max_rate: u32,
    pub format: SampleFormat,
}

/// What a device can do, copied out of cpal so it can be shared across threads.
#[derive(Debug, Clone)]
pub struct OutputCaps {
    pub ranges: Vec<Range>,
    pub default_rate: u32,
    pub default_channels: u16,
    pub default_format: SampleFormat,
}

impl OutputCaps {
    pub fn query(device: &cpal::Device) -> Result<Self> {
        let mut ranges = Vec::new();
        for r in device.supported_output_configs().context("querying device formats")? {
            ranges.push(Range {
                channels: r.channels(),
                min_rate: r.min_sample_rate().0,
                max_rate: r.max_sample_rate().0,
                format: r.sample_format(),
            });
        }
        let def = device.default_output_config().context("querying default format")?;
        Ok(Self {
            ranges,
            default_rate: def.sample_rate().0,
            default_channels: def.channels(),
            default_format: def.sample_format(),
        })
    }

    fn usable(f: SampleFormat) -> bool {
        matches!(f, SampleFormat::F32 | SampleFormat::I32 | SampleFormat::I16)
    }

    pub fn supports(&self, rate: u32, channels: u16) -> bool {
        self.best_format(rate, channels).is_some()
    }

    fn best_format(&self, rate: u32, channels: u16) -> Option<SampleFormat> {
        let mut best: Option<(u8, SampleFormat)> = None;
        for r in &self.ranges {
            if r.channels != channels || rate < r.min_rate || rate > r.max_rate {
                continue;
            }
            let score = match r.format {
                SampleFormat::F32 | SampleFormat::I32 => 3,
                SampleFormat::I16 => 1,
                _ => continue,
            };
            if best.map_or(true, |(s, _)| score > s) {
                best = Some((score, r.format));
            }
        }
        best.map(|(_, f)| f)
    }
}

#[derive(Debug, Clone)]
pub struct OutFormat {
    pub device_name: String,
    pub rate: u32,
    pub channels: u16,
    pub format: SampleFormat,
    /// WASAPI exclusive mode (bypasses the system mixer).
    pub exclusive: bool,
    /// Bits actually sent to the device in exclusive mode.
    pub out_bits: Option<u16>,
}

/// Pick the stream format for a source: its own rate/channels if the device
/// has them, else the same rate in stereo, else the device default.
pub fn select_format(caps: &OutputCaps, rate: u32, channels: u16) -> (u32, u16, SampleFormat) {
    if let Some(f) = caps.best_format(rate, channels) {
        return (rate, channels, f);
    }
    if channels != 2 {
        if let Some(f) = caps.best_format(rate, 2) {
            return (rate, 2, f);
        }
    }
    let fmt = if OutputCaps::usable(caps.default_format) {
        caps.default_format
    } else {
        SampleFormat::F32
    };
    (caps.default_rate, caps.default_channels, fmt)
}

/// State shared between the engine thread and the realtime callback.
pub struct Shared {
    pub played_samples: AtomicU64,
    pub paused: AtomicBool,
    pub flush: AtomicBool,
    pub volume_bits: AtomicU32,
    pub underruns: AtomicU32,
    /// Set by the stream error callback (device unplugged, Bluetooth dropped, ...).
    pub failed: AtomicBool,
    /// Add TPDF dither when converting to integer output (set whenever the signal
    /// was processed or the bit depth is being reduced).
    pub dither: AtomicBool,
}

impl Shared {
    pub fn new(volume: f32, paused: bool) -> Self {
        Self {
            played_samples: AtomicU64::new(0),
            paused: AtomicBool::new(paused),
            flush: AtomicBool::new(false),
            volume_bits: AtomicU32::new(volume.to_bits()),
            underruns: AtomicU32::new(0),
            failed: AtomicBool::new(false),
            dither: AtomicBool::new(false),
        }
    }
}

pub fn open_stream(
    device: &cpal::Device,
    fmt: &OutFormat,
    cons: HeapCons<f32>,
    shared: Arc<Shared>,
) -> Result<Stream> {
    let config = StreamConfig {
        channels: fmt.channels,
        sample_rate: SampleRate(fmt.rate),
        buffer_size: cpal::BufferSize::Default,
    };
    crate::meter::set_rate(fmt.rate);
    match fmt.format {
        SampleFormat::F32 => build::<f32>(device, &config, cons, shared),
        SampleFormat::I32 => build::<i32>(device, &config, cons, shared),
        SampleFormat::I16 => build::<i16>(device, &config, cons, shared),
        other => bail!("unsupported device sample format: {other:?}"),
    }
}

fn build<T>(
    device: &cpal::Device,
    config: &StreamConfig,
    mut cons: HeapCons<f32>,
    shared: Arc<Shared>,
) -> Result<Stream>
where
    T: SizedSample + FromSample<f32> + Send + 'static,
{
    let shared_err = shared.clone();
    let meter_ch = config.channels as usize;
    let stream = device.build_output_stream(
        config,
        move |data: &mut [T], _: &cpal::OutputCallbackInfo| {
            if shared.flush.swap(false, Ordering::AcqRel) {
                cons.clear();
                shared.played_samples.store(0, Ordering::Release);
            }
            if shared.paused.load(Ordering::Relaxed) {
                for s in data.iter_mut() {
                    *s = T::EQUILIBRIUM;
                }
                return;
            }
            let vol = f32::from_bits(shared.volume_bits.load(Ordering::Relaxed));
            let mut got = 0u64;
            let mut missed = false;
            let mut mw = crate::meter::Writer::new(meter_ch);
            for s in data.iter_mut() {
                match cons.try_pop() {
                    Some(v) => {
                        mw.push(v);
                        *s = T::from_sample(v * vol);
                        got += 1;
                    }
                    None => {
                        *s = T::EQUILIBRIUM;
                        missed = true;
                    }
                }
            }
            mw.finish();
            shared.played_samples.fetch_add(got, Ordering::AcqRel);
            if missed && got > 0 {
                shared.underruns.fetch_add(1, Ordering::Relaxed);
            }
        },
        move |e| {
            eprintln!("audio stream error: {e}");
            shared_err.failed.store(true, Ordering::Release);
        },
        None,
    )?;
    stream.play()?;
    Ok(stream)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caps() -> OutputCaps {
        OutputCaps {
            ranges: vec![
                Range { channels: 2, min_rate: 44100, max_rate: 192000, format: SampleFormat::I32 },
                Range { channels: 2, min_rate: 44100, max_rate: 48000, format: SampleFormat::I16 },
            ],
            default_rate: 48000,
            default_channels: 2,
            default_format: SampleFormat::I16,
        }
    }

    #[test]
    fn picks_native_rate_and_best_format() {
        let c = caps();
        assert_eq!(select_format(&c, 96000, 2), (96000, 2, SampleFormat::I32));
        assert!(c.supports(44100, 2));
        assert!(!c.supports(352800, 2));
    }

    #[test]
    fn mono_falls_back_to_stereo_then_default() {
        let c = caps();
        assert_eq!(select_format(&c, 44100, 1), (44100, 2, SampleFormat::I32));
        assert_eq!(select_format(&c, 352800, 2), (48000, 2, SampleFormat::I16));
    }
}
