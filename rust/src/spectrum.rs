//! Live spectrum and L/R level of what plays to the D90 (its PipeWire monitor, before the DAC's EQ).
use rustfft::{FftPlanner, num_complex::Complex};
use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const NFFT: usize = 8192;
const HOP: usize = 800; // 60 new frames a second at 48 kHz, one per display refresh
const RATE: f64 = 48000.0;
pub const POINTS: usize = 300; // log-spaced 20 Hz..20 kHz

pub struct Spec {
    pub db: Vec<f64>, // smoothed dBFS per grid point
    pub at: Option<Instant>,
    pub peak: [f64; 2],
    pub rms: [f64; 2],
    pub hold: [f64; 2],
    hold_at: [Instant; 2],
}

impl Spec {
    /// Data arrived in the last 100 ms (a pause stops it at once: the DAC suspends, nothing more comes).
    pub fn fresh(&self) -> bool {
        self.at.is_some_and(|t| t.elapsed() < Duration::from_millis(100))
    }

    pub fn playing(&self) -> bool {
        self.at.is_some_and(|t| t.elapsed() < Duration::from_millis(500))
    }
}

/// dBFS at hz from a grid of POINTS values.
pub fn level(db: &[f64], hz: f64) -> f64 {
    let k = (hz / 20.0).ln() / 1000f64.ln() * (POINTS - 1) as f64;
    let i = (k.max(0.0) as usize).min(POINTS - 2);
    db[i] + (db[i + 1] - db[i]) * (k - i as f64)
}

impl Spec {
}

pub fn start() -> Arc<Mutex<Spec>> {
    let s = Arc::new(Mutex::new(Spec { db: vec![-120.0; POINTS], at: None, peak: [-120.0; 2], rms: [-120.0; 2], hold: [-120.0; 2], hold_at: [Instant::now(); 2] }));
    let out = s.clone();
    std::thread::spawn(move || run(out));
    s
}

fn run(out: Arc<Mutex<Spec>>) {
    let win: Vec<f32> = (0..NFFT).map(|i| 0.5 - 0.5 * (2.0 * std::f32::consts::PI * i as f32 / (NFFT - 1) as f32).cos()).collect();
    let fft = FftPlanner::<f32>::new().plan_fft_forward(NFFT);
    // 1/6-octave smoothing: each grid point averages the bins within ±1/12 octave (at least the nearest one)
    let bin = |hz: f64| ((hz * NFFT as f64 / RATE).ceil() as usize).min(NFFT / 2 + 1);
    let (lo, hi): (Vec<usize>, Vec<usize>) = (0..POINTS)
        .map(|i| {
            let hz = 20.0 * 1000f64.powf(i as f64 / (POINTS - 1) as f64);
            let l = bin(hz * 2f64.powf(-1.0 / 12.0));
            (l, bin(hz * 2f64.powf(1.0 / 12.0)).max(l + 1).min(NFFT / 2 + 1))
        })
        .unzip();
    loop {
        // pw-record ends when the sink goes away (VM, unplug): try again
        if let Some(name) = Command::new("pactl").args(["list", "short", "sinks"]).output().ok().and_then(|o| {
            String::from_utf8_lossy(&o.stdout).lines().find(|l| l.contains("Topping")).and_then(|l| l.split_whitespace().nth(1).map(String::from))
        }) {
            // passive: listening must never keep the DAC running at our rate (it would block PipeWire switching to the track's rate)
            if let Ok(mut p) = Command::new("pw-record")
                .args(["-P", "{ stream.capture.sink=true node.passive=true }", "--target", &name, "--rate", "48000", "--channels", "2", "--format", "f32", "--raw", "-"])
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
            {
                let mut stdout = p.stdout.take().unwrap();
                let (mut buf, mut chunk) = (vec![0f32; NFFT], vec![0u8; HOP * 8]);
                let mut spec = vec![Complex::new(0f32, 0f32); NFFT];
                let mut cum = vec![0f64; NFFT / 2 + 2];
                while stdout.read_exact(&mut chunk).is_ok() {
                    let lr: Vec<[f32; 2]> = chunk.chunks_exact(8).map(|c| [f32::from_le_bytes(c[0..4].try_into().unwrap()), f32::from_le_bytes(c[4..8].try_into().unwrap())]).collect();
                    buf.drain(..HOP);
                    buf.extend(lr.iter().map(|s| (s[0] + s[1]) / 2.0));
                    for (c, (x, w)) in spec.iter_mut().zip(buf.iter().zip(&win)) {
                        *c = Complex::new(x * w, 0.0);
                    }
                    fft.process(&mut spec);
                    for k in 0..=NFFT / 2 {
                        let m = (spec[k].norm() * 4.0 / NFFT as f32) as f64;
                        cum[k + 1] = cum[k] + m * m;
                    }
                    let mut s = out.lock().unwrap();
                    for c in 0..2 {
                        let pk = 20.0 * (lr.iter().map(|v| v[c].abs()).fold(0f32, f32::max) as f64 + 1e-9).log10();
                        s.peak[c] = pk.max(s.peak[c] - 1.5); // meter falls ~35 dB/s
                        s.rms[c] = 10.0 * (lr.iter().map(|v| (v[c] * v[c]) as f64).sum::<f64>() / lr.len() as f64 + 1e-12).log10();
                        if pk >= s.hold[c] || s.hold_at[c].elapsed() > Duration::from_secs(3) {
                            (s.hold[c], s.hold_at[c]) = (pk, Instant::now());
                        }
                    }
                    let fresh = s.at.is_none();
                    for i in 0..POINTS {
                        let db = 10.0 * ((cum[hi[i]] - cum[lo[i]]) / (hi[i] - lo[i]) as f64 + 1e-12).log10();
                        let old = if fresh { db } else { s.db[i] };
                        s.db[i] = if db > old { old + 0.5 * (db - old) } else { old + 0.08 * (db - old) }; // rise fast, fall gently
                    }
                    s.at = Some(Instant::now());
                }
                let _ = p.kill();
                let _ = p.wait();
            }
        }
        std::thread::sleep(Duration::from_secs(2));
    }
}
