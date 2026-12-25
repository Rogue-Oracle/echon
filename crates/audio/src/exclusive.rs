//! WASAPI exclusive mode (Windows only): the program talks to the sound device
//! directly, so the device switches to the file's own sample rate and bit depth
//! and the samples reach the DAC without passing through the Windows mixer.
//!
//! On other systems, or when built without the `exclusive` feature, everything
//! here compiles to stubs that report "not available" and playback uses the
//! normal shared-mode path in `output.rs`.

use crate::output::Shared;
use anyhow::Result;
use ringbuf::HeapCons;
use std::sync::Arc;

/// The exact format negotiated with the device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExFormat {
    pub rate: u32,
    pub channels: u16,
    /// Bits per sample in memory (16, 24 or 32).
    pub container_bits: u16,
    /// Significant bits (16, 24 or 32).
    pub valid_bits: u16,
}

/// Sample rates to try for a source rate: the native rate first, then clean
/// integer multiples, then the other rate family (44.1k vs 48k).
pub fn rate_candidates(src: u32) -> Vec<u32> {
    let mut v = vec![src];
    for m in [2u32, 4, 8] {
        v.push(src.saturating_mul(m));
    }
    let fam44 = [44_100u32, 88_200, 176_400, 352_800];
    let fam48 = [48_000u32, 96_000, 192_000, 384_000];
    if src % 44_100 == 0 {
        v.extend(fam48);
    } else if src % 48_000 == 0 {
        v.extend(fam44);
    } else {
        v.extend(fam44);
        v.extend(fam48);
    }
    let mut seen = Vec::new();
    v.retain(|r| *r <= 768_000 && !seen.contains(r) && {
        seen.push(*r);
        true
    });
    v
}

/// Sample formats to try, best first: exactly the source depth, else the next
/// size up (so no bits are lost).
pub fn format_candidates(src_bits: u32) -> Vec<(u16, u16)> {
    // (container bits, valid bits)
    if src_bits > 16 {
        vec![(32, 24), (24, 24), (32, 32), (16, 16)]
    } else {
        vec![(16, 16), (32, 24), (24, 24), (32, 32)]
    }
}

