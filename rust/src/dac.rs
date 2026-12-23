//! Talking to the D90 over /dev/hidraw (protocol: ../PROTOCOL.md) and the background link that keeps it in step.
use crate::eq::Band;
use std::collections::{BTreeMap, HashMap};
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::sync::mpsc::{Receiver, Sender};
use std::time::{Duration, Instant};

const BAND_CMDS: std::ops::Range<u8> = 0x91..0x9c; // 10 bands + an 11th that is always written off
const LEFT: u8 = 0x01;
const RIGHT: u8 = 0x06;
pub type Key = (u8, u8);
pub type Target = BTreeMap<Key, i64>;

/// 16-byte report: 22 33 20 total index cmd sub <int32 BE> 00 00 66 77 00 (the DAC fills the 2 check bytes).
pub fn frame(cmd: u8, sub: u8, val: i64) -> [u8; 16] {
    let v = (val as u32).to_be_bytes();
    [0x22, 0x33, 0x20, 1, 1, cmd, sub, v[0], v[1], v[2], v[3], 0, 0, 0x66, 0x77, 0]
}

pub fn preamp_q25(db: f64) -> i64 {
    (10f64.powf(db / 20.0) * (1u64 << 25) as f64).round() as i64
}

/// {(cmd, sub): value} the DAC should hold. A switched-off band only sets its enable, so its values stay put.
/// EQ off keeps the preamp: an A/B at the same volume, only the EQ's shape changes.
pub fn targets(preamp: f64, bands: &[Band], bypass: bool) -> Target {
    let pq = preamp_q25(preamp);
    let mut out = Target::from([((0x9c, 1), pq), ((0x9c, 2), 1), ((0x9c, 3), pq), ((0x9c, 4), 1)]);
    for (i, cmd) in BAND_CMDS.enumerate() {
        for ch in [LEFT, RIGHT] {
            match bands.get(i) {
                Some(b) if b.on && !bypass => {
                    out.insert((cmd, ch), b.kind as i64);
                    out.insert((cmd, ch + 1), b.fc.round() as i64);
                    out.insert((cmd, ch + 2), (b.gain * 2.0).round() as i64); // 0.5 dB steps
                    out.insert((cmd, ch + 3), (b.q * 10000.0).round() as i64);
                    out.insert((cmd, ch + 4), 1);
                }
                _ => {
                    out.insert((cmd, ch + 4), 0);
                }
            }
        }
    }
    out
}

fn find_hidraw() -> Result<String, String> {
    for e in std::fs::read_dir("/sys/class/hidraw").map_err(|e| e.to_string())?.flatten() {
        let ue = std::fs::read_to_string(e.path().join("device/uevent")).unwrap_or_default().to_uppercase();
        if ue.contains("HID_ID=0003:0000152A:00008750") {
            return Ok(format!("/dev/{}", e.file_name().to_string_lossy()));
        }
    }
    Err("D90 not found: plugged in, and not passed to a VM?".into())
}

pub struct Dac {
    f: File,
    reopened: Option<Instant>,
}

impl Dac {
    pub fn open() -> Result<Dac, String> {
        let path = find_hidraw()?;
        let f = OpenOptions::new().read(true).write(true).open(&path).map_err(|e| format!("{path}: {e} (udev rule installed?)"))?;
        Ok(Dac { f, reopened: None })
    }

