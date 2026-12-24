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

/// Append a line to ~/.local/state/topping-peq/hid.log (every frame sent, connects, errors).
pub fn log(line: &str) {
    let path = std::path::PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".local/state/topping-peq/hid.log");
    let _ = std::fs::create_dir_all(path.parent().unwrap());
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > 5 << 20) {
        let _ = std::fs::rename(&path, path.with_extension("log.old")); // keep it bounded: one 5 MB generation
    }
    let t = gtk::glib::DateTime::now_local().and_then(|d| d.format("%H:%M:%S.%f")).map(|s| s.to_string()).unwrap_or_default();
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(f, "{t} {line}");
    }
}

/// One USB connection of a DAC: boot id + the kernel's HID instance (its .NNNN suffix grows on every replug or
/// power cycle). While it's unchanged the DAC still holds what we last sent, so a reopened window needn't rewrite it.
fn connection_id(path: &str) -> String {
    let dev = std::fs::canonicalize(format!("/sys/class/hidraw/{}/device", path.trim_start_matches("/dev/"))).unwrap_or_default();
    let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap_or_default();
    format!("{} {}", boot.trim(), dev.display())
}

fn sent_path() -> std::path::PathBuf {
    std::path::PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".cache/topping-peq/sent.json")
}

/// What we last sent to this connection, if it's the one we saved (else empty: write everything).
/// shortcut: a change made on the DAC itself (front-panel preset switch) isn't seen; reopen after a replug to resync.
fn load_sent(path: &str) -> Target {
    let Ok(v) = std::fs::read_to_string(sent_path()).map_err(|_| ()).and_then(|t| serde_json::from_str::<serde_json::Value>(&t).map_err(|_| ())) else { return Target::new() };
    if v["conn"].as_str() != Some(&connection_id(path)) {
        return Target::new();
    }
    serde_json::from_value::<Vec<(u8, u8, i64)>>(v["sent"].clone()).unwrap_or_default().into_iter().map(|(c, s, x)| ((c, s), x)).collect()
}

fn save_sent(path: &str, sent: &Target) {
    let p = sent_path();
    let _ = std::fs::create_dir_all(p.parent().unwrap());
    let list: Vec<(u8, u8, i64)> = sent.iter().map(|(k, v)| (k.0, k.1, *v)).collect();
    let _ = std::fs::write(p, serde_json::json!({ "conn": connection_id(path), "sent": list }).to_string());
}

/// 16-byte report: 22 33 20 total index cmd sub <int32 BE> 00 00 66 77 00 (the DAC fills the 2 check bytes).
pub fn frame(cmd: u8, sub: u8, val: i64) -> [u8; 16] {
    let v = (val as u32).to_be_bytes();
    [0x22, 0x33, 0x20, 1, 1, cmd, sub, v[0], v[1], v[2], v[3], 0, 0, 0x66, 0x77, 0]
}

pub fn preamp_q25(db: f64) -> i64 {
    (10f64.powf(db / 20.0) * (1u64 << 25) as f64).round() as i64
}

/// What differs between DAC models. Only the D90 III is supported; Topping's other DACs on this USB id
/// (DX1 II, DX5 II, E50 II, DX9 Discrete, D900) take gain in 0.1 dB and a table-based preamp (see eqcaps),
/// so each needs its own profile, checked on the real device, before it is listed here.
pub struct Model {
    pub name: &'static str,      // as the DAC reports it over USB (HID_NAME)
    pub gain_units_per_db: f64,  // the D90 III takes 0.5 dB steps
    pub preamp: fn(f64) -> i64,  // preamp dB -> wire value
}

pub const MODELS: &[Model] = &[Model { name: "Topping D90 III Discrete", gain_units_per_db: 2.0, preamp: preamp_q25 }];

/// A connected Topping DAC on this USB id; `model` is None when it isn't supported yet.
#[derive(Clone, PartialEq)]
pub struct Found {
    pub path: String,
    pub name: String,
    pub model: Option<&'static Model>,
}

impl PartialEq for Model {
    fn eq(&self, o: &Model) -> bool {
        self.name == o.name
    }
}

/// Every Topping DAC on USB id 152a:8750, read from sysfs.
pub fn scan() -> Vec<Found> {
    let mut out: Vec<Found> = std::fs::read_dir("/sys/class/hidraw")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let ue = std::fs::read_to_string(e.path().join("device/uevent")).ok()?;
            if !ue.to_uppercase().contains("HID_ID=0003:0000152A:00008750") {
                return None;
            }
            let name = ue.lines().find_map(|l| l.strip_prefix("HID_NAME=")).unwrap_or("Topping DAC").trim().to_string();
            let model = MODELS.iter().find(|m| m.name == name);
            Some(Found { path: format!("/dev/{}", e.file_name().to_string_lossy()), name, model })
        })
        .collect();
    out.sort_by(|a, b| a.path.cmp(&b.path));
    out
}

