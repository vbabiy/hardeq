//! Measurement curves (frequency,dB CSV) and Auto-fit: bands that make headphones + EQ follow a target.
//! Same method as ../autofit.py: align over 250 Hz-4 kHz, smooth, weight the treble down, shelves + peaks
//! where the gap is largest, then refine every band together by coordinate descent. Boosts cost more than cuts.
use crate::eq::{Band, coeffs, mag_db};
use std::path::Path;

/// (log10 Hz, dB) points, shifted so 1 kHz sits at 0 dB.
#[derive(Clone)]
pub struct Curve {
    lf: Vec<f64>,
    db: Vec<f64>,
}

impl Curve {
    pub fn read(path: &Path) -> Option<Curve> {
        let text = std::fs::read_to_string(path).ok()?;
        let mut pts: Vec<(f64, f64)> = text
            .lines()
            .filter_map(|ln| {
                let mut it = ln.split(',');
                let f: f64 = it.next()?.trim().parse().ok()?; // header lines fail here
                let d: f64 = it.next()?.trim().parse().ok()?;
                (f > 0.0).then(|| (f.log10(), d))
            })
            .collect();
        if pts.len() < 2 {
            return None;
        }
        pts.sort_by(|a, b| a.0.total_cmp(&b.0));
        let mut c = Curve { lf: pts.iter().map(|p| p.0).collect(), db: pts.iter().map(|p| p.1).collect() };
        let r = c.at(1000.0);
        c.db.iter_mut().for_each(|d| *d -= r);
        Some(c)
    }

    /// dB at hz, linear in log frequency, held flat past either end.
    pub fn at(&self, hz: f64) -> f64 {
        let x = hz.log10();
        let i = self.lf.partition_point(|&v| v < x);
        if i == 0 {
            return self.db[0];
        }
        if i >= self.lf.len() {
            return *self.db.last().unwrap();
        }
        let t = (x - self.lf[i - 1]) / (self.lf[i] - self.lf[i - 1]);
        self.db[i - 1] + t * (self.db[i] - self.db[i - 1])
    }
}

const N: usize = 256;
const MAX_BOOST: f64 = 6.0; // dB; bigger boosts cost preamp (volume) and rarely beat a cut elsewhere

fn grid() -> Vec<f64> {
    (0..N).map(|i| 20.0 * 1000f64.powf(i as f64 / (N - 1) as f64)).collect()
}

fn curve_db(g: &[f64], kind: u8, fc: f64, gain: f64, q: f64) -> Vec<f64> {
    let co = coeffs(kind, fc, gain, q);
    g.iter().map(|&hz| mag_db(&co, hz)).collect()
}

fn mean(v: impl Iterator<Item = f64>) -> f64 {
    let (s, n) = v.fold((0.0, 0), |(s, n), x| (s + x, n + 1));
    if n == 0 { 0.0 } else { s / n as f64 }
}

#[derive(Clone, Copy)]
struct P {
    kind: u8,
    lf: f64, // log2 fc
    g: f64,
    lq: f64, // log2 q
}

