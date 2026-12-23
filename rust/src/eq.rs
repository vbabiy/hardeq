//! Bands, filter math and the AutoEQ / Equalizer APO text format (same files as the Python version).
use std::f64::consts::PI;

pub const FS: f64 = 48000.0;
pub const DEFAULT_HZ: [f64; 10] = [31., 63., 125., 250., 500., 1000., 2000., 4000., 8000., 16000.];
pub const TYPE_NAMES: [&str; 5] = ["Peak", "Low pass", "High pass", "Low shelf", "High shelf"];
pub const SHORT_TYPES: [&str; 5] = ["Bell", "Lo pass", "Hi pass", "Lo shelf", "Hi shelf"];
const FILE_NAMES: [&str; 5] = ["PK", "LPQ", "HPQ", "LSC", "HSC"];

/// One DAC band. kind: 1 peak, 2 low pass, 3 high pass, 4 low shelf, 5 high shelf.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Band {
    pub kind: u8,
    pub fc: f64,
    pub gain: f64,
    pub q: f64,
    pub on: bool,
}

impl Band {
    pub fn default_for(i: usize) -> Band {
        Band { kind: 1, fc: DEFAULT_HZ[i], gain: 0.0, q: 1.41, on: true }
    }
    pub fn has_gain(&self) -> bool {
        matches!(self.kind, 1 | 4 | 5)
    }
}

/// Biquad coefficients (b0 b1 b2, a0 a1 a2), RBJ cookbook.
pub fn coeffs(kind: u8, fc: f64, g: f64, q: f64) -> ([f64; 3], [f64; 3]) {
    let a = 10f64.powf(g / 40.0);
    let w0 = 2.0 * PI * fc / FS;
    let (c, al) = (w0.cos(), w0.sin() / (2.0 * q));
    let sq = 2.0 * a.sqrt() * al;
    match kind {
        1 => ([1.0 + al * a, -2.0 * c, 1.0 - al * a], [1.0 + al / a, -2.0 * c, 1.0 - al / a]),
        2 => ([(1.0 - c) / 2.0, 1.0 - c, (1.0 - c) / 2.0], [1.0 + al, -2.0 * c, 1.0 - al]),
        3 => ([(1.0 + c) / 2.0, -(1.0 + c), (1.0 + c) / 2.0], [1.0 + al, -2.0 * c, 1.0 - al]),
        4 => (
            [a * ((a + 1.) - (a - 1.) * c + sq), 2. * a * ((a - 1.) - (a + 1.) * c), a * ((a + 1.) - (a - 1.) * c - sq)],
            [(a + 1.) + (a - 1.) * c + sq, -2. * ((a - 1.) + (a + 1.) * c), (a + 1.) + (a - 1.) * c - sq],
        ),
        _ => (
            [a * ((a + 1.) + (a - 1.) * c + sq), -2. * a * ((a - 1.) + (a + 1.) * c), a * ((a + 1.) + (a - 1.) * c - sq)],
            [(a + 1.) - (a - 1.) * c + sq, 2. * ((a - 1.) - (a + 1.) * c), (a + 1.) - (a - 1.) * c - sq],
        ),
    }
}

/// Magnitude in dB of one biquad at hz.
pub fn mag_db(co: &([f64; 3], [f64; 3]), hz: f64) -> f64 {
    let w = 2.0 * PI * hz / FS;
    let (zr, zi) = (w.cos(), -w.sin()); // z = e^-jw
    let (z2r, z2i) = (zr * zr - zi * zi, 2.0 * zr * zi);
    let (b, d) = co;
    let (nr, ni) = (b[0] + b[1] * zr + b[2] * z2r, b[1] * zi + b[2] * z2i);
    let (dr, di) = (d[0] + d[1] * zr + d[2] * z2r, d[1] * zi + d[2] * z2i);
    let m = ((nr * nr + ni * ni) / (dr * dr + di * di)).sqrt();
    20.0 * m.max(1e-9).log10()
}

pub fn band_db(b: &Band, hz: f64) -> f64 {
    mag_db(&coeffs(b.kind, b.fc, b.gain, b.q), hz)
}

