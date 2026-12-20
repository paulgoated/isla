//! Audio visualizer: captures what the default output device plays
//! (WASAPI loopback) and reduces it to four band levels (bass, low mid,
//! high mid, treble) for the equalizer bars. Capture only runs while the
//! UI asks for it (music playing), so it costs nothing otherwise.

use std::f32::consts::PI;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows::core::{Result, GUID};
use windows::Win32::Media::Audio::{
    eConsole, eRender, IAudioCaptureClient, IAudioClient, IMMDeviceEnumerator, MMDeviceEnumerator,
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK, WAVEFORMATEX, WAVEFORMATEXTENSIBLE,
};
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CoTaskMemFree, CLSCTX_ALL, COINIT_MULTITHREADED};

pub const BANDS: usize = 4;
const N: usize = 1024;
/// Band edges in Hz.
const EDGES: [f32; BANDS + 1] = [30.0, 150.0, 600.0, 2500.0, 10000.0];
/// Dynamic range shown by a bar, below the band's recent peak.
const RANGE_DB: f32 = 15.0;

#[derive(Default)]
pub struct Viz {
    /// Set by the UI while the equalizer is on screen and music plays.
    pub want: AtomicBool,
    /// True while loopback capture works (else the UI animates bars itself).
    pub ok: AtomicBool,
    levels: [AtomicU32; BANDS],
}

impl Viz {
    pub fn levels(&self) -> [f32; BANDS] {
        std::array::from_fn(|i| f32::from_bits(self.levels[i].load(Ordering::Relaxed)))
    }
    fn set(&self, l: [f32; BANDS]) {
        for (a, v) in self.levels.iter().zip(l) {
            a.store(v.to_bits(), Ordering::Relaxed);
        }
    }
}

pub fn spawn() -> Arc<Viz> {
    let viz = Arc::new(Viz::default());
    let v = viz.clone();
    let _ = std::thread::Builder::new().name("notch-viz".into()).spawn(move || {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        }
        let mut an = Analyzer::new();
        loop {
            if !v.want.load(Ordering::Relaxed) {
                v.set([0.0; BANDS]);
                std::thread::sleep(Duration::from_millis(150));
                continue;
            }
            // Runs until the UI stops wanting it, the device changes or
            // capture fails; then start over.
            let r = capture(&v, &mut an);
            v.set([0.0; BANDS]);
            if r.is_err() {
                v.ok.store(false, Ordering::Relaxed);
                std::thread::sleep(Duration::from_secs(2));
            }
        }
    });
    viz
}

enum Sample {
    F32,
    I16,
    I32,
}

const SUBTYPE_FLOAT: GUID = GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);
const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;