/// {(cmd, sub): value} the DAC should hold. A switched-off band only sets its enable, so its values stay put.
/// EQ off keeps the preamp: an A/B at the same volume, only the EQ's shape changes.
pub fn targets(model: &Model, preamp: f64, bands: &[Band], bypass: bool) -> Target {
    let pq = (model.preamp)(preamp);
    let mut out = Target::from([((0x9c, 1), pq), ((0x9c, 2), 1), ((0x9c, 3), pq), ((0x9c, 4), 1)]);
    for (i, cmd) in BAND_CMDS.enumerate() {
        for ch in [LEFT, RIGHT] {
            match bands.get(i) {
                Some(b) if b.on && !bypass => {
                    out.insert((cmd, ch), b.kind as i64);
                    out.insert((cmd, ch + 1), b.fc.round() as i64);
                    out.insert((cmd, ch + 2), (b.gain * model.gain_units_per_db).round() as i64);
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

pub struct Dac {
    f: File,
    reopened: Option<Instant>,
}

impl Dac {
    pub fn open(path: &str) -> Result<Dac, String> {
        let f = OpenOptions::new().read(true).write(true).open(path).map_err(|e| format!("{path}: {e} (udev rule installed?)"))?;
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
                    log(&format!("tx {:02x} {:02x} {:>9} ok", f[5], f[6], i32::from_be_bytes([f[7], f[8], f[9], f[10]])));
                    return Ok(true);
                }
            }
        }
        log(&format!("tx {:02x} {:02x} {:>9} NO ECHO", f[5], f[6], i32::from_be_bytes([f[7], f[8], f[9], f[10]])));
        // After being off or asleep the DAC ignores writes until a session is opened (11 01). At most every 30 s.
        if self.reopened.is_none_or(|t| t.elapsed() > Duration::from_secs(30)) {
            self.reopened = Some(Instant::now());
            log("no echo: reopening the session (11 01)");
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
        let mut raw: Vec<_> = out.iter().map(|(k, v)| format!("{:02x}{:02x}={v}", k.0, k.1)).collect();
        raw.sort();
        log(&format!("status: {} [{}]", describe(&out), raw.join(" ")));
        Ok(out)
    }
}

fn describe(st: &HashMap<Key, i64>) -> String {
    let Some(v) = st.get(&(0x12, 0x04)) else { return "DAC sent no status".into() };
    let peq = if v & 1 == 1 { "PEQ on" } else { "PEQ OFF on the DAC (hold power while switching it on)" };
    let khz = *st.get(&(0x11, 0x07)).unwrap_or(&0) as f64 / 1000.0;
    format!("{peq}, {} kHz, fw 0.{:x}", crate::eq::g(khz), st.get(&(0x12, 0x02)).unwrap_or(&0))
}

pub enum Msg {
    Use(Option<String>), // the hidraw path of the DAC to talk to (None: none)
    Set(Target),
}

/// Background thread: talks to the chosen DAC, writes only the values that differ, reports a status line.
pub fn link(rx: Receiver<Msg>, status: Sender<String>) {
    let (mut dac, mut sent, mut peq, mut msg): (Option<Dac>, Target, String, String) = (None, Target::new(), String::new(), "not connected yet".into());
    let (mut path, mut target): (Option<String>, Option<Target>) = (None, None);
    // Every write makes the DAC reload filters; during a drag that's dozens a second, which crackles at high
    // sample rates. So write at most one batch per GAP, always the newest values.
    const GAP: Duration = Duration::from_millis(120);
    let mut last = Instant::now() - GAP;
    while let Ok(m) = rx.recv() {
        if let Some(left) = GAP.checked_sub(last.elapsed()) {
            std::thread::sleep(left); // let a drag's intermediate states pile up; only the latest is written
        }
        for m in std::iter::once(m).chain(std::iter::from_fn(|| rx.try_recv().ok())) {
            match m {
                Msg::Use(p) if p != path => {
                    log(&format!("use DAC {p:?} (was {path:?})"));
                    (path, dac) = (p, None)
                } // another DAC: connect afresh, write everything
                Msg::Use(_) => {}
                Msg::Set(t) => target = Some(t), // only the latest state matters
            }
        }
        let (Some(p), Some(target)) = (path.clone(), target.clone()) else {
            // nothing to say yet: the window shows why there's no DAC, and the first write reports the connection
            continue;
        };
        let res = (|| -> Result<Option<String>, String> {
            if dac.is_none() {
                log(&format!("connect {p}"));
                let mut d = Dac::open(&p)?; // status only on connect: the DAC shows "PEQ Config N" for every query
                peq = describe(&d.status().map_err(|e| e.to_string())?);
                sent = load_sent(&p);
                msg = "in sync".into(); // replaced by "N writes ok" if anything differs
                log(&format!("{} values known from the last session on this connection", sent.len()));
                dac = Some(d);
            }
            let r = write(dac.as_mut().unwrap(), &mut sent, &target).map_err(|e| e.to_string());
            save_sent(&p, &sent);
            r
        })();
        last = Instant::now();
        match res {
            Ok(m) => msg = m.unwrap_or(msg),
            Err(e) => {
                log(&format!("error: {e}: dropping the connection"));
                (dac, peq, msg) = (None, String::new(), format!("DAC: {e}"))
            }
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
    log(&format!("batch: {} changed values", diff.len()));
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
        let m = &MODELS[0];
        let t = targets(m, -3.0, &bands, false);
        assert_eq!(t[&(0x91, 5)], 0);
        assert!(!t.contains_key(&(0x91, 2)));
        assert_eq!(t[&(0x92, 3)], 0);
        assert_eq!(t[&(0x9c, 1)], preamp_q25(-3.0));
        assert_eq!(targets(m, -3.0, &bands, true)[&(0x9c, 1)], preamp_q25(-3.0)); // EQ off keeps the preamp
        bands[1].gain = -6.0;
        assert_eq!(targets(m, 0.0, &bands, false)[&(0x92, 3)], -12); // D90 III: 0.5 dB steps
    }
}