/// Combined response of the enabled bands at hz.
pub fn response_db(hz: f64, bands: &[Band]) -> f64 {
    bands.iter().filter(|b| b.on).map(|b| band_db(b, hz)).sum()
}

pub fn fmt_hz(hz: f64) -> String {
    if hz >= 1000.0 {
        format!("{:.1} kHz", hz / 1000.0).replace(".0 kHz", " kHz")
    } else {
        format!("{hz:.0} Hz")
    }
}

/// Python's {:g} for the 0.5 dB values used here: 1.5 -> "1.5", 2.0 -> "2".
pub fn g(v: f64) -> String {
    let s = format!("{v:.2}");
    s.trim_end_matches('0').trim_end_matches('.').to_string()
}

fn region(hz: f64) -> &'static str {
    if hz < 250.0 { "bass" } else if hz < 2000.0 { "mids" } else if hz < 6000.0 { "upper mids" } else { "treble" }
}

/// One plain-language line: what the EQ does to the sound and the overall volume.
pub fn explain(preamp: f64, bands: &[Band], bypass: bool) -> String {
    if bypass {
        return format!("EQ off: you hear the music as recorded (preamp kept at {} dB so the volume matches)", g(preamp));
    }
    let mut parts = vec![if preamp < 0.0 { format!("{} dB quieter overall (preamp)", g(-preamp)) } else { "overall volume unchanged".into() }];
    let mut on: Vec<&Band> = bands.iter().filter(|b| b.on).collect();
    on.sort_by(|a, b| a.fc.total_cmp(&b.fc));
    for b in on {
        let word = if b.gain > 0.0 { "boost" } else { "cut" };
        let (f, a) = (fmt_hz(b.fc), g(b.gain.abs()));
        match b.kind {
            1 if b.gain != 0.0 => parts.push(format!("{word} {} {a} dB around {f}", region(b.fc))),
            4 if b.gain != 0.0 => parts.push(format!("{word} everything below {f} by {a} dB")),
            5 if b.gain != 0.0 => parts.push(format!("{word} everything above {f} by {a} dB")),
            2 => parts.push(format!("remove sound above {f}")),
            3 => parts.push(format!("remove sound below {f}")),
            _ => {}
        }
    }
    if parts.len() > 1 || preamp < 0.0 { format!("EQ: {}", parts.join(" · ")) } else { "EQ: flat, no change to the sound".into() }
}

/// Plain words for what changed between two band sets.
pub fn describe_change(ob: &[Band], oa: bool, nb: &[Band], na: bool) -> String {
    let mut out = vec![];
    for (i, (a, b)) in ob.iter().zip(nb).enumerate() {
        let i = i + 1;
        if a.on != b.on {
            out.push(format!("band {i} {}", if b.on { "on" } else { "off" }));
        }
        if a.kind != b.kind {
            out.push(format!("band {i}: {} → {}", SHORT_TYPES[a.kind as usize - 1], SHORT_TYPES[b.kind as usize - 1]));
        }
        if a.fc != b.fc {
            out.push(format!("band {i}: {} → {}", fmt_hz(a.fc), fmt_hz(b.fc)));
        }
        if a.gain != b.gain {
            out.push(format!("band {i}: gain {}{} → {}{} dB", if a.gain >= 0.0 { "+" } else { "" }, g(a.gain), if b.gain >= 0.0 { "+" } else { "" }, g(b.gain)));
        }
        if a.q != b.q {
            out.push(format!("band {i}: Q {} → {}", g(a.q), g(b.q)));
        }
    }
    if oa != na {
        out.push(format!("Auto preamp {}", if na { "on" } else { "off" }));
    }
    if out.len() > 3 { format!("{} changes", out.len()) } else if out.is_empty() { "preamp changed".into() } else { out.join(", ") }
}

fn kind_of(word: &str) -> Option<u8> {
    Some(match word.to_ascii_uppercase().as_str() {
        "PK" | "PEQ" => 1,
        "LP" | "LPQ" => 2,
        "HP" | "HPQ" => 3,
        "LS" | "LSC" => 4,
        "HS" | "HSC" => 5,
        _ => return None,
    })
}