fn capture(v: &Viz, an: &mut Analyzer) -> Result<()> {
    unsafe {
        let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let dev = en.GetDefaultAudioEndpoint(eRender, eConsole)?;
        let dev_id = dev.GetId()?.to_string().unwrap_or_default();
        let client: IAudioClient = dev.Activate(CLSCTX_ALL, None)?;
        let fmt_ptr = client.GetMixFormat()?;
        let fmt: WAVEFORMATEX = std::ptr::read_unaligned(fmt_ptr);
        let float = match fmt.wFormatTag {
            WAVE_FORMAT_IEEE_FLOAT => true,
            WAVE_FORMAT_EXTENSIBLE => {
                let ext: WAVEFORMATEXTENSIBLE = std::ptr::read_unaligned(fmt_ptr as *const WAVEFORMATEXTENSIBLE);
                let sub = std::ptr::read_unaligned(std::ptr::addr_of!(ext.SubFormat));
                sub == SUBTYPE_FLOAT
            }
            _ => false,
        };
        let kind = match (float, fmt.wBitsPerSample) {
            (true, 32) => Some(Sample::F32),
            (false, 16) => Some(Sample::I16),
            (false, 32) => Some(Sample::I32),
            _ => None,
        };
        let init = client.Initialize(AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK, 200_000, 0, fmt_ptr, None);
        CoTaskMemFree(Some(fmt_ptr as *const _));
        init?;
        let Some(kind) = kind else {
            return Err(windows::core::Error::from_hresult(windows::Win32::Foundation::E_NOTIMPL));
        };
        let channels = fmt.nChannels.max(1) as usize;
        let rate = fmt.nSamplesPerSec as f32;
        let cap: IAudioCaptureClient = client.GetService()?;
        client.Start()?;
        v.ok.store(true, Ordering::Relaxed);
        an.reset(rate);

        let mut next_check = Instant::now() + Duration::from_secs(1);
        let res = (|| -> Result<()> {
            while v.want.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(15));
                let mut got = false;
                while cap.GetNextPacketSize()? > 0 {
                    let mut data = std::ptr::null_mut();
                    let mut frames = 0u32;
                    let mut flags = 0u32;
                    cap.GetBuffer(&mut data, &mut frames, &mut flags, None, None)?;
                    let n = frames as usize;
                    // AUDCLNT_BUFFERFLAGS_SILENT = 2
                    if flags & 2 != 0 || data.is_null() {
                        an.push_silence(n);
                    } else {
                        match kind {
                            Sample::F32 => {
                                let s = std::slice::from_raw_parts(data as *const f32, n * channels);
                                an.push(s.chunks_exact(channels).map(|f| f.iter().sum::<f32>() / channels as f32));
                            }
                            Sample::I16 => {
                                let s = std::slice::from_raw_parts(data as *const i16, n * channels);
                                an.push(s.chunks_exact(channels).map(|f| {
                                    f.iter().map(|&x| x as f32 / 32768.0).sum::<f32>() / channels as f32
                                }));
                            }
                            Sample::I32 => {
                                let s = std::slice::from_raw_parts(data as *const i32, n * channels);
                                an.push(s.chunks_exact(channels).map(|f| {
                                    f.iter().map(|&x| x as f32 / 2147483648.0).sum::<f32>() / channels as f32
                                }));
                            }
                        }
                    }
                    cap.ReleaseBuffer(frames)?;
                    got = true;
                }
                // Loopback delivers nothing while the device is silent.
                v.set(if got { an.analyze() } else { an.decay() });
                let now = Instant::now();
                if now >= next_check {
                    next_check = now + Duration::from_secs(1);
                    let cur = en.GetDefaultAudioEndpoint(eRender, eConsole)?.GetId()?.to_string().unwrap_or_default();
                    if cur != dev_id {
                        break;
                    }
                }
            }
            Ok(())
        })();
        let _ = client.Stop();
        res
    }
}

/// Mono ring buffer, FFT and per-band automatic gain.
struct Analyzer {
    ring: Vec<f32>,
    pos: usize,
    rate: f32,
    window: Vec<f32>,
    /// Recent peak of each band in dB.
    peak: [f32; BANDS],
    last: [f32; BANDS],
}

impl Analyzer {
    fn new() -> Analyzer {
        Analyzer {
            ring: vec![0.0; N],
            pos: 0,
            rate: 48000.0,
            window: (0..N).map(|i| 0.5 - 0.5 * (2.0 * PI * i as f32 / (N - 1) as f32).cos()).collect(),
            peak: [-60.0; BANDS],
            last: [0.0; BANDS],
        }
    }

    fn reset(&mut self, rate: f32) {
        self.rate = rate;
        self.ring.iter_mut().for_each(|x| *x = 0.0);
    }

    fn push(&mut self, it: impl Iterator<Item = f32>) {
        for s in it {
            self.ring[self.pos] = s;
            self.pos = (self.pos + 1) % N;
        }
    }

    fn push_silence(&mut self, n: usize) {
        self.push(std::iter::repeat(0.0).take(n.min(N)));
    }