#[cfg(all(windows, feature = "exclusive"))]
mod imp {
    use super::*;
    use anyhow::{anyhow, bail};
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::{channel, Sender};
    use std::thread::JoinHandle;
    use std::time::Duration;
    use windows::core::{w, Error as WinError, Interface, GUID};
    use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
    use windows::Win32::Foundation::{CloseHandle, E_FAIL, HANDLE, WAIT_OBJECT_0};
    use windows::Win32::Media::Audio::{
        eConsole, eRender, IAudioClient, IAudioRenderClient, IMMDevice, IMMDeviceEnumerator,
        MMDeviceEnumerator, AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED, AUDCLNT_SHAREMODE_EXCLUSIVE,
        AUDCLNT_STREAMFLAGS_EVENTCALLBACK, DEVICE_STATE_ACTIVE, WAVEFORMATEX,
        WAVEFORMATEXTENSIBLE, WAVEFORMATEXTENSIBLE_0,
    };
    use windows::Win32::System::Com::StructuredStorage::{PropVariantClear, PropVariantToStringAlloc};
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoTaskMemFree, CLSCTX_ALL, COINIT_MULTITHREADED,
        STGM_READ,
    };
    use windows::Win32::System::Threading::{
        AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW, CreateEventW,
        GetCurrentThread, SetThreadPriority, WaitForSingleObject, THREAD_PRIORITY_ABOVE_NORMAL,
    };

    pub const AVAILABLE: bool = true;

    fn werr(e: WinError) -> anyhow::Error {
        anyhow!("{} (0x{:08X})", e.message(), e.code().0 as u32)
    }

    /// Slightly raise the priority of the calling (decoder) thread.
    pub fn boost_thread() {
        unsafe {
            let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL);
        }
    }

    fn channel_mask(ch: u16) -> u32 {
        match ch {
            1 => 0x4,
            2 => 0x3,
            4 => 0x33,
            6 => 0x3F,
            8 => 0x63F,
            _ => 0,
        }
    }

    fn make_wfx(f: &ExFormat) -> WAVEFORMATEXTENSIBLE {
        let block = f.channels * f.container_bits / 8;
        WAVEFORMATEXTENSIBLE {
            Format: WAVEFORMATEX {
                wFormatTag: 0xFFFE, // WAVE_FORMAT_EXTENSIBLE
                nChannels: f.channels,
                nSamplesPerSec: f.rate,
                nAvgBytesPerSec: f.rate * block as u32,
                nBlockAlign: block,
                wBitsPerSample: f.container_bits,
                cbSize: 22,
            },
            Samples: WAVEFORMATEXTENSIBLE_0 { wValidBitsPerSample: f.valid_bits },
            dwChannelMask: channel_mask(f.channels),
            // KSDATAFORMAT_SUBTYPE_PCM
            SubFormat: GUID::from_u128(0x00000001_0000_0010_8000_00aa00389b71),
        }
    }

    unsafe fn friendly_name(dev: &IMMDevice) -> Option<String> {
        let store = dev.OpenPropertyStore(STGM_READ).ok()?;
        let mut var = store.GetValue(&PKEY_Device_FriendlyName).ok()?;
        let name = PropVariantToStringAlloc(&var).ok().and_then(|p| {
            let s = p.to_string().ok();
            CoTaskMemFree(Some(p.0 as *const c_void));
            s
        });
        let _ = PropVariantClear(&mut var);
        name
    }

    /// The endpoint with this friendly name, or the default one for `None`.
    unsafe fn find_endpoint(name: Option<&str>) -> windows::core::Result<IMMDevice> {
        let enumerator: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        match name {
            None => enumerator.GetDefaultAudioEndpoint(eRender, eConsole),
            Some(wanted) => {
                let coll = enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)?;
                for i in 0..coll.GetCount()? {
                    let dev = coll.Item(i)?;
                    if friendly_name(&dev).as_deref() == Some(wanted) {
                        return Ok(dev);
                    }
                }
                Err(WinError::new(E_FAIL, "audio device not found"))
            }
        }
    }

    unsafe fn is_supported(client: &IAudioClient, f: &ExFormat) -> bool {
        let wfx = make_wfx(f);
        let p = &wfx as *const WAVEFORMATEXTENSIBLE as *const WAVEFORMATEX;
        client.IsFormatSupported(AUDCLNT_SHAREMODE_EXCLUSIVE, p, None).0 == 0
    }

    /// Ask the device which exclusive-mode format to use for this source.
    pub fn negotiate(device: Option<&str>, src_rate: u32, src_ch: u16, src_bits: u32) -> Result<ExFormat> {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let dev = find_endpoint(device).map_err(werr)?;
            let client: IAudioClient = dev.Activate(CLSCTX_ALL, None).map_err(werr)?;
            let mut chans = vec![src_ch];
            if src_ch != 2 {
                chans.push(2);
            }
            for rate in rate_candidates(src_rate) {
                for &channels in &chans {
                    for (container_bits, valid_bits) in format_candidates(src_bits) {
                        let f = ExFormat { rate, channels, container_bits, valid_bits };
                        if is_supported(&client, &f) {
                            return Ok(f);
                        }
                    }
                }
            }
        }
        bail!("the device accepts none of the formats tried in exclusive mode")
    }

    pub struct ExclusiveStream {
        stop: Arc<AtomicBool>,
        handle: Option<JoinHandle<()>>,
    }

    impl Drop for ExclusiveStream {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    struct Setup {
        client: IAudioClient,
        render: IAudioRenderClient,
        event: HANDLE,
        frames: u32,
    }

    unsafe fn init_client(device: Option<&str>, f: &ExFormat, buffer_ms: u32) -> windows::core::Result<Setup> {
        let dev = find_endpoint(device)?;
        let wfx = make_wfx(f);
        let pfmt = &wfx as *const WAVEFORMATEXTENSIBLE as *const WAVEFORMATEX;

        let mut client: IAudioClient = dev.Activate(CLSCTX_ALL, None)?;
        let mut default_p: i64 = 0;
        let mut min_p: i64 = 0;
        client.GetDevicePeriod(Some(&mut default_p as *mut i64), Some(&mut min_p as *mut i64))?;
        let mut period = (buffer_ms as i64 * 10_000).max(min_p);

        let flags = AUDCLNT_STREAMFLAGS_EVENTCALLBACK;
        let mut res = client.Initialize(AUDCLNT_SHAREMODE_EXCLUSIVE, flags, period, period, pfmt, None);
        if let Err(e) = &res {
            if e.code() == AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED {
                // The device wants a buffer of whole hardware blocks: ask it how
                // many frames fit, then retry with exactly that duration.
                let frames = client.GetBufferSize()?;
                period = ((10_000_000f64 / f.rate as f64) * frames as f64 + 0.5) as i64;
                client = dev.Activate(CLSCTX_ALL, None)?;
                res = client.Initialize(AUDCLNT_SHAREMODE_EXCLUSIVE, flags, period, period, pfmt, None);
            }
        }
        res?;

        let frames = client.GetBufferSize()?;
        let event = CreateEventW(None, false, false, None)?;
        client.SetEventHandle(event)?;
        let render: IAudioRenderClient = client.GetService()?;
        Ok(Setup { client, render, event, frames })
    }

    struct Filler {
        container: u16,
        valid: u16,
        channels: usize,
        rng: u32,
    }

    impl Filler {
        fn rand(&mut self) -> f32 {
            let mut x = self.rng;
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            self.rng = x;
            (x >> 8) as f32 / 16_777_216.0
        }

        /// Fill `out` (one device buffer) from the ring. Returns samples consumed.
        fn fill(&mut self, out: &mut [u8], cons: &mut HeapCons<f32>, shared: &Shared) -> u64 {
            use ringbuf::traits::Consumer;
            if shared.flush.swap(false, Ordering::AcqRel) {
                cons.clear();
                shared.played_samples.store(0, Ordering::Release);
            }
            if shared.paused.load(Ordering::Relaxed) {
                out.fill(0);
                return 0;
            }
            let vol = f32::from_bits(shared.volume_bits.load(Ordering::Relaxed));
            let dither = shared.dither.load(Ordering::Relaxed);
            let bytes = (self.container / 8) as usize;
            let scale = (1u64 << (self.valid - 1)) as f64;
            let max = scale - 1.0;
            let shift = 32 - self.valid as u32;
            let mut got = 0u64;
            let mut missed = false;
            let mut mw = crate::meter::Writer::new(self.channels);
            for sample in out.chunks_exact_mut(bytes) {
                let v = match cons.try_pop() {
                    Some(v) => {
                        got += 1;
                        mw.push(v);
                        v * vol
                    }
                    None => {
                        missed = true;
                        0.0
                    }
                };
                let mut x = v as f64 * scale;
                if dither {
                    x += (self.rand() - self.rand()) as f64;
                }
                let q = x.round().clamp(-scale, max) as i32;
                match self.container {
                    16 => sample.copy_from_slice(&(q as i16).to_le_bytes()),
                    24 => sample.copy_from_slice(&(q << shift).to_le_bytes()[1..4]),
                    _ => sample.copy_from_slice(&(q << shift).to_le_bytes()),
                }
            }
            mw.finish();
            let _ = self.channels;
            if missed && got > 0 {
                shared.underruns.fetch_add(1, Ordering::Relaxed);
            }
            got
        }
    }

    unsafe fn write_buffer(
        render: &IAudioRenderClient,
        frames: u32,
        block: usize,
        filler: &mut Filler,
        cons: &mut HeapCons<f32>,
        shared: &Shared,
    ) -> windows::core::Result<()> {
        let ptr = render.GetBuffer(frames)?;
        let buf = std::slice::from_raw_parts_mut(ptr, frames as usize * block);
        let got = filler.fill(buf, cons, shared);
        shared.played_samples.fetch_add(got, Ordering::AcqRel);
        render.ReleaseBuffer(frames, 0)
    }

    fn render_thread(
        device: Option<String>,
        f: ExFormat,
        mut cons: HeapCons<f32>,
        shared: Arc<Shared>,
        buffer_ms: u32,
        stop: Arc<AtomicBool>,
        ready: Sender<std::result::Result<(), String>>,
    ) {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let setup = match init_client(device.as_deref(), &f, buffer_ms) {
                Ok(s) => s,
                Err(e) => {
                    let _ = ready.send(Err(format!(
                        "{} (0x{:08X})",
                        e.message(),
                        e.code().0 as u32
                    )));
                    return;
                }
            };
            let Setup { client, render, event, frames } = setup;
            crate::meter::set_rate(f.rate);

            let mut task_index = 0u32;
            let mmcss = AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut task_index).ok();

            let block = (f.channels * f.container_bits / 8) as usize;
            let mut filler = Filler {
                container: f.container_bits,
                valid: f.valid_bits,
                channels: f.channels as usize,
                rng: 0x9E37_79B9,
            };

            // Prime the device buffer with silence/audio, then start.
            let started = write_buffer(&render, frames, block, &mut filler, &mut cons, &shared)
                .and_then(|_| client.Start());
            if let Err(e) = started {
                let _ = ready.send(Err(format!("{} (0x{:08X})", e.message(), e.code().0 as u32)));
                let _ = CloseHandle(event);
                return;
            }
            let _ = ready.send(Ok(()));

            while !stop.load(Ordering::Acquire) {
                if WaitForSingleObject(event, 250) != WAIT_OBJECT_0 {
                    continue; // timeout: re-check the stop flag
                }
                if write_buffer(&render, frames, block, &mut filler, &mut cons, &shared).is_err() {
                    shared.failed.store(true, Ordering::Release); // device removed / invalidated
                    break;
                }
            }

            let _ = client.Stop();
            let _ = CloseHandle(event);
            if let Some(h) = mmcss {
                let _ = AvRevertMmThreadCharacteristics(h);
            }
        }
    }

    /// Open the device in exclusive mode and start rendering from `cons`.
    pub fn open(
        device: Option<&str>,
        f: &ExFormat,
        cons: HeapCons<f32>,
        shared: Arc<Shared>,
        buffer_ms: u32,
    ) -> Result<ExclusiveStream> {
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = channel();
        let dev = device.map(str::to_owned);
        let fmt = *f;
        let stop2 = stop.clone();
        let handle = std::thread::Builder::new()
            .name("echon-wasapi".into())
            .spawn(move || render_thread(dev, fmt, cons, shared, buffer_ms, stop2, tx))?;
        match rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(())) => Ok(ExclusiveStream { stop, handle: Some(handle) }),
            Ok(Err(msg)) => {
                let _ = handle.join();
                bail!("{msg}")
            }
            Err(_) => {
                stop.store(true, Ordering::Release);
                bail!("the audio device did not respond in time")
            }
        }
    }
}