/// Parse a ParametricEQ.txt. OFF filters are kept as switched-off bands; padded to 10 with flat bells.
/// Values are checked against what the DAC was seen to accept: they go straight to hardware.
pub fn parse(text: &str) -> Result<(f64, Vec<Band>), String> {
    let (mut preamp, mut bands) = (0.0, vec![]);
    for (n, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let low = line.to_ascii_lowercase();
        if let Some(rest) = low.strip_prefix("preamp:") {
            preamp = rest.trim().trim_end_matches("db").trim().parse().map_err(|_| format!("line {}: bad preamp", n + 1))?;
            continue;
        }
        let Some(colon) = line.find(':').filter(|_| low.starts_with("filter")) else {
            return Err(format!("line {}: cannot parse {line:?}", n + 1));
        };
        let w: Vec<&str> = line[colon + 1..].split_whitespace().collect();
        let on = match w.first().map(|s| s.to_ascii_uppercase()) {
            Some(s) if s == "ON" => true,
            Some(s) if s == "OFF" => false,
            _ => return Err(format!("line {}: expected ON or OFF", n + 1)),
        };
        let kind = w.get(1).and_then(|s| kind_of(s)).ok_or(format!("line {}: filter type not supported by the DAC", n + 1))?;
        let num = |key: &str| -> Option<f64> {
            w.iter().position(|s| s.eq_ignore_ascii_case(key)).and_then(|i| w.get(i + 1)).and_then(|s| s.parse().ok())
        };
        let fc = num("Fc").ok_or(format!("line {}: no Fc", n + 1))?;
        bands.push(Band { kind, fc, gain: num("Gain").unwrap_or(0.0), q: num("Q").unwrap_or(0.7071), on });
    }
    let mut errs = vec![];
    if bands.len() > 10 {
        errs.push(format!("{} filters, the DAC takes 10", bands.len()));
    }
    if !(-30.0..=0.0).contains(&preamp) {
        errs.push(format!("preamp {preamp} dB outside -30..0"));
    }
    for (i, b) in bands.iter().enumerate() {
        if !(20.0..=20000.0).contains(&b.fc) || !(-12.0..=12.0).contains(&b.gain) || !(0.1..=10.0).contains(&b.q) {
            errs.push(format!("filter {}: Fc/gain/Q outside 20..20000 Hz / ±12 dB / 0.1..10", i + 1));
        }
    }
    if !errs.is_empty() {
        return Err(errs.join("; "));
    }
    for i in bands.len()..10 {
        bands.push(Band::default_for(i));
    }
    Ok((preamp, bands))
}

pub fn dump(preamp: f64, bands: &[Band]) -> String {
    let mut s = format!("Preamp: {preamp:.1} dB\n");
    for (i, b) in bands.iter().enumerate() {
        s += &format!(
            "Filter {}: {} {} Fc {} Hz Gain {:.1} dB Q {:.2}\n",
            i + 1,
            if b.on { "ON" } else { "OFF" },
            FILE_NAMES[b.kind as usize - 1],
            b.fc.round(),
            b.gain,
            b.q
        );
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_keeps_off_bands() {
        let mut bands: Vec<Band> = (0..10).map(Band::default_for).collect();
        bands[2] = Band { kind: 4, fc: 105.0, gain: -3.5, q: 0.7, on: false };
        let (p, back) = parse(&dump(-2.5, &bands)).unwrap();
        assert_eq!(p, -2.5);
        assert_eq!(back, bands);
    }

    #[test]
    fn rejects_out_of_range() {
        assert!(parse("Preamp: 3 dB\n").is_err());
        assert!(parse("Filter 1: ON PK Fc 1000 Hz Gain 20 dB Q 1\n").is_err());
    }

    #[test]
    fn peak_gain_at_centre() {
        let b = Band { kind: 1, fc: 1000.0, gain: 6.0, q: 1.0, on: true };
        assert!((band_db(&b, 1000.0) - 6.0).abs() < 0.01);
        assert!(band_db(&b, 20.0).abs() < 0.1);
    }

    #[test]
    fn explain_words() {
        let mut bands: Vec<Band> = (0..10).map(Band::default_for).collect();
        assert_eq!(explain(0.0, &bands, false), "EQ: flat, no change to the sound");
        bands[1].gain = -3.0;
        assert!(explain(-1.5, &bands, false).contains("cut bass 3 dB around 63 Hz"));
    }
}