    fn readable(&self, ms: i32) -> bool {
        let mut p = libc::pollfd { fd: self.f.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        unsafe { libc::poll(&mut p, 1, ms) > 0 }
    }

    fn write(&mut self, f: &[u8; 16]) -> std::io::Result<()> {
        let mut out = [0u8; 17]; // leading 0: no numbered reports
        out[1..].copy_from_slice(f);
        self.f.write_all(&out)
    }

    /// Write one frame and wait for its echo (same bytes 2..10); one resend, as Topping Tune does.
    pub fn send(&mut self, f: [u8; 16]) -> std::io::Result<bool> {
        for _ in 0..2 {
            self.write(&f)?;
            let end = Instant::now() + Duration::from_millis(500);
            while let Some(left) = end.checked_duration_since(Instant::now()) {
                if !self.readable(left.as_millis() as i32) {
                    break;
                }
                let mut r = [0u8; 64];
                let n = self.f.read(&mut r)?;
                if n >= 11 && r[..2] == [0x22, 0x33] && r[2..11] == f[2..11] {
                    return Ok(true);
                }
            }
        }
        // After being off or asleep the DAC ignores writes until a session is opened (11 01). At most every 30 s.
        if self.reopened.is_none_or(|t| t.elapsed() > Duration::from_secs(30)) {
            self.reopened = Some(Instant::now());
            self.status()?;
            return self.send(f);
        }
        Ok(false)
    }

    /// Connect-time status (11 01); waits out the 199-frame preset dump that follows (~3.2 s).
    pub fn status(&mut self) -> std::io::Result<HashMap<Key, i64>> {
        self.write(&frame(0x11, 0x01, 1))?;
        let (mut out, end) = (HashMap::new(), Instant::now() + Duration::from_secs(5));
        while Instant::now() < end && self.readable(300) {
            let mut r = [0u8; 64];
            let n = self.f.read(&mut r)?;
            if n < 11 || r[..2] != [0x22, 0x33] {
                continue;
            }
            if r[5] == 0x11 && r[6] == 0x13 {
                if out.contains_key(&(0x12, 0x04)) && r[4] == r[3].wrapping_sub(1) {
                    break;
                }
            } else if r[5] == 0x11 || r[5] == 0x12 {
                out.insert((r[5], r[6]), i32::from_be_bytes([r[7], r[8], r[9], r[10]]) as i64);
            }
        }
        Ok(out)
    }
}

fn describe(st: &HashMap<Key, i64>) -> String {
    let Some(v) = st.get(&(0x12, 0x04)) else { return "DAC sent no status".into() };
    let peq = if v & 1 == 1 { "PEQ on" } else { "PEQ OFF on the DAC (hold power while switching it on)" };
    let khz = *st.get(&(0x11, 0x07)).unwrap_or(&0) as f64 / 1000.0;
    format!("{peq}, {} kHz, fw 0.{:x}", crate::eq::g(khz), st.get(&(0x12, 0x02)).unwrap_or(&0))
}

/// Background thread: takes the newest target, writes only the values that differ, reports a status line.
pub fn link(rx: Receiver<Target>, status: Sender<String>) {
    let (mut dac, mut sent, mut peq, mut msg): (Option<Dac>, Target, String, String) = (None, Target::new(), String::new(), "not connected yet".into());
    while let Ok(mut target) = rx.recv() {
        while let Ok(newer) = rx.try_recv() {
            target = newer; // only the latest state matters
        }
        let res = (|| -> Result<Option<String>, String> {
            if dac.is_none() {
                let mut d = Dac::open()?; // status only on connect: the DAC shows "PEQ Config N" for every query
                peq = describe(&d.status().map_err(|e| e.to_string())?);
                sent.clear();
                dac = Some(d);
            }
            write(dac.as_mut().unwrap(), &mut sent, &target).map_err(|e| e.to_string())
        })();
        match res {
            Ok(m) => msg = m.unwrap_or(msg),
            Err(e) => (dac, peq, msg) = (None, String::new(), format!("DAC: {e}")),
        }
        let _ = status.send(if peq.is_empty() { msg.clone() } else { format!("{peq}  ·  {msg}") });
    }
}

fn write(dac: &mut Dac, sent: &mut Target, target: &Target) -> std::io::Result<Option<String>> {
    let diff: Vec<(Key, i64)> = target.iter().filter(|(k, v)| sent.get(k) != Some(v)).map(|(k, v)| (*k, *v)).collect();
    if diff.is_empty() {
        return Ok(None);
    }
    // lower the preamp before raising bands, raise it after cutting them: fewer loud blips mid-change
    let pre_down = target[&(0x9c, 1)] < *sent.get(&(0x9c, 1)).unwrap_or(&(1 << 25));
    let mut order = diff.clone();
    order.sort_by_key(|(k, _)| if pre_down { k.0 != 0x9c } else { k.0 == 0x9c });
    let mut bad = 0;
    for (k, v) in &order {
        if dac.send(frame(k.0, k.1, *v))? {
            sent.insert(*k, *v);
        } else {
            bad += 1;
        }
    }
    // A band's new values only take effect when its switch is written again (same for the preamp).
    let cmds: std::collections::BTreeSet<u8> = diff.iter().map(|(k, _)| k.0).collect();
    for cmd in cmds {
        for sub in if cmd == 0x9c { [2, 4] } else { [5, 10] } {
            if !dac.send(frame(cmd, sub, target[&(cmd, sub)]))? {
                bad += 1;
            }
        }
    }
    Ok(Some(format!("{} writes ok{}", diff.len() - bad, if bad > 0 { format!(", {bad} no echo") } else { String::new() })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_layout() {
        assert_eq!(frame(0x9c, 1, preamp_q25(0.0)), [0x22, 0x33, 0x20, 1, 1, 0x9c, 1, 0x02, 0, 0, 0, 0, 0, 0x66, 0x77, 0]);
        assert_eq!(frame(0x91, 3, -6)[7..11], [0xff, 0xff, 0xff, 0xfa]);
    }

    #[test]
    fn off_band_only_clears_enable() {
        let mut bands: Vec<Band> = (0..10).map(Band::default_for).collect();
        bands[0].on = false;
        let t = targets(-3.0, &bands, false);
        assert_eq!(t[&(0x91, 5)], 0);
        assert!(!t.contains_key(&(0x91, 2)));
        assert_eq!(t[&(0x92, 3)], 0);
        assert_eq!(t[&(0x9c, 1)], preamp_q25(-3.0));
        assert_eq!(targets(-3.0, &bands, true)[&(0x9c, 1)], preamp_q25(-3.0)); // EQ off keeps the preamp
    }
}