pub fn fit(src: &Curve, tgt: &Curve) -> (Vec<Band>, String) {
    let gr = grid();
    let diff: Vec<f64> = gr.iter().map(|&hz| tgt.at(hz) - src.at(hz)).collect();
    let mid = |hz: f64| (250.0..=4000.0).contains(&hz);
    let off = mean(gr.iter().zip(&diff).filter(|(h, _)| mid(**h)).map(|(_, d)| *d));
    let raw: Vec<f64> = diff.iter().map(|d| d - off).collect();
    // 1/6 octave below 6 kHz, 1/2 octave above (treble detail is mostly fit and rig, not the headphone)
    let l2: Vec<f64> = gr.iter().map(|h| h.log2()).collect();
    let want: Vec<f64> = (0..N)
        .map(|i| {
            let half = if gr[i] < 6000.0 { 1.0 / 12.0 } else { 0.25 };
            mean((0..N).filter(|&j| (l2[j] - l2[i]).abs() <= half).map(|j| raw[j]))
        })
        .collect();
    // above ~12 kHz measurements mostly show the rig's roll-off, not the headphone: ignore it
    let w: Vec<f64> = gr
        .iter()
        .map(|&hz| {
            if hz < 30.0 {
                0.5
            } else if hz <= 6000.0 {
                1.0
            } else if hz <= 10000.0 {
                1.0 - 0.7 * (hz / 6000.0).log2() / (10000f64 / 6000.0).log2()
            } else {
                (0.3 - 0.3 * (hz / 10000.0).log2() / 1.3f64.log2()).max(0.0)
            }
        })
        .collect();

    let low = mean(gr.iter().zip(&want).filter(|(h, _)| **h < 80.0).map(|(_, d)| *d)).clamp(-12.0, 12.0);
    let high = (mean(gr.iter().zip(&want).filter(|(h, _)| **h > 8000.0 && **h < 14000.0).map(|(_, d)| *d)) * 0.5).clamp(-6.0, 6.0);
    let mut ps = vec![P { kind: 4, lf: 105f64.log2(), g: low, lq: 0.7f64.log2() }, P { kind: 5, lf: 10000f64.log2(), g: high, lq: 0.7f64.log2() }];
    let mk = |p: &P| curve_db(&gr, p.kind, p.lf.exp2(), p.g, p.lq.exp2());
    let mut curves: Vec<Vec<f64>> = ps.iter().map(mk).collect();

    let cost = |total: &[f64], ps: &[P]| -> f64 {
        let fit: f64 = (0..N).map(|i| w[i] * (want[i] - total[i]).powi(2)).sum();
        fit + ps.iter().map(|p| 0.02 * p.g * p.g + if p.g > 0.0 { 0.05 * p.g * p.g } else { 0.0 }).sum::<f64>()
    };
    let sum = |curves: &[Vec<f64>]| -> Vec<f64> { (0..N).map(|i| curves.iter().map(|c| c[i]).sum()).collect() };

    let refine = |ps: &mut Vec<P>, curves: &mut Vec<Vec<f64>>, rounds: usize| {
        let mut steps = [0.1, 0.5, 0.15]; // octaves of fc, dB of gain, octaves of Q
        let mut total = sum(curves);
        let mut best = cost(&total, ps);
        for _ in 0..rounds {
            let mut moved = false;
            for i in 0..ps.len() {
                for k in 0..3 {
                    for sign in [1.0, -1.0] {
                        let mut t = ps[i];
                        match k {
                            0 => t.lf += sign * steps[0],
                            1 => t.g += sign * steps[1],
                            _ => t.lq += sign * steps[2],
                        }
                        let (lo_q, hi_q): (f64, f64) = if t.kind != 1 { (0.4, 1.0) } else { (0.3, if t.lf.exp2() > 5000.0 { 2.0 } else { 5.0 }) };
                        let top: f64 = if t.kind != 1 { 6.0 } else { 12.0 }; // shelves move whole ranges: keep them gentle
                        if !(20f64.log2() <= t.lf && t.lf <= 16000f64.log2() && -12.0 <= t.g && t.g <= top.min(MAX_BOOST) && lo_q.log2() <= t.lq && t.lq <= hi_q.log2()) {
                            continue;
                        }
                        let c = mk(&t);
                        let t2: Vec<f64> = (0..N).map(|j| total[j] - curves[i][j] + c[j]).collect();
                        let old = ps[i];
                        ps[i] = t;
                        let val = cost(&t2, ps);
                        if val < best - 1e-6 {
                            curves[i] = c;
                            total = t2;
                            best = val;
                            moved = true;
                            break;
                        }
                        ps[i] = old;
                    }
                }
            }
            if !moved {
                steps.iter_mut().for_each(|s| *s /= 2.0);
                if steps[1] < 0.05 {
                    break;
                }
            }
        }
    };

    refine(&mut ps, &mut curves, 20);
    while ps.len() < 10 {
        let total = sum(&curves);
        let r: Vec<f64> = (0..N).map(|i| want[i] - total[i]).collect();
        let i = (0..N).filter(|&i| (40.0..=9000.0).contains(&gr[i])).max_by(|&a, &b| (w[a] * r[a].abs()).total_cmp(&(w[b] * r[b].abs()))).unwrap();
        if w[i] * r[i].abs() < 0.75 {
            break; // what is left is smaller than the DAC's 0.5 dB steps are worth
        }
        let (half, sg) = (r[i].abs() / 2.0, r[i].signum());
        let (mut j, mut k) = (i, i);
        while j > 0 && r[j].abs() > half && r[j].signum() == sg {
            j -= 1;
        }
        while k < N - 1 && r[k].abs() > half && r[k].signum() == sg {
            k += 1;
        }
        let bw = (gr[k] / gr[j]).log2().max(0.3); // width where the gap falls to half: wider gaps get lower Q
        let q = (1.0 / (2.0 * (std::f64::consts::LN_2 / 2.0 * bw).sinh())).clamp(0.5, if gr[i] > 5000.0 { 2.0 } else { 4.0 });
        let p = P { kind: 1, lf: gr[i].log2(), g: r[i].clamp(-12.0, MAX_BOOST), lq: q.log2() };
        curves.push(mk(&p));
        ps.push(p);
        refine(&mut ps, &mut curves, 60);
    }

    let mut bands: Vec<Band> = ps
        .iter()
        .map(|p| Band { kind: p.kind, fc: p.lf.exp2().round(), gain: (p.g * 2.0).round() / 2.0, q: (p.lq.exp2() * 100.0).round() / 100.0, on: true })
        .filter(|b| b.gain.abs() >= 0.5)
        .collect();
    bands.sort_by(|a, b| a.fc.total_cmp(&b.fc));
    let span = |hz: f64| mid(hz) || (100.0..6000.0).contains(&hz);
    let rms = |err: &dyn Fn(usize) -> f64| mean((0..N).filter(|&i| span(gr[i])).map(|i| w[i] * err(i).powi(2))).sqrt();
    let eq: Vec<f64> = gr.iter().map(|&hz| crate::eq::response_db(hz, &bands)).collect();
    let (before, after) = (rms(&|i| want[i]), rms(&|i| want[i] - eq[i]));
    (bands.clone(), format!("{} bands · error to target {before:.1} → {after:.1} dB (100 Hz–6 kHz)", bands.len()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fits_a_made_up_headphone_back_to_flat() {
        let gr = grid();
        let hp: Vec<f64> = gr.iter().map(|&h| crate::eq::band_db(&Band { kind: 1, fc: 150.0, gain: 4.0, q: 1.0, on: true }, h) + crate::eq::band_db(&Band { kind: 1, fc: 3000.0, gain: -5.0, q: 2.0, on: true }, h)).collect();
        let src = Curve { lf: gr.iter().map(|h| h.log10()).collect(), db: hp };
        let flat = Curve { lf: gr.iter().map(|h| h.log10()).collect(), db: vec![0.0; N] };
        let (bands, report) = fit(&src, &flat);
        println!("{report} {bands:?}");
        assert!(bands.iter().any(|b| b.kind == 1 && (120.0..190.0).contains(&b.fc) && b.gain < -2.0), "no cut near 150 Hz");
        assert!(bands.iter().any(|b| b.kind == 1 && (2400.0..3800.0).contains(&b.fc) && b.gain > 2.0), "no boost near 3 kHz");
        assert!(bands.iter().all(|b| b.gain <= MAX_BOOST));
    }
}