#[cfg(not(all(windows, feature = "exclusive")))]
mod imp {
    use super::*;
    use anyhow::bail;

    pub const AVAILABLE: bool = false;

    pub fn boost_thread() {}

    pub fn negotiate(_device: Option<&str>, _rate: u32, _ch: u16, _bits: u32) -> Result<ExFormat> {
        bail!("exclusive mode is not available in this build")
    }

    pub struct ExclusiveStream;

    pub fn open(
        _device: Option<&str>,
        _f: &ExFormat,
        _cons: HeapCons<f32>,
        _shared: Arc<Shared>,
        _buffer_ms: u32,
    ) -> Result<ExclusiveStream> {
        bail!("exclusive mode is not available in this build")
    }
}

pub use imp::{boost_thread, negotiate, open, ExclusiveStream, AVAILABLE};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rate_candidates_prefer_native_then_multiples_then_other_family() {
        let c = rate_candidates(44_100);
        assert_eq!(&c[..4], &[44_100, 88_200, 176_400, 352_800]);
        assert!(c.contains(&48_000) && c.contains(&192_000));
        let c = rate_candidates(96_000);
        assert_eq!(c[0], 96_000);
        assert_eq!(c[1], 192_000);
        assert!(c.contains(&44_100));
        assert!(c.iter().all(|r| *r <= 768_000));
    }

    #[test]
    fn format_candidates_never_drop_bits_first() {
        assert_eq!(format_candidates(24)[0], (32, 24));
        assert_eq!(format_candidates(16)[0], (16, 16));
    }
}