    fn decay(&mut self) -> [f32; BANDS] {
        self.last = self.last.map(|l| l * 0.8);
        self.last
    }

    fn analyze(&mut self) -> [f32; BANDS] {
        let mut re: Vec<f32> = (0..N).map(|i| self.ring[(self.pos + i) % N] * self.window[i]).collect();
        let mut im = vec![0.0f32; N];
        fft(&mut re, &mut im);
        let rms = (self.ring.iter().map(|x| x * x).sum::<f32>() / N as f32).sqrt();
        // Overall loudness gate: -60 dBFS is silent, -20 dBFS is full.
        let db = 20.0 * rms.max(1e-9).log10();
        let loud = ((db + 60.0) / 40.0).clamp(0.0, 1.0);
        let hz = self.rate / N as f32;
        let energy: [f32; BANDS] = std::array::from_fn(|b| {
            let lo = ((EDGES[b] / hz) as usize).max(1);
            let hi = ((EDGES[b + 1] / hz) as usize).clamp(lo + 1, N / 2);
            (lo..hi).map(|k| (re[k] * re[k] + im[k] * im[k]).sqrt()).sum::<f32>() / (hi - lo) as f32
        });
        let db: [f32; BANDS] = energy.map(|e| 20.0 * (e + 1e-9).log10());
        let strongest = db.iter().copied().fold(f32::MIN, f32::max);
        let mut out = [0.0; BANDS];
        for b in 0..BANDS {
            // Each band is scaled to its own recent peak (falling ~8 dB/s),
            // so treble moves as visibly as bass. Bands far below the
            // strongest one are only spectral leakage and stay down.
            self.peak[b] = (self.peak[b] - 0.12).max(db[b]);
            let lvl = (db[b] - (self.peak[b] - RANGE_DB)) / RANGE_DB;
            out[b] = if db[b] < strongest - 60.0 { 0.0 } else { lvl.clamp(0.0, 1.0) * loud };
        }
        self.last = out;
        out
    }
}

/// In-place iterative radix-2 FFT; `re.len()` must be a power of two.
fn fft(re: &mut [f32], im: &mut [f32]) {
    let n = re.len();
    let mut j = 0;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j |= bit;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }
    let mut len = 2;
    while len <= n {
        let ang = -2.0 * PI / len as f32;
        let (wr, wi) = (ang.cos(), ang.sin());
        for start in (0..n).step_by(len) {
            let (mut cr, mut ci) = (1.0f32, 0.0f32);
            for k in 0..len / 2 {
                let (a, b) = (start + k, start + k + len / 2);
                let tr = re[b] * cr - im[b] * ci;
                let ti = re[b] * ci + im[b] * cr;
                re[b] = re[a] - tr;
                im[b] = im[a] - ti;
                re[a] += tr;
                im[a] += ti;
                let ncr = cr * wr - ci * wi;
                ci = cr * wi + ci * wr;
                cr = ncr;
            }
        }
        len <<= 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sine_lands_in_its_band() {
        let mut an = Analyzer::new();
        an.reset(48000.0);
        // 1 kHz tone at -12 dBFS: high-mid band (600-2500 Hz) should win.
        an.push((0..N).map(|i| 0.25 * (2.0 * PI * 1000.0 * i as f32 / 48000.0).sin()));
        let l = an.analyze();
        assert!(l[2] > 0.5, "{l:?}");
        assert!(l[0] < 0.2 && l[3] < 0.3, "{l:?}");
    }

    /// Captures the live output for a second and prints the band levels.
    /// `cargo test --release live_capture -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn live_capture() {
        let v = spawn();
        v.want.store(true, Ordering::Relaxed);
        for _ in 0..16 {
            std::thread::sleep(Duration::from_millis(150));
            println!("ok={} levels={:?}", v.ok.load(Ordering::Relaxed), v.levels().map(|x| (x * 100.0).round() / 100.0));
        }
    }
}
