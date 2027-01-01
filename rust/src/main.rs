//! HardEQ: GTK4 window for the built-in parametric EQ of the Topping D90 III Discrete.
//! Drag band dots on the graph, turn knobs in the band strip; edits go to the DAC live, only changed values.
//! Redraws follow the display's frame clock, so dragging and the live spectrum run at the screen's refresh rate.
mod dac;
mod eq;
mod fit;
mod gpu;
mod spectrum;

use adw::prelude::*;
use eq::{Band, DEFAULT_HZ, SHORT_TYPES, TYPE_NAMES, fmt_hz, g};
use fit::Curve;
use gpu::Rgb;
use gtk::{cairo, gdk, glib};
use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

const DB_RANGE: f64 = 15.0;
const HIT: f64 = 16.0;
const LEGEND_H: f64 = 30.0; // strip above the plot for the legend, so it never covers a curve
const NONE: &str = "(none)";
// one colour per band, as on a mixing console: the band's knobs, dot and fill share it
const BAND_RGB: [(f64, f64, f64); 10] = [
    (0.95, 0.35, 0.35), (1.0, 0.6, 0.2), (0.95, 0.85, 0.25), (0.55, 0.85, 0.3), (0.25, 0.8, 0.6),
    (0.3, 0.75, 0.95), (0.4, 0.5, 1.0), (0.65, 0.45, 1.0), (0.9, 0.4, 0.85), (0.95, 0.5, 0.6),
];
const SENT: (f64, f64, f64) = (0.35, 0.85, 0.75);
const AFTER: (f64, f64, f64) = (0.55, 0.7, 1.0);
const YELLOW: (f64, f64, f64) = (1.0, 0.85, 0.2);
const GREY: (f64, f64, f64) = (0.6, 0.6, 0.65);
const WHITE: (f64, f64, f64) = (1.0, 1.0, 1.0);
const LEGEND: [(&str, (f64, f64, f64), &str); 6] = [
    ("EQ total", YELLOW, "What the EQ does: all bands added up (preamp not included)"),
    ("Music, after EQ", AFTER, "Live spectrum of what's playing, as the EQ reshapes it"),
    ("Music, before EQ", SENT, "Live spectrum of what the computer sends to the DAC, untouched"),
    ("Headphones (measured)", GREY, "Your headphones' measured response, without EQ"),
    ("With EQ", WHITE, "What your headphones should measure with this EQ"),
    ("Target", WHITE, "The sound you're aiming for: get 'With EQ' onto this line"),
];

fn home(p: &str) -> PathBuf {
    PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(p)
}
fn save_path() -> PathBuf { home(".config/hardeq/eq.txt") }
fn prefs_path() -> PathBuf { home(".config/hardeq/gui.json") }
fn history_path() -> PathBuf { home(".config/hardeq/history.json") }
fn presets_dir() -> PathBuf { home(".config/hardeq/presets") }
fn curves_dir() -> PathBuf { home(".local/share/hardeq/curves") }
/// Curve names (CSV stems) in curves/<folder>, sorted, with "(none)" first.
/// Curves live in <folder>/<type>/<name>.csv (type: in-ear, over-ear, any...) or loose in <folder>/ (type unknown).
/// Returns (name, type, path); type is "" for loose files.
fn curve_files(folder: &str) -> Vec<(String, String, PathBuf)> {
    let csvs = |dir: &std::path::Path| -> Vec<PathBuf> {
        std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "csv")).collect()
    };
    let root = curves_dir().join(folder);
    let mut out: Vec<(String, String, PathBuf)> = csvs(&root).into_iter().map(|p| (String::new(), p)).chain(
        std::fs::read_dir(&root).into_iter().flatten().flatten().filter(|e| e.path().is_dir())
            .flat_map(|e| { let ty = e.file_name().to_string_lossy().to_string(); csvs(&e.path()).into_iter().map(move |p| (ty.clone(), p)) }),
    ).map(|(ty, p)| (p.file_stem().unwrap_or_default().to_string_lossy().to_string(), ty, p)).collect();
    out.sort_by_key(|c| c.0.to_lowercase());
    out
}

/// Menu names: with a type, only curves of that type, "any" and untyped ones (everything if that type has no folder).
fn curve_list(folder: &str, ty: &str) -> Vec<String> {
    let files = curve_files(folder);
    let ty = if files.iter().any(|c| c.1 == ty) { ty } else { "" };
    let mut names: Vec<String> = files.into_iter().filter(|c| ty.is_empty() || c.1.is_empty() || c.1 == ty || c.1 == "any").map(|c| c.0).collect();
    names.dedup();
    names.insert(0, NONE.into());
    names
}

fn curve_path(folder: &str, name: &str) -> Option<PathBuf> {
    curve_files(folder).into_iter().find(|c| c.0 == name).map(|c| c.2)
}

/// "in-ear" / "over-ear" / "" from the folder the headphones' curve sits in.
fn curve_type(folder: &str, name: &str) -> String {
    curve_files(folder).into_iter().find(|c| c.0 == name).map(|c| c.1).unwrap_or_default()
}

/// AutoEQ result paths name the type: "Super Review/in-ear/...", "crinacle/711 in-ear/...".
fn autoeq_type(path: &str) -> &'static str {
    ["in-ear", "over-ear", "earbud"].into_iter().find(|t| path.contains(t)).unwrap_or("")
}

/// One line under the Target menu: what the target sounds like and which measuring rig it's for.
fn target_about(name: &str) -> String {
    let n = name.to_lowercase();
    let known: &[(&str, &str)] = &[
        ("harman in-ear 2019 without bass", "Harman 2019 without its bass boost: flatter, leaner low end."),
        ("harman in-ear 2019", "Harman's research target for IEMs, the one most listeners preferred in blind tests: warm bass shelf and a peak near 3 kHz."),
        ("autoeq in-ear", "AutoEq's default in-ear target: Harman 2019 with a bit less bass and treble."),
        ("oratory1990 in-ear", "oratory1990's Harman-based in-ear target, the one his EQ presets use."),
        ("diffuse field iso", "Neutral reference: how a flat speaker sounds in a diffuse room. No bass boost, brighter than Harman."),
        ("harman over-ear 2018", "Harman's research target for over-ears: bass shelf and a gentle treble roll-off."),
        ("harman 2018 wo. bass", "Harman 2018 without its bass boost."),
        ("flat", "A straight line. Auto-fit would flatten the measurement, which sounds thin and bright: for reference only."),
        ("rtings", "The target Rtings scores headphones against."),
        ("soundguys", "The target SoundGuys reviews against."),
    ];
    let about = known.iter().find(|(k, _)| n.contains(k)).map(|(_, a)| *a).unwrap_or("");
    let rig = if n.contains("5128") || n.contains("jm-1 df") {
        "Made for B&K 5128 measurements: on 711 measurements (most in-ear ones, including Super Review, Filk and Kazi) the treble comes out wrong."
    } else if n.contains("711") {
        "For 711 coupler measurements."
    } else if n.contains("kb50") || n.contains("kemar") {
        "For GRAS KEMAR measurements (KB50xx pinna)."
    } else { "" };
    [about, rig].iter().filter(|t| !t.is_empty()).copied().collect::<Vec<_>>().join(" ")
}

fn curve_dd(names: &[String]) -> gtk::DropDown {
    let dd = gtk::DropDown::from_strings(&names.iter().map(String::as_str).collect::<Vec<_>>());
    dd.set_factory(Some(&short_factory(30)));
    dd.set_list_factory(Some(&short_factory(80)));
    dd.set_enable_search(true); // type to filter the 467 headphones
    dd.set_search_match_mode(gtk::StringFilterMatchMode::Substring); // "99" must find "Meze 99"
    dd.set_expression(Some(gtk::PropertyExpression::new(gtk::StringObject::static_type(), None::<gtk::Expression>, "string")));
    dd
}

fn dd_text(dd: &gtk::DropDown) -> String {
    dd.selected_item().and_then(|o| o.downcast::<gtk::StringObject>().ok()).map(|o| o.string().to_string()).unwrap_or_else(|| NONE.into())
}

/// A preset's headphones, from its "# Headphones: ..." line (None: for any headphones).
fn preset_headphones(text: &str) -> Option<String> {
    text.lines().find_map(|l| l.strip_prefix("# Headphones:")).map(|h| h.trim().to_string()).filter(|h| !h.is_empty())
}

/// Above this the D90's PEQ doesn't apply: Topping Tune 1.16 shows "PEQ does not support the current sampling rate" for rate > 192000.
const PEQ_MAX_HZ: u32 = 192_000;

/// The rate in a `pactl list short sinks` line: "... s32le 2ch 352800Hz RUNNING".
fn sink_rate(line: &str) -> Option<u32> {
    line.split_whitespace().find_map(|w| w.strip_suffix("Hz")?.parse().ok())
}

/// Replace the first "<number> kHz" in a status line with `hz`.
fn live_rate(status: &str, hz: u32) -> String {
    let Some(end) = status.find(" kHz") else { return status.to_string() };
    let start = status[..end].rfind(|c: char| !(c.is_ascii_digit() || c == '.')).map_or(0, |i| i + 1);
    format!("{}{}{}", &status[..start], g(hz as f64 / 1000.0), &status[end..])
}

/// One AutoEQ result: name, path under results/ (URL-encoded), who measured it.
#[derive(Clone)]
struct AutoEq { name: String, path: String, by: String }

/// Lines of AutoEQ's results/INDEX.md: "- [Name](./Kazi/in-ear/Name%20enc) by Kazi on rig".
fn parse_autoeq_index(md: &str) -> Vec<AutoEq> {
    md.lines()
        .filter_map(|l| {
            let l = l.strip_prefix("- [")?;
            let (name, rest) = l.split_once("](./")?;
            let (path, by) = rest.rsplit_once(") by ")?;
            // AutoEQ publishes crinacle's EQ results but not his measurement CSVs: those downloads all 404
            if path.starts_with("crinacle/") {
                return None;
            }
            Some(AutoEq { name: name.into(), path: path.into(), by: by.trim().into() })
        })
        .collect()
}

const AUTOEQ_RAW: &str = "https://raw.githubusercontent.com/jaakkopasanen/AutoEq/master/results/";

/// curl a URL into a file, off the UI thread; Err carries curl's message.
async fn fetch(url: String, to: PathBuf) -> Result<(), String> {
    if let Some(d) = to.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    let tmp = to.with_extension("part");
    let argv = ["curl", "-sfL", "--max-time", "60", "-o", tmp.to_str().unwrap_or_default(), &url];
    let proc = gtk::gio::Subprocess::newv(&argv.map(std::ffi::OsStr::new), gtk::gio::SubprocessFlags::STDERR_PIPE).map_err(|e| e.to_string())?;
    proc.wait_future().await.map_err(|e| e.to_string())?;
    if !proc.is_successful() {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("download failed (curl exit {})", proc.exit_status()));
    }
    std::fs::rename(&tmp, &to).map_err(|e| e.to_string())
}

fn tunings_dir() -> PathBuf { PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../tunings")) }

/// Copy the repo's tunings into the presets folder once, so every preset is the user's own (deletable).
/// shortcut: runs once per presets folder, so a tuning added to the repo later isn't copied; copy it by hand or add a per-file list.
fn seed_presets() {
    let marker = presets_dir().join(".tunings-copied");
    if marker.exists() {
        return;
    }
    let _ = std::fs::create_dir_all(presets_dir());
    for e in std::fs::read_dir(tunings_dir()).into_iter().flatten().flatten() {
        let to = presets_dir().join(e.file_name());
        if e.path().extension().is_some_and(|x| x == "txt") && !to.exists() {
            let _ = std::fs::copy(e.path(), to);
        }
    }
    let _ = std::fs::write(marker, "");
}

/// Topping's built-in D90 presets, as the DAC's preset dump (11 13) reports them. Written once as ordinary presets.
const TOPPING_PRESETS: [(&str, &str); 5] = [
    ("Topping Bass 1", "Preamp: -3.0 dB\nFilter 1: ON LSC Fc 150 Hz Gain 3.0 dB Q 0.71\n"),
    ("Topping Bass 2", "Preamp: -6.0 dB\nFilter 1: ON LSC Fc 150 Hz Gain 6.0 dB Q 0.71\n"),
    ("Topping Airy", "Preamp: -2.0 dB\nFilter 1: ON HSC Fc 4000 Hz Gain 2.0 dB Q 0.50\n"),
    ("Topping Warm", "Preamp: 0.0 dB\nFilter 1: ON HSC Fc 4000 Hz Gain -2.0 dB Q 0.50\n"),
    ("Topping Dynamic", "Preamp: -3.0 dB\nFilter 1: ON LSC Fc 150 Hz Gain 3.0 dB Q 0.71\nFilter 2: ON HSC Fc 4000 Hz Gain 2.0 dB Q 0.50\n"),
];

fn seed_topping_presets() {
    let marker = presets_dir().join(".topping-copied");
    if marker.exists() {
        return; // once: a deleted one stays deleted
    }
    for (name, text) in TOPPING_PRESETS {
        let to = presets_dir().join(format!("{name}.txt"));
        if !to.exists() {
            write_file(&to, &format!("# Topping built-in preset (from the D90)\n{text}"));
        }
    }
    let _ = std::fs::write(marker, "");
}

fn write_file(p: &PathBuf, text: &str) {
    if let Some(d) = p.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    let _ = std::fs::write(p, text);
}

fn now_stamp() -> String {
    glib::DateTime::now_local().and_then(|d| d.format("%Y-%m-%d %H:%M:%S")).map(|s| s.to_string()).unwrap_or_default()
}

#[derive(Clone, PartialEq)]
struct Snap {
    preamp: f64,
    bands: Vec<Band>,
    auto: bool,
}

struct Entry {
    snap: Snap,
    text: String,
    at: String,
}

/// Mutable state. Widgets live in `Ui`; never call into GTK while this is borrowed (handlers borrow it too).
struct State {
    preamp: f64,
    bands: Vec<Band>,
    sel: usize,
    grab: Option<(usize, f64, f64)>, // band, drag origin x, y
    hover: Option<usize>,
    focus: Option<&'static str>,
    legend_rows: Vec<(&'static str, f64, f64)>,
    status: String,      // last status line from the DAC link
    rate: Option<u32>,   // the DAC's rate as PipeWire runs it now (live; the DAC's own report is read rarely)
    hidden: Vec<String>, // legend lines switched off by clicking their key (kept in gui.json)
    curves: [Option<Curve>; 2], // headphones, target
    curve_names: [String; 2],
    max_boost: f64,
    hist: Vec<Entry>,
    pos: usize,
    pending: Option<glib::SourceId>,
    note: Option<String>,
    restoring: bool,
    cache: Option<(i32, bool, Vec<Band>, Vec<f64>, Vec<Option<Vec<f64>>>)>, // w, bypass, bands -> eq per px, each band per 2 px
    meter_text_at: Option<Instant>,
    layer: Option<(String, gtk::gdk::Texture)>, // the cached static part of the graph
    fps: (u32, Instant, f64), // repaints counted this second, when it started, last second's rate
    preview: Option<(f64, Vec<Band>, bool)>, // EQ to restore when an Auto-fit preview ends
    dacs: Vec<dac::Found>,                // connected Topping DACs, as listed in the DAC menu
    model: Option<&'static dac::Model>,  // the chosen DAC's model; None = nothing to write to
    fading: bool,    // no new audio, but the displayed spectrum is still fading out
    shown: Vec<f64>, // spectrum as displayed: eases toward the newest data every frame, so motion is smooth at any data rate
}

struct Ui {
    win: adw::ApplicationWindow,
    title: gtk::Label, // status line under the headphones
    rate_warn: gtk::Label, // shown when the DAC plays faster than its PEQ handles
    route_warn: gtk::Box,  // card over the graph when the default output isn't the DAC
    graph: gpu::Canvas,
    meter: gtk::DrawingArea,
    meter_text: gtk::Label,
    eq_on: gtk::Switch,
    auto: gtk::CheckButton,
    pre: gtk::SpinButton,
    pre_btn: gtk::MenuButton,
    explain: gtk::Label,
    strips: Vec<(gtk::Box, gtk::ToggleButton, gtk::DropDown, Vec<gtk::DrawingArea>)>,
    hist_list: gtk::ListBox,
    preset_list: gtk::ListBox,
    preset_name: gtk::Entry,
    presets_btn: gtk::MenuButton,
    fit_btn: gtk::Button,
    fit_report: gtk::Label,
    dac_dd: gtk::DropDown,
    hp_dd: gtk::DropDown,
    preset_all: gtk::CheckButton,
}

struct App {
    s: RefCell<State>,
    ui: Ui,
    quiet: Cell<bool>, // set while the code itself updates widgets, so their signals don't count as edits
    spec: Arc<Mutex<spectrum::Spec>>,
    link: mpsc::Sender<dac::Msg>,
}

type A = Rc<App>;

// ---------- coordinates ----------
fn x_of(hz: f64, w: f64) -> f64 { (hz / 20.0).ln() / 1000f64.ln() * w }
fn hz_of(x: f64, w: f64) -> f64 { (20.0 * 1000f64.powf(x / w.max(1.0))).clamp(20.0, 20000.0) }
fn y_of(db: f64, h: f64) -> f64 { LEGEND_H + (1.0 - (db + DB_RANGE) / (2.0 * DB_RANGE)) * (h - LEGEND_H) }
fn db_of(y: f64, h: f64) -> f64 { DB_RANGE - 2.0 * DB_RANGE * (y - LEGEND_H) / (h - LEGEND_H).max(1.0) }
fn dot_y(b: &Band, h: f64) -> f64 { y_of(if b.has_gain() { b.gain } else { 0.0 }, h) } // pass filters sit on 0 dB

fn nearest(bands: &[Band], x: f64, y: f64, w: f64, h: f64) -> Option<usize> {
    let (d, i) = bands.iter().enumerate().map(|(i, b)| ((x - x_of(b.fc, w)).hypot(y - dot_y(b, h)), i)).min_by(|a, b| a.0.total_cmp(&b.0))?;
    (d < HIT).then_some(i)
}

fn rgba(cr: &cairo::Context, c: (f64, f64, f64), a: f64) { cr.set_source_rgba(c.0, c.1, c.2, a); }

fn text_w(cr: &cairo::Context, t: &str) -> (f64, f64, f64) {
    cr.text_extents(t).map(|e| (e.width(), e.x_bearing(), e.height())).unwrap_or((0.0, 0.0, 0.0))
}

impl App {
    fn bypass(&self) -> bool { !self.ui.eq_on.is_active() }

    /// Recompute what follows from the bands, push to the DAC, save, and log to History after a pause.
    fn changed(self: &A, save: bool) {
        let auto = self.ui.auto.is_active();
        let bypass = self.bypass();
        let (preamp, bands, label, restoring) = {
            let mut s = self.s.borrow_mut();
            s.max_boost = (0..=200).map(|k| eq::response_db(20.0 * 1000f64.powf(k as f64 / 200.0), &s.bands)).fold(0.0, f64::max);
            if auto {
                s.preamp = (-(s.max_boost * 2.0).ceil() / 2.0).clamp(-30.0, 0.0); // loudest point of the curve at 0 dB
            }
            let label = format!("{}{:.1} dB", if s.preamp > 0.0 { "+" } else { "" }, s.preamp);
            (s.preamp, s.bands.clone(), label, s.restoring)
        };
        self.quiet.set(true);
        if auto {
            self.ui.pre.set_value(preamp);
        }
        self.quiet.set(false);
        self.ui.pre.set_sensitive(!auto);
        if let Some(b) = self.ui.pre_btn.child() {
            // stacked: tag on top (AUTO in accent, or PREAMP dimmed), value below
            if let (Some(tag), Some(val)) = (b.first_child().and_then(|w| w.downcast::<gtk::Label>().ok()), b.last_child().and_then(|w| w.downcast::<gtk::Label>().ok())) {
                tag.set_text(if auto { "AUTO" } else { "PREAMP" });
                tag.set_css_classes(if auto { &["pre-tag", "accent"] } else { &["pre-tag", "dim-label"] });
                val.set_text(&label);
                // spread the tag's letters so it spans exactly the value's width (CSS letter-spacing can't fit a width)
                let (t, w) = (tag.text().to_string(), |l: &gtk::Label, t: &str| l.create_pango_layout(Some(t)).pixel_size().0);
                let gaps = t.chars().count().saturating_sub(1).max(1) as i32;
                // capped: a short tag spread wide over a long number reads as loose letters
                let sp = (((w(&val, &label) - w(&tag, &t)).max(0) * gtk::pango::SCALE) / gaps).min(2 * gtk::pango::SCALE);
                let attrs = gtk::pango::AttrList::new();
                attrs.insert(gtk::pango::AttrInt::new_letter_spacing(sp));
                tag.set_attributes(Some(&attrs));
            }
        }
        self.ui.pre_btn.set_tooltip_text(Some(&format!("Preamp {label}{}: overall volume before the EQ", if auto { " (auto: keeps boosts from clipping)" } else { "" })));
        self.ui.explain.set_visible(false); // only shows a preset load error
        self.refresh();
        self.ui.graph.queue_draw();
        if let Some(m) = self.s.borrow().model {
            let _ = self.link.send(dac::Msg::Set(dac::targets(m, preamp, &bands, bypass)));
        }
        if save {
            write_file(&save_path(), &eq::dump(preamp, &bands));
            if !restoring {
                let app = self.clone();
                let old = self.s.borrow_mut().pending.replace(glib::timeout_add_local_once(Duration::from_millis(700), move || {
                    app.s.borrow_mut().pending = None;
                    app.record();
                }));
                if let Some(id) = old {
                    id.remove();
                }
            }
        }
    }

    /// Bring the band strips in line with the bands.
    fn refresh(&self) {
        let (bands, sel) = { let s = self.s.borrow(); (s.bands.clone(), s.sel) };
        self.quiet.set(true);
        for (i, (col, on, ty, knobs)) in self.ui.strips.iter().enumerate() {
            on.set_active(bands[i].on);
            if bands[i].on { col.remove_css_class("off") } else { col.add_css_class("off") } // faded: plain to see which bands do nothing
            ty.set_selected(bands[i].kind as u32 - 1);
            if i == sel { col.add_css_class("selected") } else { col.remove_css_class("selected") }
            knobs.iter().for_each(|k| k.queue_draw());
        }
        self.quiet.set(false);
    }

    fn select(&self, i: usize) {
        if self.s.borrow().sel != i {
            self.s.borrow_mut().sel = i;
            self.refresh();
            self.ui.graph.queue_draw();
        }
    }

    fn edit(self: &A, i: usize, f: impl FnOnce(&mut Band)) {
        f(&mut self.s.borrow_mut().bands[i]);
        self.select(i);
        self.changed(true);
    }

    fn snap(&self) -> Snap {
        let s = self.s.borrow();
        Snap { preamp: s.preamp, bands: s.bands.clone(), auto: self.ui.auto.is_active() }
    }

    fn record(self: &A) {
        let st = self.snap();
        {
            let mut s = self.s.borrow_mut();
            if s.hist.get(s.pos).is_some_and(|e| e.snap == st) {
                s.note = None; // nothing changed: don't let the label stick to the next real change
                return;
            }
            let text = match (s.note.take(), s.hist.get(s.pos)) {
                (Some(n), _) => n,
                (None, Some(e)) => eq::describe_change(&e.snap.bands, e.snap.auto, &st.bands, st.auto),
                (None, None) => "opened".into(),
            };
            let keep = if s.hist.is_empty() { 0 } else { s.pos + 1 };
            s.hist.truncate(keep); // a new change after undo drops the redo branch
            s.hist.push(Entry { snap: st, text, at: now_stamp() });
            let extra = s.hist.len().saturating_sub(500);
            s.hist.drain(..extra);
            s.pos = s.hist.len() - 1;
        }
        self.fill_history();
        self.save_history();
    }

    fn save_history(&self) {
        let s = self.s.borrow();
        let entries: Vec<serde_json::Value> = s
            .hist
            .iter()
            .map(|e| {
                let bands: Vec<serde_json::Value> = e.snap.bands.iter().map(|b| serde_json::json!([b.kind, b.fc, b.gain, b.q, b.on])).collect();
                serde_json::json!([[e.snap.preamp, bands, e.snap.auto], e.text, e.at])
            })
            .collect();
        write_file(&history_path(), &serde_json::json!({"pos": s.pos, "entries": entries}).to_string());
    }

    fn goto(self: &A, i: usize) {
        if i >= self.s.borrow().hist.len() || i == self.s.borrow().pos {
            return;
        }
        let pending = self.s.borrow_mut().pending.take();
        if let Some(id) = pending {
            id.remove(); // a change still waiting to be logged goes in first
            self.record();
        }
        let snap = {
            let mut s = self.s.borrow_mut();
            s.pos = i;
            s.restoring = true;
            let snap = s.hist[i].snap.clone();
            s.bands = snap.bands.clone();
            s.preamp = snap.preamp;
            snap
        };
        self.quiet.set(true);
        self.ui.auto.set_active(snap.auto);
        self.ui.pre.set_value(snap.preamp);
        self.quiet.set(false);
        self.changed(true);
        self.s.borrow_mut().restoring = false;
        self.fill_history();
        self.save_history();
    }

    fn fill_history(&self) {
        let list = &self.ui.hist_list;
        list.remove_all();
        let s = self.s.borrow();
        let today = now_stamp().get(..10).unwrap_or("").to_string();
        for i in (0..s.hist.len()).rev() {
            let e = &s.hist[i];
            let (day, clock) = e.at.split_once(' ').unwrap_or(("", &e.at));
            let when = if day == today || day.is_empty() { clock.get(..5).unwrap_or(clock).to_string() } else { format!("{} {}", day.get(5..).unwrap_or(day), clock.get(..5).unwrap_or(clock)) };
            let b = gtk::Box::builder().spacing(10).margin_top(4).margin_bottom(4).margin_start(8).margin_end(8).build();
            b.append(&gtk::Label::builder().label(when).css_classes(["dim-label", "numeric"]).width_chars(12).xalign(0.0).build());
            let cls: &[&str] = if i == s.pos { &["heading"] } else if i < s.pos { &[] } else { &["dim-label"] };
            b.append(&gtk::Label::builder().label(&e.text).xalign(0.0).hexpand(true).wrap(true).css_classes(cls).build());
            if i == s.pos {
                b.append(&gtk::Label::builder().label("now").css_classes(["accent"]).build());
            }
            list.append(&b);
        }
    }

    fn fill_presets(self: &A) {
        let list = &self.ui.preset_list;
        list.remove_all();
        let txts = |d: PathBuf| -> Vec<PathBuf> {
            let mut v: Vec<PathBuf> = std::fs::read_dir(d).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "txt")).collect();
            v.sort();
            v
        };
        let hp = self.s.borrow().curve_names[0].clone();
        let all = self.ui.preset_all.is_active();
        // shown: presets for these headphones (a tag may be a prefix: "AFUL MagicOne" fits "AFUL MagicOne (Kazi)") and untagged ones
        let files: Vec<(PathBuf, Option<String>)> = txts(presets_dir()).into_iter()
            .map(|p| { let tag = std::fs::read_to_string(&p).ok().as_deref().and_then(preset_headphones); (p, tag) })
            .filter(|(_, tag)| all || tag.as_ref().is_none_or(|t| hp.starts_with(t.as_str())))
            .collect();
        if files.is_empty() {
            let msg = if hp == NONE { "No presets yet: name the current EQ above and Save" } else { "No presets for these headphones yet: name the current EQ above and Save" };
            list.append(&gtk::Label::builder().label(msg).css_classes(["dim-label"]).wrap(true).margin_top(8).margin_bottom(8).build());
        }
        for (path, tag) in files {
            let stem = path.file_stem().unwrap_or_default().to_string_lossy().to_string();
            let row = gtk::Box::builder().spacing(6).margin_start(6).margin_end(6).margin_top(2).margin_bottom(2).build();
            let other = tag.as_ref().filter(|t| !hp.starts_with(t.as_str())).map(|t| format!("  <span alpha=\"55%\">{}</span>", glib::markup_escape_text(t))).unwrap_or_default();
            let lbl = gtk::Label::builder().label(format!("{}{other}", glib::markup_escape_text(&stem))).use_markup(true).xalign(0.0).ellipsize(gtk::pango::EllipsizeMode::End).build();
            let load = gtk::Button::builder().child(&lbl).hexpand(true).css_classes(["flat"]).build();
            let (app, p, st) = (self.clone(), path.clone(), stem.clone());
            load.connect_clicked(move |_| app.load_preset(&p, &st));
            // hover = preview (seen and heard), leave = back to your EQ
            let hover = gtk::EventControllerMotion::new();
            {
                let (app, p) = (self.clone(), path.clone());
                hover.connect_enter(move |_, _, _| {
                    if let Ok((pre, bands)) = std::fs::read_to_string(&p).map_err(|e| e.to_string()).and_then(|t| eq::parse(&t)) {
                        app.preview_start(bands, Some(pre));
                    }
                });
            }
            { let app = self.clone(); hover.connect_leave(move |_| app.preview_end()); }
            load.add_controller(hover);
            load.set_tooltip_text(Some("hover to preview · click to load"));
            row.append(&load);
            {
                let rm = gtk::Button::builder().icon_name("user-trash-symbolic").css_classes(["flat"]).tooltip_text(format!("Delete {stem}")).build();
                let app = self.clone();
                rm.connect_clicked(move |_| {
                    let _ = std::fs::remove_file(&path);
                    app.fill_presets();
                });
                row.append(&rm);
            }
            list.append(&row);
        }
    }

    fn load_preset(self: &A, path: &PathBuf, stem: &str) {
        match std::fs::read_to_string(path).map_err(|e| e.to_string()).and_then(|t| eq::parse(&t)) {
            Err(e) => {
                self.ui.explain.set_text(&format!("Could not load {stem}: {e}"));
                self.ui.explain.set_visible(true);
            }
            Ok((preamp, bands)) => {
                {
                    let mut s = self.s.borrow_mut();
                    s.preview = None; // loading for real: the hover preview's restore point no longer applies
                    s.bands = bands;
                    s.preamp = preamp;
                    s.note = Some(format!("loaded preset “{stem}”"));
                }
                self.quiet.set(true);
                self.ui.pre.set_value(preamp);
                self.quiet.set(false);
                self.ui.presets_btn.popdown();
                self.changed(true);
            }
        }
    }

    /// Rescan for DACs; rebuild the DAC menu when the set changed, keeping the chosen one if it's still there.
    fn scan_dacs(self: &A) {
        let found = dac::scan();
        if found == self.s.borrow().dacs {
            return;
        }
        let keep = { let s = self.s.borrow(); s.dacs.get(self.ui.dac_dd.selected() as usize).map(|d| d.path.clone()) };
        let pick = found.iter().position(|d| Some(&d.path) == keep.as_ref()).or_else(|| found.iter().position(|d| d.model.is_some())).unwrap_or(0);
        let names: Vec<String> = if found.is_empty() {
            vec!["No DAC found".into()]
        } else {
            found.iter().map(|d| if d.model.is_some() { d.name.clone() } else { format!("{} (not supported yet)", d.name) }).collect()
        };
        let show = found.len() > 1 || found.iter().any(|d| d.model.is_none());
        self.s.borrow_mut().dacs = found;
        self.quiet.set(true);
        self.ui.dac_dd.set_model(Some(&gtk::StringList::new(&names.iter().map(String::as_str).collect::<Vec<_>>())));
        self.ui.dac_dd.set_selected(pick as u32);
        self.ui.dac_dd.set_visible(show);
        self.quiet.set(false);
        self.use_dac();
    }

    /// Warn when PipeWire runs the DAC above PEQ_MAX_HZ: the DAC may then play without the EQ.
    /// shortcut: runs pactl on the UI thread every 2 s (a few ms); move to an async subprocess if it ever stutters.
    fn check_rate(&self) {
        let sinks = std::process::Command::new("pactl").args(["list", "short", "sinks"]).output().map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default();
        let rate = sinks.lines().find(|l| l.contains("Topping") && l.contains("RUNNING")).and_then(sink_rate);
        // Only warn when the DAC is there but something else is the default output; "no DAC" is already in the status line.
        let elsewhere = sinks.contains("Topping") && std::process::Command::new("pactl").arg("get-default-sink").output()
            .is_ok_and(|o| !String::from_utf8_lossy(&o.stdout).contains("Topping"));
        if rate != self.s.borrow().rate {
            self.s.borrow_mut().rate = rate;
            self.show_status();
        }
        match rate.filter(|r| *r > PEQ_MAX_HZ) {
            Some(r) => {
                self.ui.rate_warn.set_text(&format!("⚠ playing at {} kHz: PEQ is off above {} kHz", g(r as f64 / 1000.0), PEQ_MAX_HZ / 1000));
                self.ui.rate_warn.set_tooltip_text(Some("The D90's PEQ only works up to 192 kHz (Topping Tune says the same). Cap the DAC's rate in WirePlumber to keep the EQ."));
                self.ui.rate_warn.set_visible(true);
            }
            None => self.ui.rate_warn.set_visible(false),
        }
        self.ui.route_warn.set_visible(elsewhere);
    }

    /// The link's status line, with its rate swapped for PipeWire's live one.
    fn show_status(&self) {
        let s = self.s.borrow();
        self.ui.title.set_text(&match s.rate {
            Some(r) => live_rate(&s.status, r),
            None => s.status.clone(),
        });
    }

    /// Talk to the DAC chosen in the menu (only a supported model is written to).
    fn use_dac(self: &A) {
        let chosen = self.s.borrow().dacs.get(self.ui.dac_dd.selected() as usize).cloned();
        let model = chosen.as_ref().and_then(|d| d.model);
        self.s.borrow_mut().model = model;
        let _ = self.link.send(dac::Msg::Use(model.and(chosen.as_ref().map(|d| d.path.clone()))));
        match (&chosen, model) {
            (None, _) => self.ui.title.set_text("no Topping DAC found: plugged in, and not passed to a VM?"),
            (Some(d), None) => self.ui.title.set_text(&format!("{} isn't supported yet: nothing is sent to it", d.name)),
            _ => self.changed(false),
        }
    }

    fn update_fit_btn(&self) {
        let ready = { let s = self.s.borrow(); s.curves[0].is_some() && s.curves[1].is_some() };
        self.ui.fit_btn.set_sensitive(ready);
        self.ui.fit_report.set_text(if ready { "hold to preview · click to apply" } else { "pick headphones and a target to auto-fit" });
    }

    /// The fitted 10 bands for the chosen headphones and target, unused ones switched off.
    fn fitted(&self) -> Option<(Vec<Band>, String)> {
        let (mut bands, report) = {
            let s = self.s.borrow();
            let (Some(src), Some(tgt)) = (&s.curves[0], &s.curves[1]) else { return None };
            fit::fit(src, tgt)
        };
        bands.truncate(10);
        for (i, hz) in DEFAULT_HZ.iter().enumerate() {
            // fill the rest with switched-off flat bells, still there to drag
            if bands.len() < 10 && !bands.iter().any(|b| b.fc == *hz) {
                bands.push(Band { on: false, ..Band::default_for(i) }); // unused: off, at its default, one click to use
            }
        }
        bands.sort_by(|a, b| a.fc.total_cmp(&b.fc));
        Some((bands, report))
    }

    /// Show other bands for a moment (holding Auto-fit, hovering a preset): graph, strips and DAC follow,
    /// so it is seen and heard; nothing is saved or logged. preamp None = Auto preamp decides.
    fn preview_start(self: &A, bands: Vec<Band>, preamp: Option<f64>) {
        {
            let mut s = self.s.borrow_mut();
            if s.preview.is_none() {
                s.preview = Some((s.preamp, s.bands.clone(), self.ui.auto.is_active()));
            }
            s.bands = bands;
            if let Some(p) = preamp {
                s.preamp = p;
            }
        }
        self.quiet.set(true);
        match preamp {
            None => self.ui.auto.set_active(true),
            Some(p) => {
                let auto = self.s.borrow().preview.as_ref().unwrap().2;
                self.ui.auto.set_active(auto);
                self.ui.pre.set_value(p);
            }
        }
        self.quiet.set(false);
        self.changed(false);
    }

    /// Back to the EQ from before the preview.
    fn preview_end(self: &A) {
        let Some((preamp, bands, auto)) = self.s.borrow_mut().preview.take() else { return };
        { let mut s = self.s.borrow_mut(); s.preamp = preamp; s.bands = bands; }
        self.quiet.set(true);
        self.ui.auto.set_active(auto);
        self.ui.pre.set_value(preamp);
        self.quiet.set(false);
        self.changed(false);
    }

    fn preview(self: &A, on: bool) {
        if on {
            let Some((bands, report)) = self.fitted() else { return };
            self.preview_start(bands, None);
            self.ui.fit_report.set_text(&format!("Preview: {} · let go to go back", report.split(" (").next().unwrap_or(&report)));
        } else {
            self.preview_end();
            self.ui.fit_report.set_text("hold to preview · click to apply");
        }
    }

    fn autofit(self: &A) {
        let Some((bands, report)) = self.fitted() else { return };
        {
            let mut s = self.s.borrow_mut();
            s.note = Some(format!("auto-fit to “{}”", s.curve_names[1]));
            s.bands = bands;
        }
        self.quiet.set(true);
        self.ui.auto.set_active(true);
        self.quiet.set(false);
        self.ui.fit_report.set_text(&report);
        self.changed(true);
    }

    fn reset_all(self: &A) {
        {
            let mut s = self.s.borrow_mut();
            s.note = Some("reset all bands".into());
            s.bands = (0..10).map(Band::default_for).collect();
        }
        self.quiet.set(true);
        self.ui.auto.set_active(true);
        self.quiet.set(false);
        self.changed(true);
    }

    // ---------- drawing ----------
    /// Stroke a curve; the one whose legend entry is hovered gets a glow and a thicker line.
    fn curve(&self, pen: &gpu::Pen, p: &gtk::gsk::Path, c: Rgb, a: f64, width: f64, name: &str, dash: &[f32]) {
        let s = self.s.borrow();
        if s.hidden.iter().any(|n| n == name) {
            return;
        }
        if s.focus == Some(name) {
            pen.stroke(p, width + 8.0, c, 0.3, dash);
            pen.stroke(p, width + 1.5, c, 1.0, dash);
        } else {
            pen.stroke(p, width, c, a, dash);
        }
    }

    fn draw_graph(&self, pen: &gpu::Pen, w: f64, h: f64) {
        let wi = w as i32;
        let bypass = self.bypass();
        pen.rect(0.0, 0.0, w, h, (0.11, 0.11, 0.13), 1.0);
        for hz in [20., 50., 100., 200., 500., 1000., 2000., 5000., 10000., 20000.] {
            pen.rect(x_of(hz, w).round(), LEGEND_H, 1.0, h - LEGEND_H, WHITE, 0.08);
        }
        for db in (-10..=10).step_by(5) {
            pen.rect(0.0, y_of(db as f64, h).round(), w, 1.0, WHITE, if db == 0 { 0.2 } else { 0.06 });
        }
        // curves change only with the EQ, not per frame
        {
            let mut s = self.s.borrow_mut();
            let fresh = s.cache.as_ref().is_some_and(|c| c.0 == wi && c.1 == bypass && c.2 == s.bands);
            if !fresh {
                let eqc: Vec<f64> = (0..=wi).map(|px| if bypass { 0.0 } else { eq::response_db(hz_of(px as f64, w), &s.bands) }).collect();
                let each = s.bands.iter().map(|b| b.on.then(|| (0..=wi / 2).map(|k| eq::band_db(b, hz_of(2.0 * k as f64, w))).collect())).collect();
                s.cache = Some((wi, bypass, s.bands.clone(), eqc, each));
                s.layer = None;
            }
        }
        let shown: Vec<f64> = {
            let (fresh, target) = { let sp = self.spec.lock().unwrap(); (sp.fresh(), sp.db.clone()) };
            let mut s = self.s.borrow_mut();
            if fresh {
                s.shown.iter_mut().zip(&target).for_each(|(v, t)| *v += (t - *v) * 0.45);
            } else {
                s.shown.iter_mut().for_each(|v| *v += (-130.0 - *v) * 0.07); // no data (paused): fade out over ~1 s
            }
            s.fading = !fresh && s.shown.iter().any(|v| *v > -105.0);
            s.shown.clone()
        };
        let playing = {
            let s = self.s.borrow();
            let (_, _, _, eqc, _) = s.cache.as_ref().unwrap();
            let spec = self.spec.lock().unwrap();
            let playing = spec.fresh() || s.fading; // keep drawing while it fades out
            if playing {
                // music as the DAC plays it, +3 dB/octave tilt so it sits level; -100..0 dBFS = lower 75%
                let ys = |db: f64| h * (1.0 - 0.75 * ((db + 100.0) / 100.0).clamp(0.0, 1.0));
                let pts: Vec<(f64, f64, f64)> = (0..=wi / 2)
                    .map(|k| {
                        let x = 2.0 * k as f64;
                        let hz = hz_of(x, w);
                        let raw = spectrum::level(&shown, hz) + 3.0 * (hz / 1000.0).log2();
                        (x, raw, raw + eqc[(2 * k as usize).min(eqc.len() - 1)]) // bands only, like the yellow curve
                    })
                    .collect();
                drop(spec);
                for p in pts.iter().filter(|_| !self.s.borrow().hidden.iter().any(|n| n == "Music, after EQ")) {
                    pen.gradient_bar(p.0, ys(p.2), 2.0, h, h * 0.25, h, AFTER, 0.38, 0.03); // bars, not a filled path: pure GPU work
                }
                self.curve(pen, &gpu::path(pts.iter().map(|p| (p.0, ys(p.2))), false), (0.7, 0.8, 1.0), 0.6, 1.5, "Music, after EQ", &[]);
                self.curve(pen, &gpu::path(pts.iter().map(|p| (p.0, ys(p.1))), false), SENT, 0.6, 1.2, "Music, before EQ", &[]);
            } else {
                drop(spec);
            }
            playing
        };
        // everything that changes only with an edit or a hover is drawn once into a GPU texture and reused
        let key = format!("{w}x{h} {playing} {:?} {:?} {:?} {:?}", { let s = self.s.borrow(); (s.sel, s.focus, s.hover, s.grab.map(|g| g.0)) }, self.s.borrow().curve_names, bypass, self.ui.graph.scale_factor()) + &self.s.borrow().hidden.join(",");
        let cached = self.s.borrow().layer.as_ref().filter(|l| l.0 == key).map(|l| l.1.clone());
        let tex = cached.or_else(|| {
            let scale = pen.widget().scale_factor() as f32;
            let snap = gtk::Snapshot::new();
            snap.scale(scale, scale);
            self.draw_static(&gpu::Pen::new(&snap, pen.widget()), w, h, playing);
            let node = snap.to_node()?;
            let renderer = pen.widget().native()?.renderer()?;
            let t = renderer.render_texture(&node, Some(&gtk::graphene::Rect::new(0.0, 0.0, w as f32 * scale, h as f32 * scale)));
            self.s.borrow_mut().layer = Some((key, t.clone()));
            Some(t)
        });
        if let Some(t) = tex {
            pen.s.append_texture(&t, &gtk::graphene::Rect::new(0.0, 0.0, w as f32, h as f32));
        }
        let fps = {
            let mut s = self.s.borrow_mut();
            s.fps.0 += 1;
            if s.fps.1.elapsed() >= Duration::from_secs(1) {
                s.fps = (0, Instant::now(), s.fps.0 as f64 / s.fps.1.elapsed().as_secs_f64());
            }
            s.fps.2
        };
        if std::env::var_os("HARDEQ_FPS").is_some() { // debug readout
            pen.text(10.0, LEGEND_H + 20.0, &format!("{fps:.0} fps"), 12.0, (0.55, 0.9, 0.55), 0.8);
        }
    }

    /// Grid labels, band fills, overlays, the EQ curve, dots, legend and readout: redrawn only when they change.
    fn draw_static(&self, pen: &gpu::Pen, w: f64, h: f64, playing: bool) {
        let wi = w as i32;
        let bypass = self.bypass();
        for hz in [20., 50., 100., 200., 500., 1000., 2000., 5000., 10000., 20000.] {
            pen.text(x_of(hz, w).round() + 4.0, h - 6.0, &if hz >= 1000.0 { format!("{} kHz", hz / 1000.0) } else { format!("{hz} Hz") }, 13.0, WHITE, 0.5);
        }
        for db in (-10..=10).step_by(5) {
            pen.text(6.0, y_of(db as f64, h).round() - 5.0, &if db == 0 { "0 dB".into() } else { format!("{db:+} dB") }, 13.0, WHITE, 0.5);
        }
        let s = self.s.borrow();
        let (_, _, _, eqc, each) = s.cache.as_ref().unwrap();
        let (sel, focus) = (s.sel, s.focus);
        // each band's own effect as a fill in its colour, the selected one stronger
        if !bypass {
            let y0 = y_of(0.0, h);
            for (i, one) in each.iter().enumerate() {
                let Some(one) = one else { continue };
                let p = gpu::path(std::iter::once((0.0, y0)).chain(one.iter().enumerate().map(|(k, d)| (2.0 * k as f64, y_of(*d, h)))).chain(std::iter::once((w, y0))), true);
                pen.fill(&p, BAND_RGB[i], if i == sel { 0.32 } else { 0.13 });
            }
        }
        // overlays in neutral tones so they never look like a band
        let (src, tgt) = (s.curves[0].as_ref(), s.curves[1].as_ref());
        if let Some(t) = tgt {
            let p = gpu::path((0..=wi).step_by(2).map(|px| (px as f64, y_of(t.at(hz_of(px as f64, w)), h))), false);
            self.curve(pen, &p, WHITE, 0.85, 2.0, "Target", &[10.0, 6.0]);
        }
        if let Some(c) = src {
            let hp: Vec<(f64, f64)> = (0..=wi).step_by(2).map(|px| (px as f64, c.at(hz_of(px as f64, w)))).collect();
            self.curve(pen, &gpu::path(hp.iter().map(|(x, d)| (*x, y_of(*d, h))), false), GREY, 0.9, 2.0, "Headphones (measured)", &[]);
            // what the headphones should measure with this EQ
            self.curve(pen, &gpu::path(hp.iter().map(|(x, d)| (*x, y_of(d + eqc[*x as usize], h))), false), WHITE, 1.0, 2.0, "With EQ", &[]);
        }
        let total = gpu::path(eqc.iter().enumerate().map(|(px, e)| (px as f64, y_of(*e, h))), false);
        if bypass { self.curve(pen, &total, (0.5, 0.5, 0.5), 0.9, 2.5, "EQ total", &[]) } else { self.curve(pen, &total, YELLOW, 1.0, 2.5, "EQ total", &[]) }
        // dots
        for (i, b) in s.bands.iter().enumerate() {
            let (cx, cy) = (x_of(b.fc, w), dot_y(b, h));
            let dot = pen.circle(cx, cy, if i == sel { 13.0 } else { 11.0 });
            if b.on { pen.fill(&dot, BAND_RGB[i], 1.0) } else { pen.fill(&dot, (0.5, 0.5, 0.5), 0.6) }
            if i == sel {
                pen.stroke(&dot, 2.5, WHITE, 1.0, &[]);
            }
            let t = (i + 1).to_string();
            let tw = pen.text_width(&t, 12.0);
            pen.text(cx - tw / 2.0, cy + 4.5, &t, 12.0, (0.1, 0.1, 0.1), 1.0);
        }
        // legend strip: one row above the plot
        let shown = [true, playing, playing, src.is_some(), src.is_some(), tgt.is_some()];
        pen.rect(0.0, 0.0, w, LEGEND_H, (0.08, 0.08, 0.1), 1.0);
        let items: Vec<(&'static str, Rgb, &str, f64)> =
            LEGEND.iter().zip(shown).filter(|(_, on)| *on).map(|(l, _)| (l.0, l.1, l.2, 34.0 + pen.text_width(l.0, 12.0) + 18.0)).collect();
        let (mut lx, ly) = (w - items.iter().map(|i| i.3).sum::<f64>() - 6.0, LEGEND_H / 2.0 + 4.0);
        let mut rows = vec![];
        for (name, c, _, wd) in &items {
            rows.push((*name, lx, lx + wd));
            let off = s.hidden.iter().any(|n| n == name);
            let c = &if off { (0.4, 0.4, 0.43) } else { *c };
            if focus == Some(name) {
                pen.rect(lx, 3.0, wd - 8.0, LEGEND_H - 6.0, WHITE, 0.12);
            }
            if *name == "Target" {
                pen.rect(lx + 6.0, ly - 5.0, 9.0, 4.0, *c, 1.0);
                pen.rect(lx + 19.0, ly - 5.0, 9.0, 4.0, *c, 1.0);
            } else {
                pen.rect(lx + 6.0, ly - 5.0, 22.0, 4.0, *c, 1.0);
            }
            pen.text(lx + 34.0, ly, name, 12.0, WHITE, if off { 0.35 } else if focus == Some(name) { 1.0 } else { 0.75 });
            if off {
                pen.rect(lx + 34.0, ly - 4.0, wd - 52.0, 1.0, WHITE, 0.35); // struck through: hidden
            }
            lx += wd;
        }
        if let Some(help) = items.iter().find(|i| Some(i.0) == focus).map(|i| i.2) {
            let hidden = s.hidden.iter().any(|n| Some(n.as_str()) == focus);
            pen.text(10.0, ly, &format!("{help} · click to {}", if hidden { "show" } else { "hide" }), 12.0, (1.0, 0.85, 0.5), 1.0);
        }
        // readout next to the dot being dragged or hovered
        if let Some(i) = s.grab.map(|g| g.0).or(s.hover) {
            let b = s.bands[i];
            let text = format!(
                "Band {} · {} · {}{} · Q {:.2}{}",
                i + 1,
                TYPE_NAMES[b.kind as usize - 1],
                fmt_hz(b.fc),
                if b.has_gain() { format!(" · {}{} dB", if b.gain >= 0.0 { "+" } else { "" }, g(b.gain)) } else { String::new() },
                b.q,
                if b.on { "" } else { " · off" }
            );
            let tw = pen.text_width(&text, 14.0);
            let bx = (x_of(b.fc, w) - tw / 2.0 - 10.0).max(4.0).min(w - tw - 24.0);
            let dy = dot_y(&b, h);
            let by = if dy > 70.0 + LEGEND_H { dy - 52.0 } else { dy + 24.0 };
            pen.rect(bx, by, tw + 20.0, 30.0, (0.05, 0.05, 0.07), 0.92);
            pen.text(bx + 10.0, by + 20.0, &text, 14.0, (1.0, 0.85, 0.5), 1.0);
        }
        drop(s);
        self.s.borrow_mut().legend_rows = rows;
    }

    fn draw_meter(&self, cr: &cairo::Context, w: f64, h: f64) {
        let lw = 12.0; // L / R letters
        let x = |db: f64| lw + ((db + 60.0) / 60.0).clamp(0.0, 1.0) * (w - lw);
        let bh = (h - 12.0) / 2.0;
        let (boost, sp) = { let s = self.s.borrow(); (s.max_boost + s.preamp, self.spec.lock().unwrap()) };
        cr.set_font_size(9.0);
        for (c, name) in [(0, "L"), (1, "R")] {
            let y0 = c as f64 * (bh + 1.0);
            cr.set_source_rgba(1., 1., 1., 0.5);
            cr.move_to(1.0, y0 + bh - 2.0);
            cr.show_text(name).ok();
            cr.set_source_rgba(1., 1., 1., 0.07);
            cr.rectangle(lw, y0, w - lw, bh);
            cr.fill().ok();
            if sp.playing() {
                cr.set_source_rgba(0.3, 0.8, 0.4, 0.55);
                cr.rectangle(lw, y0, x(sp.rms[c]) - lw, bh);
                cr.fill().ok();
                cr.set_source_rgba(0.3, 0.8, 0.4, 0.9);
                cr.rectangle(x(sp.rms[c]), y0, x(sp.peak[c]) - x(sp.rms[c]), bh);
                cr.fill().ok();
                if sp.hold[c] + boost > 0.0 { cr.set_source_rgb(1.0, 0.3, 0.2) } else { cr.set_source_rgb(1., 1., 1.) } // red only if the EQ can push it over
                cr.rectangle(x(sp.hold[c]) - 1.0, y0, 2.0, bh);
                cr.fill().ok();
            }
        }
        cr.set_source_rgba(1., 1., 1., 0.5);
        for db in [-60.0, -40.0, -20.0, 0.0] {
            cr.rectangle(x(db) - 0.5, h - 10.0, 1.0, 3.0);
            cr.fill().ok();
            cr.move_to((x(db) - 4.0).min(w - 10.0), h);
            cr.show_text(&format!("{db}")).ok();
        }
    }

    fn draw_knob(&self, cr: &cairo::Context, w: f64, band: usize, field: usize) {
        let b = self.s.borrow().bands[band];
        let live = b.on && !(field == 2 && !b.has_gain()); // pass filters have no gain
        let v = knob_value(&b, field);
        let frac = match field { 1 => (v / 20.0).ln() / 1000f64.ln(), 2 => (v + 12.0) / 24.0, _ => (v / 0.1).ln() / 100f64.ln() };
        let (cx, cy, r) = (w / 2.0, 34.0, 22.0);
        let (a0, a1) = (135f64.to_radians(), 405f64.to_radians());
        cr.set_line_width(5.0);
        cr.set_source_rgba(1., 1., 1., 0.1);
        cr.arc(cx, cy, r, a0, a1);
        cr.stroke().ok();
        let ang = a0 + (a1 - a0) * frac;
        if live {
            let start = if field == 2 { 270f64.to_radians() } else { a0 }; // gain grows from 12 o'clock
            rgba(cr, BAND_RGB[band], 1.0);
            cr.arc(cx, cy, r, start.min(ang), start.max(ang));
            cr.stroke().ok();
        }
        cr.set_source_rgb(0.2, 0.2, 0.23);
        cr.arc(cx, cy, r - 6.0, 0.0, 2.0 * std::f64::consts::PI);
        cr.fill().ok();
        cr.set_line_width(2.5);
        cr.set_source_rgba(1., 1., 1., if live { 0.9 } else { 0.3 });
        cr.move_to(cx + ang.cos() * 6.0, cy + ang.sin() * 6.0);
        cr.line_to(cx + ang.cos() * (r - 7.0), cy + ang.sin() * (r - 7.0));
        cr.stroke().ok();
        let value = if !live { "—".into() } else { match field { 1 => fmt_hz(v), 2 => format!("{v:+.1} dB"), _ => format!("{v:.2}") } };
        cr.select_font_face("sans", cairo::FontSlant::Normal, cairo::FontWeight::Normal);
        for (t, y, size, a) in [(value.as_str(), 70.0, 12.0, 0.95), (["", "FREQ", "GAIN", "WIDTH Q"][field], 81.0, 9.0, 0.5)] {
            cr.set_font_size(size);
            let (tw, xb, _) = text_w(cr, t);
            cr.set_source_rgba(1., 1., 1., a);
            cr.move_to(cx - tw / 2.0 - xb, y);
            cr.show_text(t).ok();
        }
    }

    fn set_knob(self: &A, band: usize, field: usize, v: f64) {
        self.edit(band, |b| match field {
            1 => b.fc = v.clamp(20.0, 20000.0).round(),
            2 => b.gain = ((v * 2.0).round() / 2.0).clamp(-12.0, 12.0),
            _ => b.q = (v.clamp(0.1, 10.0) * 100.0).round() / 100.0,
        });
    }
}

fn knob_value(b: &Band, field: usize) -> f64 {
    match field { 1 => b.fc, 2 => b.gain, _ => b.q }
}

/// The value after turning a knob by px (up = clockwise) from v.
fn turned(field: usize, v: f64, px: f64) -> f64 {
    match field { 1 => v * (px / 60.0).exp2(), 2 => v + px / 10.0, _ => v * (px / 100.0).exp2() }
}

fn draw_type_icon(area: &gtk::DrawingArea, cr: &cairo::Context, w: i32, h: i32, kind: u8) {
    let b = Band { kind, fc: 1000.0, gain: if kind == 1 { 12.0 } else { 9.0 }, q: if kind <= 3 { 1.0 } else { 0.7 }, on: true };
    let c = area.color();
    cr.set_source_rgba(c.red() as f64, c.green() as f64, c.blue() as f64, 0.9);
    cr.set_line_width(1.6);
    let (w, h) = (w as f64, h as f64);
    for px in 0..=w as i32 {
        let db = eq::band_db(&b, 20.0 * 1000f64.powf(px as f64 / w)).clamp(-12.0, 12.0);
        cr.line_to(px as f64, h / 2.0 - db / 12.0 * (h / 2.0 - 2.0));
    }
    cr.stroke().ok();
}

fn type_factory() -> gtk::SignalListItemFactory {
    let f = gtk::SignalListItemFactory::new();
    f.connect_setup(|_, item| {
        let item = item.downcast_ref::<gtk::ListItem>().unwrap();
        let b = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        b.append(&gtk::DrawingArea::builder().content_width(34).content_height(16).build());
        b.append(&gtk::Label::builder().xalign(0.0).build());
        item.set_child(Some(&b));
    });
    f.connect_bind(|_, item| {
        let item = item.downcast_ref::<gtk::ListItem>().unwrap();
        let b = item.child().unwrap();
        let icon = b.first_child().unwrap().downcast::<gtk::DrawingArea>().unwrap();
        let kind = item.position() as u8 + 1;
        icon.set_draw_func(move |a, cr, w, h| draw_type_icon(a, cr, w, h, kind));
        let s = item.item().unwrap().downcast::<gtk::StringObject>().unwrap().string();
        b.last_child().unwrap().downcast::<gtk::Label>().unwrap().set_text(&s);
    });
    f
}

/// Shows a long name shortened with an ellipsis (full name on hover), so the controls fit small screens.
fn short_factory(chars: i32) -> gtk::SignalListItemFactory {
    let f = gtk::SignalListItemFactory::new();
    f.connect_setup(move |_, item| {
        let l = gtk::Label::builder().xalign(0.0).ellipsize(gtk::pango::EllipsizeMode::End).max_width_chars(chars).build();
        item.downcast_ref::<gtk::ListItem>().unwrap().set_child(Some(&l));
    });
    f.connect_bind(|_, item| {
        let item = item.downcast_ref::<gtk::ListItem>().unwrap();
        let s = item.item().unwrap().downcast::<gtk::StringObject>().unwrap().string();
        let l = item.child().unwrap().downcast::<gtk::Label>().unwrap();
        l.set_text(&s);
        l.set_tooltip_text(Some(&s));
    });
    f
}

fn load_history() -> (Vec<Entry>, usize) {
    let Some(v) = std::fs::read_to_string(history_path()).ok().and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok()) else { return (vec![], 0) };
    let entry = |e: &serde_json::Value| -> Option<Entry> {
        let st = e.get(0)?;
        let bands = st.get(1)?.as_array()?.iter().map(|b| Some(Band { kind: b[0].as_u64()? as u8, fc: b[1].as_f64()?, gain: b[2].as_f64()?, q: b[3].as_f64()?, on: b[4].as_bool()? })).collect::<Option<Vec<_>>>()?;
        Some(Entry { snap: Snap { preamp: st.get(0)?.as_f64()?, bands, auto: st.get(2)?.as_bool()? }, text: e.get(1)?.as_str()?.into(), at: e.get(2)?.as_str()?.into() })
    };
    let hist: Vec<Entry> = v["entries"].as_array().map(|a| a.iter().filter_map(entry).collect()).unwrap_or_default();
    let pos = (v["pos"].as_u64().unwrap_or(0) as usize).min(hist.len().saturating_sub(1));
    (hist, pos)
}

fn build(gapp: &adw::Application, preamp: f64, bands: Vec<Band>, opened: Option<String>) {
    seed_presets();
    seed_topping_presets();
    let css = gtk::CssProvider::new();
    let mut rules: String = BAND_RGB.iter().enumerate().map(|(i, (r, g, b))| format!(".band{i} {{ color: rgb({:.0},{:.0},{:.0}); font-weight: bold; }}\n", r * 255., g * 255., b * 255.)).collect();
    rules += ".compare-card { background: #2b2b31; border-radius: 12px; border: 1px solid alpha(white, 0.08); box-shadow: 0 8px 28px alpha(black, 0.55); }\n\
              .strip { border-radius: 10px; padding: 6px 2px; background: alpha(white, 0.03); }\n\
              .strip.off > *:not(:first-child) { opacity: 0.35; }\n\
              .pre-tag { font-size: 7.5pt; font-weight: 800; margin-bottom: 1px; }\n\
              .pre-val { font-size: 8pt; font-weight: 600; opacity: 0.75; }\n\
              .strip.off > box:first-child > button:first-child { filter: grayscale(1); opacity: 0.5; }\n\
              .strip.selected { background: alpha(white, 0.10); box-shadow: inset 0 0 0 2px alpha(white, 0.35); }\n\
              .route-scrim { background: alpha(black, 0.7); }\n\
              .route-card { background: #2b2b31; border-radius: 14px; border: 1px solid alpha(white, 0.10); box-shadow: 0 10px 36px alpha(black, 0.6); padding: 24px 32px; }";
    css.load_from_string(&rules);
    gtk::style_context_add_provider_for_display(&gdk::Display::default().unwrap(), &css, gtk::STYLE_PROVIDER_PRIORITY_APPLICATION);

    // the icon from the repo's data/icons (like tunings/), so it shows without installing anything
    if let Some(d) = gtk::gdk::Display::default() {
        gtk::IconTheme::for_display(&d).add_search_path(concat!(env!("CARGO_MANIFEST_DIR"), "/../data/icons"));
    }
    gtk::Window::set_default_icon_name("io.github.vbabiy.HardEQ");
    let win = adw::ApplicationWindow::builder().application(gapp).title("HardEQ").default_width(1400).default_height(1000).build();
    // centre: your headphones, with the DAC's status under them
    let title = gtk::Label::builder().label("connecting…").css_classes(["caption", "dim-label"]).ellipsize(gtk::pango::EllipsizeMode::End).build();
    let centre = gtk::Box::builder().orientation(gtk::Orientation::Vertical).valign(gtk::Align::Center).build();
    let head = adw::HeaderBar::builder().title_widget(&centre).build();

    // header, left: EQ switch, reset, preamp pill, stereo meter
    let eq_on = gtk::Switch::builder().active(true).valign(gtk::Align::Center).tooltip_text("A/B: turn the EQ off to compare (preamp kept, so loudness stays fair)").build();
    let byp = gtk::Box::builder().spacing(8).margin_start(4).margin_end(6).build();
    byp.append(&gtk::Label::new(Some("EQ")));
    byp.append(&eq_on);
    let flat = gtk::Button::builder().label("Start from flat").css_classes(["flat"]).tooltip_text("Every band back to its default (Bell, 0 dB, Q 1.41), Auto preamp on").build();
    let auto = gtk::CheckButton::builder().label("Auto preamp").active(true).tooltip_text("Lower the volume by the biggest boost so nothing clips").build();
    let pre = gtk::SpinButton::with_range(-30.0, 0.0, 0.5);
    pre.set_value(preamp);
    let pre_box = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(8).margin_top(8).margin_bottom(8).margin_start(8).margin_end(8).build();
    let pre_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    pre_row.append(&gtk::Label::new(Some("Preamp dB")));
    pre_row.append(&pre);
    pre_box.append(&auto);
    pre_box.append(&pre_row);
    let pre_btn = gtk::MenuButton::builder().popover(&gtk::Popover::builder().child(&pre_box).build()).css_classes(["flat"]).build();
    let pre_stack = gtk::Box::builder().orientation(gtk::Orientation::Vertical).valign(gtk::Align::Center).build();
    pre_stack.append(&gtk::Label::builder().css_classes(["pre-tag"]).build());
    pre_stack.append(&gtk::Label::builder().css_classes(["pre-val"]).build());
    pre_btn.set_child(Some(&pre_stack));
    pre_btn.set_always_show_arrow(true);
    let meter = gtk::DrawingArea::builder().content_width(140).content_height(26).valign(gtk::Align::Center).build();
    let meter_text = gtk::Label::builder().xalign(0.0).css_classes(["caption", "dim-label"]).build();
    meter_text.add_css_class("error");
    for wd in [byp.upcast_ref::<gtk::Widget>(), pre_btn.upcast_ref(), meter.upcast_ref(), meter_text.upcast_ref()] {
        head.pack_start(wd);
    }

    // header, right: History, Presets, Compare
    let preset_list = gtk::ListBox::builder().selection_mode(gtk::SelectionMode::None).css_classes(["boxed-list"]).build();
    let preset_name = gtk::Entry::builder().placeholder_text("Preset name").hexpand(true).build();
    let save = gtk::Button::builder().label("Save").css_classes(["suggested-action"]).build();
    let save_row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    save_row.append(&preset_name);
    save_row.append(&save);
    let pbox = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(8).margin_top(8).margin_bottom(8).margin_start(8).margin_end(8).width_request(340).build();
    pbox.append(&save_row);
    let preset_all = gtk::CheckButton::builder().label("Show presets for all headphones").build();
    pbox.append(&preset_all);
    pbox.append(&flat);
    pbox.append(&gtk::ScrolledWindow::builder().child(&preset_list).propagate_natural_height(true).max_content_height(420).build());
    let presets_pop = gtk::Popover::builder().child(&pbox).build();
    let presets_btn = gtk::MenuButton::builder().label("Presets").popover(&presets_pop).tooltip_text("Save or load EQs").build();
    let hist_list = gtk::ListBox::builder().css_classes(["boxed-list"]).build();
    let hbox = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(6).margin_top(8).margin_bottom(8).margin_start(8).margin_end(8).width_request(420).build();
    hbox.append(&gtk::Label::builder().label("Click a change to go back to it · Ctrl+Z undo · Ctrl+Shift+Z redo").css_classes(["dim-label", "caption"]).build());
    hbox.append(&gtk::ScrolledWindow::builder().child(&hist_list).propagate_natural_height(true).max_content_height(480).build());
    head.pack_end(&gtk::MenuButton::builder().icon_name("document-open-recent-symbolic").popover(&gtk::Popover::builder().child(&hbox).build()).tooltip_text("Every change, newest first").build());
    head.pack_end(&presets_btn);
    let cmp_box = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    cmp_box.append(&gtk::Label::new(Some("Compare")));
    cmp_box.append(&gtk::Image::from_icon_name("pan-down-symbolic"));
    let expand = gtk::ToggleButton::builder().child(&cmp_box).css_classes(["flat"]).tooltip_text("Show a target curve on the graph and auto-fit your headphones to it").build();
    head.pack_end(&expand);
    // your headphones: the measurement on the graph, what Auto-fit corrects, and which presets are shown
    let prefs: serde_json::Value = std::fs::read_to_string(prefs_path()).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
    let hp_names = curve_list("headphones", "");
    let hp_dd = curve_dd(&hp_names);
    hp_dd.set_tooltip_text(Some("Your headphones (type to search)"));
    if let Some(i) = prefs.get("src").and_then(|v| v.as_str()).and_then(|p| hp_names.iter().position(|n| n == p)) {
        hp_dd.set_selected(i as u32);
    }
    let find = gtk::SearchEntry::builder().placeholder_text("Search AutoEQ (about 6,800 measurements)").build();
    let found_list = gtk::ListBox::builder().selection_mode(gtk::SelectionMode::None).css_classes(["boxed-list"]).build();
    let find_status = gtk::Label::builder().css_classes(["dim-label", "caption"]).wrap(true).xalign(0.0).label("Measurements from AutoEQ (github.com/jaakkopasanen/AutoEq), the same data Topping Tune uses").build();
    let import = gtk::Button::builder().label("Import CSV…").tooltip_text("A frequency,dB measurement, e.g. a squig.link export").build();
    let fbox = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(8).margin_top(8).margin_bottom(8).margin_start(8).margin_end(8).width_request(420).build();
    fbox.append(&find);
    fbox.append(&gtk::ScrolledWindow::builder().child(&found_list).propagate_natural_height(true).max_content_height(420).build());
    fbox.append(&find_status);
    fbox.append(&import);
    let add_pop = gtk::Popover::builder().child(&fbox).build();
    let add_hp = gtk::MenuButton::builder().icon_name("list-add-symbolic").popover(&add_pop).css_classes(["flat"]).tooltip_text("Add headphones: search AutoEQ or import a CSV").build();
    let hp_box = gtk::Box::builder().spacing(2).build();
    hp_box.append(&gtk::Image::from_icon_name("audio-headphones-symbolic"));
    hp_box.append(&hp_dd);
    hp_box.append(&add_hp);
    hp_box.set_halign(gtk::Align::Center);
    centre.append(&hp_box);
    // status row: DAC status, then the rate warning beside it (a third line doesn't fit the header)
    let rate_warn = gtk::Label::builder().css_classes(["caption", "error"]).visible(false).build();
    let status_row = gtk::Box::builder().spacing(8).halign(gtk::Align::Center).build();
    status_row.append(&title);
    status_row.append(&rate_warn);
    centre.append(&status_row);
    // which DAC to talk to; only supported models can be written to
    let dac_dd = gtk::DropDown::from_strings(&["No DAC found"]);
    dac_dd.set_tooltip_text(Some("DAC to control. Supported: Topping D90 III Discrete (other Topping models later)"));
    dac_dd.add_css_class("flat");
    dac_dd.set_visible(false); // shown only when there's a choice
    head.pack_end(&dac_dd);

    // graph + floating Compare card (not a popover: a searchable DropDown inside a popover gets no typing)
    let graph = gpu::Canvas::new();
    let card = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(8).width_request(360).css_classes(["compare-card"]).halign(gtk::Align::End).valign(gtk::Align::Start).margin_top(LEGEND_H as i32 + 8).margin_end(16).build();
    card.append(&gtk::Label::builder().label("COMPARE CURVES").xalign(0.0).css_classes(["caption-heading", "dim-label"]).margin_top(12).margin_start(14).margin_end(14).build());
    let mut dds = vec![(hp_dd.clone(), "src", "headphones")];
    let tgt_about = gtk::Label::builder().css_classes(["dim-label", "caption"]).wrap(true).max_width_chars(1).hexpand(true).xalign(0.0).margin_start(14).margin_end(14).build();
    for (key, folder, label) in [("tgt", "targets", "Target")] {
        // targets for the chosen headphones' type (in-ear / over-ear) plus "any"
        let hp_type = prefs.get("src").and_then(|v| v.as_str()).map(|n| curve_type("headphones", n)).unwrap_or_default();
        let names = curve_list(folder, &hp_type);
        let dd = curve_dd(&names);
        if let Some(i) = prefs.get(key).and_then(|v| v.as_str()).and_then(|p| names.iter().position(|n| n == p)) {
            dd.set_selected(i as u32);
        }
        let field = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(4).margin_start(14).margin_end(14).build();
        field.append(&gtk::Label::builder().label(label).xalign(0.0).css_classes(["caption", "dim-label"]).build());
        field.append(&dd);
        card.append(&field);
        card.append(&tgt_about);
        dds.push((dd, key, folder));
    }
    let fit_btn = gtk::Button::builder().label("Auto-fit").css_classes(["suggested-action"]).tooltip_text("Set the bands so your headphones + EQ follow the target, then fine-tune by hand").build();
    // wraps inside the card: a long line would widen the card while it changes
    let fit_report = gtk::Label::builder().css_classes(["dim-label", "caption"]).wrap(true).max_width_chars(1).width_chars(28).hexpand(true).xalign(0.0).build();
    let fit_row = gtk::Box::builder().spacing(10).margin_start(14).margin_end(14).margin_bottom(14).build();
    fit_row.append(&fit_btn);
    fit_row.append(&fit_report);
    card.append(&fit_row);
    let reveal = gtk::Revealer::builder().child(&card).transition_type(gtk::RevealerTransitionType::Crossfade).halign(gtk::Align::End).valign(gtk::Align::Start).can_target(false).build();
    expand.bind_property("active", &reveal, "reveal-child").build();
    expand.bind_property("active", &reveal, "can-target").build(); // a hidden crossfade revealer keeps its size: don't eat legend hovers
    let over = gtk::Overlay::builder().child(&graph).build();
    over.add_overlay(&reveal);
    // dims the whole graph; the solid card sits in the middle
    let route_warn = gtk::Box::builder().css_classes(["route-scrim"]).visible(false).build();
    let route_card = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(10).halign(gtk::Align::Center).valign(gtk::Align::Center).hexpand(true)
        .css_classes(["route-card"]).build();
    route_warn.append(&route_card);
    route_card.append(&gtk::Image::builder().icon_name("audio-speakers-symbolic").pixel_size(40).build());
    route_card.append(&gtk::Label::builder().label("Sound isn't going to the DAC").css_classes(["title-2"]).build());
    route_card.append(&gtk::Label::builder().label("Another device is the default output, so the EQ isn't heard.").build());
    let use_dac = gtk::Button::builder().label("Use the D90").css_classes(["suggested-action", "pill"]).halign(gtk::Align::Center).margin_top(8).build();
    use_dac.connect_clicked(|_| {
        let sinks = std::process::Command::new("pactl").args(["list", "short", "sinks"]).output().map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default();
        if let Some(name) = sinks.lines().find(|l| l.contains("Topping")).and_then(|l| l.split('\t').nth(1)) {
            let _ = std::process::Command::new("pactl").args(["set-default-sink", name]).status();
        }
    });
    route_card.append(&use_dac);
    over.add_overlay(&route_warn);

    // band strips
    let row = gtk::Box::builder().spacing(6).margin_top(8).margin_bottom(10).margin_start(10).margin_end(10).homogeneous(true).build();
    let mut strips = vec![];
    for i in 0..10 {
        let col = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(4).css_classes(["strip"]).build();
        let on = gtk::ToggleButton::builder().label((i + 1).to_string()).css_classes([format!("band{i}")]).tooltip_text("Band on/off (off bands are faded)").hexpand(true).build();
        let reset = gtk::Button::builder().icon_name("edit-undo-symbolic").css_classes(["flat"]).tooltip_text(format!("Reset band {}: Bell, {}, 0 dB, Q 1.41", i + 1, fmt_hz(DEFAULT_HZ[i]))).build();
        let header = gtk::Box::new(gtk::Orientation::Horizontal, 2);
        header.append(&on);
        header.append(&reset);
        let ty = gtk::DropDown::builder().model(&gtk::StringList::new(&SHORT_TYPES)).factory(&type_factory()).build();
        let knobs: Vec<gtk::DrawingArea> = (0..3).map(|_| gtk::DrawingArea::builder().content_width(78).content_height(82).build()).collect();
        col.append(&header);
        col.append(&ty);
        knobs.iter().for_each(|k| col.append(k));
        row.append(&col);
        strips.push((col, on, ty, knobs));
        let _ = reset; // connected below through the strip's header
    }
    let explain = gtk::Label::builder().xalign(0.0).wrap(true).margin_start(12).margin_end(12).margin_top(6).css_classes(["error"]).visible(false).build();
    let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
    content.append(&head);
    content.append(&over);
    content.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
    content.append(&explain);
    content.append(&gtk::ScrolledWindow::builder().child(&row).vscrollbar_policy(gtk::PolicyType::Never).propagate_natural_height(true).build());
    win.set_content(Some(&content));

    let (tx, rx) = mpsc::channel();
    let (stx, srx) = mpsc::channel();
    std::thread::spawn(move || dac::link(rx, stx));
    let (hist, pos) = load_history();
    let app: A = Rc::new(App {
        s: RefCell::new(State {
            preamp, bands, sel: 0, grab: None, hover: None, focus: None, legend_rows: vec![], status: String::new(), rate: None, hidden: std::fs::read_to_string(prefs_path()).ok().and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok()).and_then(|p| serde_json::from_value(p["hidden"].clone()).ok())
                // default: only the EQ and the music; the curve overlays are a click away in the legend
                .unwrap_or_else(|| ["Headphones (measured)", "With EQ", "Target"].map(String::from).to_vec()), curves: [None, None], curve_names: [NONE.into(), NONE.into()],
            max_boost: 0.0, note: Some(if hist.is_empty() { "opened".into() } else { opened.unwrap_or_default() }).filter(|n| !n.is_empty()), hist, pos, pending: None, restoring: false, cache: None, meter_text_at: None, layer: None, fps: (0, Instant::now(), 0.0), shown: vec![-120.0; spectrum::POINTS], fading: false, preview: None, dacs: vec![], model: None,
        }),
        ui: Ui { win: win.clone(), title, rate_warn, route_warn, graph: graph.clone(), meter: meter.clone(), meter_text, eq_on: eq_on.clone(), auto: auto.clone(), pre: pre.clone(), pre_btn, explain, strips, hist_list: hist_list.clone(), preset_list, preset_name: preset_name.clone(), presets_btn, fit_btn: fit_btn.clone(), fit_report, dac_dd: dac_dd.clone(), hp_dd: hp_dd.clone(), preset_all: preset_all.clone() },
        quiet: Cell::new(false),
        spec: spectrum::start(),
        link: tx,
    });

    // ---------- signals ----------
    { let a = app.clone(); eq_on.connect_active_notify(move |_| a.changed(false)); }
    {
        let a = app.clone();
        flat.connect_clicked(move |_| {
            let d = adw::AlertDialog::new(Some("Reset all bands?"), Some("Every band goes back to Bell at its default frequency, 0 dB, Q 1.41, and Auto preamp turns on. Your current EQ is replaced (save a copy first if you want to keep it)."));
            d.add_response("cancel", "Cancel");
            d.add_response("reset", "Reset all");
            d.set_response_appearance("reset", adw::ResponseAppearance::Destructive);
            let a2 = a.clone();
            d.connect_response(None, move |_, r| if r == "reset" { a2.reset_all() });
            d.present(Some(&a.ui.win));
        });
    }
    { let a = app.clone(); auto.connect_toggled(move |_| if !a.quiet.get() { a.changed(true) }); }
    {
        let a = app.clone();
        pre.connect_value_changed(move |s| if !a.quiet.get() {
            a.s.borrow_mut().preamp = s.value();
            a.changed(true);
        });
    }
    { let a = app.clone(); presets_pop.connect_show(move |_| a.fill_presets()); }
    { let a = app.clone(); presets_pop.connect_closed(move |_| a.preview_end()); }
    { let a = app.clone(); preset_all.connect_toggled(move |_| a.fill_presets()); }
    {
        // add headphones: a CSV lands in curves/headphones, the menu is rebuilt and it is selected
        let use_curve = {
            let a = app.clone();
            Rc::new(move |name: &str| {
                let names = curve_list("headphones", "");
                a.ui.hp_dd.set_model(Some(&gtk::StringList::new(&names.iter().map(String::as_str).collect::<Vec<_>>())));
                a.ui.hp_dd.set_selected(names.iter().position(|n| n == name).unwrap_or(0) as u32);
            })
        };
        let index: Rc<RefCell<Vec<AutoEq>>> = Default::default();
        let index_path = home(".local/share/hardeq/autoeq-index.md");
        {
            // the index (about 1 MB) is fetched on first open and again after a week
            let (index, status, find) = (index.clone(), find_status.clone(), find.clone());
            add_pop.connect_show(move |_| {
                find.grab_focus();
                if !index.borrow().is_empty() {
                    return;
                }
                let (index, status, path) = (index.clone(), status.clone(), index_path.clone());
                glib::spawn_future_local(async move {
                    let stale = std::fs::metadata(&path).and_then(|m| m.modified()).map(|t| t.elapsed().unwrap_or_default() > Duration::from_secs(7 * 86400)).unwrap_or(true);
                    if stale {
                        status.set_text("Downloading the AutoEQ index…");
                        if let Err(e) = fetch(format!("{AUTOEQ_RAW}INDEX.md"), path.clone()).await {
                            status.set_text(&format!("Couldn't get the AutoEQ index: {e}"));
                        }
                    }
                    let list = parse_autoeq_index(&std::fs::read_to_string(&path).unwrap_or_default());
                    if !list.is_empty() {
                        status.set_text(&format!("{} measurements from AutoEQ. Type a name, then pick who measured it.", list.len()));
                    }
                    *index.borrow_mut() = list;
                });
            });
        }
        {
            let (index, list, status, use_curve) = (index.clone(), found_list.clone(), find_status.clone(), use_curve.clone());
            find.connect_search_changed(move |e| {
                list.remove_all();
                let words: Vec<String> = e.text().to_lowercase().split_whitespace().map(String::from).collect();
                if words.is_empty() {
                    return;
                }
                let hits: Vec<AutoEq> = index.borrow().iter().filter(|r| { let n = r.name.to_lowercase(); words.iter().all(|w| n.contains(w.as_str())) }).take(60).cloned().collect();
                if hits.is_empty() {
                    list.append(&gtk::Label::builder().label("No match in AutoEQ. Import a CSV instead.").css_classes(["dim-label"]).margin_top(6).margin_bottom(6).build());
                }
                for r in hits {
                    let lbl = gtk::Label::builder().label(format!("{}  <span alpha=\"55%\">by {}</span>", glib::markup_escape_text(&r.name), glib::markup_escape_text(&r.by))).use_markup(true).xalign(0.0).ellipsize(gtk::pango::EllipsizeMode::End).build();
                    let b = gtk::Button::builder().child(&lbl).css_classes(["flat"]).build();
                    let (status, use_curve) = (status.clone(), use_curve.clone());
                    b.connect_clicked(move |_| {
                        let name = format!("{} ({})", r.name, r.by).replace('/', "-");
                        let to = curves_dir().join("headphones").join(autoeq_type(&r.path)).join(format!("{name}.csv"));
                        let file = r.path.rsplit('/').next().unwrap_or_default();
                        let url = format!("{AUTOEQ_RAW}{}/{file}.csv", r.path);
                        let (status, use_curve) = (status.clone(), use_curve.clone());
                        status.set_text(&format!("Downloading {name}…"));
                        glib::spawn_future_local(async move {
                            match fetch(url, to.clone()).await {
                                Ok(()) if Curve::read(&to).is_some() => { status.set_text(&format!("Added {name}")); use_curve(&name); }
                                Ok(()) => { let _ = std::fs::remove_file(&to); status.set_text("That download isn't a measurement CSV"); }
                                Err(e) => status.set_text(&format!("Couldn't download {name}: {e}")),
                            }
                        });
                    });
                    list.append(&b);
                }
            });
        }
        {
            let (win, status, use_curve, pop) = (win.clone(), find_status.clone(), use_curve.clone(), add_pop.clone());
            import.connect_clicked(move |_| {
                let f = gtk::FileFilter::new();
                f.set_name(Some("Measurement CSV"));
                f.add_pattern("*.csv");
                f.add_pattern("*.txt");
                let filters = gtk::gio::ListStore::new::<gtk::FileFilter>();
                filters.append(&f);
                let dlg = gtk::FileDialog::builder().title("Import headphone measurement").filters(&filters).build();
                let (status, use_curve) = (status.clone(), use_curve.clone());
                pop.popdown();
                dlg.open(Some(&win), gtk::gio::Cancellable::NONE, move |res| {
                    let Some(src) = res.ok().and_then(|f| f.path()) else { return };
                    if Curve::read(&src).is_none() {
                        status.set_text("That file has no frequency,dB rows");
                        return;
                    }
                    let name = src.file_stem().unwrap_or_default().to_string_lossy().to_string();
                    let to = curves_dir().join("headphones").join(format!("{name}.csv"));
                    let _ = std::fs::create_dir_all(to.parent().unwrap());
                    match std::fs::copy(&src, &to) {
                        Ok(_) => use_curve(&name),
                        Err(e) => status.set_text(&format!("Couldn't import: {e}")),
                    }
                });
            });
        }
    }
    {
        let a = app.clone();
        let do_save = move || {
            let name = a.ui.preset_name.text().trim().replace('/', "-");
            if name.is_empty() {
                a.ui.preset_name.grab_focus();
                return;
            }
            let (p, b, hp) = { let s = a.s.borrow(); (s.preamp, s.bands.clone(), s.curve_names[0].clone()) };
            let tag = if hp == NONE { String::new() } else { format!("# Headphones: {hp}\n") };
            write_file(&presets_dir().join(format!("{name}.txt")), &format!("{tag}{}", eq::dump(p, &b)));
            a.ui.preset_name.set_text("");
            a.fill_presets();
        };
        let ds = do_save.clone();
        preset_name.connect_activate(move |_| ds());
        save.connect_clicked(move |_| do_save());
    }
    {
        let a = app.clone();
        hist_list.connect_row_activated(move |_, row| {
            let n = a.s.borrow().hist.len();
            a.goto(n - 1 - row.index() as usize); // rows are newest first
        });
    }
    {
        // short click applies; press and hold previews until released
        let (held, timer): (Rc<Cell<bool>>, Rc<RefCell<Option<glib::SourceId>>>) = Default::default();
        let press = gtk::GestureClick::builder().propagation_phase(gtk::PropagationPhase::Capture).build();
        {
            let (a, held, timer) = (app.clone(), held.clone(), timer.clone());
            press.connect_pressed(move |_, _, _, _| {
                held.set(false);
                let (a, held2) = (a.clone(), held.clone());
                *timer.borrow_mut() = Some(glib::timeout_add_local_once(Duration::from_millis(250), move || {
                    held2.set(true);
                    a.preview(true);
                }));
            });
        }
        let end = {
            let (a, held, timer) = (app.clone(), held.clone(), timer.clone());
            move || {
                if let Some(id) = timer.borrow_mut().take() { if !held.get() { id.remove() } }
                if a.s.borrow().preview.is_some() { a.preview(false) }
            }
        };
        let end2 = end.clone();
        press.connect_released(move |_, _, _, _| end());
        press.connect_cancel(move |_, _| end2());
        fit_btn.add_controller(press);
        let a = app.clone();
        fit_btn.connect_clicked(move |_| if !held.get() { a.autofit() });
    }
    let tgt_dd = dds[1].0.clone();
    for (dd, key, folder) in dds {
        let (a, tgt_dd, tgt_about) = (app.clone(), tgt_dd.clone(), tgt_about.clone());
        let k = if key == "src" { 0 } else { 1 };
        let load = move |dd: &gtk::DropDown, save: bool| {
            let name = dd_text(dd);
            let curve = if name == NONE { None } else { curve_path(folder, &name).and_then(|p| Curve::read(&p)) };
            { let mut s = a.s.borrow_mut(); s.curves[k] = curve; s.curve_names[k] = name.clone(); }
            a.update_fit_btn();
            if k == 1 {
                let about = target_about(&name);
                tgt_about.set_text(&about);
                tgt_about.set_visible(!about.is_empty());
            }
            if k == 0 && save {
                // new headphones: offer only the targets made for their type
                let names = curve_list("targets", &curve_type("headphones", &name));
                let cur = dd_text(&tgt_dd);
                let model = gtk::StringList::new(&names.iter().map(String::as_str).collect::<Vec<_>>());
                tgt_dd.set_model(Some(&model));
                tgt_dd.set_selected(names.iter().position(|n| *n == cur).unwrap_or(0) as u32);
            }
            if save {
                // picking a curve means you want to see it: show its lines if they were hidden
                let show: &[&str] = if k == 0 { &["Headphones (measured)", "With EQ"] } else { &["Target", "With EQ"] };
                let hidden = { let mut s = a.s.borrow_mut(); s.hidden.retain(|n| !show.contains(&n.as_str())); s.hidden.clone() };
                let mut p: serde_json::Value = std::fs::read_to_string(prefs_path()).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(serde_json::json!({}));
                p["hidden"] = hidden.into();
                p[key] = name.into();
                write_file(&prefs_path(), &p.to_string());
            }
            a.ui.graph.queue_draw();
        };
        load(&dd, false);
        dd.connect_selected_notify(move |dd| load(dd, true));
    }
    for (i, (col, on, ty, knobs)) in app.ui.strips.iter().enumerate() {
        { let a = app.clone(); on.connect_toggled(move |b| if !a.quiet.get() { let v = b.is_active(); a.edit(i, |x| x.on = v) }); }
        { let a = app.clone(); ty.connect_selected_notify(move |d| if !a.quiet.get() { let k = d.selected() as u8 + 1; a.edit(i, |x| x.kind = k) }); }
        if let Some(reset) = col.first_child().and_then(|h| h.last_child()).and_then(|w| w.downcast::<gtk::Button>().ok()) {
            let a = app.clone();
            reset.connect_clicked(move |_| {
                a.s.borrow_mut().note = Some(format!("reset band {}", i + 1));
                a.edit(i, |x| *x = Band::default_for(i));
            });
        }
        let click = gtk::GestureClick::builder().propagation_phase(gtk::PropagationPhase::Capture).build();
        { let a = app.clone(); click.connect_pressed(move |_, _, _, _| a.select(i)); }
        col.add_controller(click);
        for (f, k) in knobs.iter().enumerate() {
            let field = f + 1;
            { let a = app.clone(); k.set_draw_func(move |_, cr, w, _| a.draw_knob(cr, w as f64, i, field)); }
            let drag = gtk::GestureDrag::new();
            let start = Rc::new(Cell::new(0.0));
            { let (a, st) = (app.clone(), start.clone()); drag.connect_drag_begin(move |_, _, _| { st.set(knob_value(&a.s.borrow().bands[i], field)); a.select(i); }); }
            { let a = app.clone(); drag.connect_drag_update(move |_, _, dy| a.set_knob(i, field, turned(field, start.get(), -dy))); }
            k.add_controller(drag);
            let scroll = gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::VERTICAL);
            { let a = app.clone(); scroll.connect_scroll(move |_, _, dy| { let v = knob_value(&a.s.borrow().bands[i], field); a.set_knob(i, field, turned(field, v, -dy * 6.0)); glib::Propagation::Stop }); }
            k.add_controller(scroll);
            let dbl = gtk::GestureClick::new();
            { let a = app.clone(); dbl.connect_pressed(move |_, n, _, _| if n == 2 { a.set_knob(i, field, match field { 1 => DEFAULT_HZ[i], 2 => 0.0, _ => 1.41 }) }); }
            k.add_controller(dbl);
        }
    }

    // graph interaction
    { let a = app.clone(); graph.set_draw(move |pen, w, h| a.draw_graph(pen, w, h)); }
    { let a = app.clone(); meter.set_draw_func(move |_, cr, w, h| a.draw_meter(cr, w as f64, h as f64)); }
    let size = |g: &gpu::Canvas| (g.width() as f64, g.height() as f64);
    let drag = gtk::GestureDrag::new();
    {
        let a = app.clone();
        drag.connect_drag_begin(move |_, x, y| {
            // a click on a legend key hides or shows that line
            let key = a.s.borrow().legend_rows.iter().find(|r| y < LEGEND_H && r.1 <= x && x < r.2).map(|r| r.0);
            if let Some(k) = key {
                let hidden = {
                    let mut s = a.s.borrow_mut();
                    if let Some(i) = s.hidden.iter().position(|n| n == k) { s.hidden.remove(i); } else { s.hidden.push(k.into()); }
                    s.hidden.clone()
                };
                let mut p: serde_json::Value = std::fs::read_to_string(prefs_path()).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(serde_json::json!({}));
                p["hidden"] = hidden.into();
                write_file(&prefs_path(), &p.to_string());
                a.ui.graph.queue_draw();
                return;
            }
            let (w, h) = size(&a.ui.graph);
            let hit = nearest(&a.s.borrow().bands, x, y, w, h);
            if let Some(i) = hit {
                a.s.borrow_mut().grab = Some((i, x, y));
                a.select(i);
            }
        });
    }
    {
        let a = app.clone();
        drag.connect_drag_update(move |_, dx, dy| {
            let Some((i, ox, oy)) = a.s.borrow().grab else { return };
            let (w, h) = size(&a.ui.graph);
            {
                let mut s = a.s.borrow_mut();
                let b = &mut s.bands[i];
                b.fc = hz_of(ox + dx, w).round();
                if b.has_gain() {
                    b.gain = ((db_of(oy + dy, h) * 2.0).round() / 2.0).clamp(-12.0, 12.0);
                }
            }
            a.changed(true);
        });
    }
    { let a = app.clone(); drag.connect_drag_end(move |_, _, _| { a.s.borrow_mut().grab = None; a.ui.graph.queue_draw(); }); }
    graph.add_controller(drag);
    let right = gtk::GestureClick::builder().button(3).build();
    {
        let a = app.clone();
        right.connect_pressed(move |_, _, x, y| {
            let (w, h) = size(&a.ui.graph);
            let hit = nearest(&a.s.borrow().bands, x, y, w, h);
            if let Some(i) = hit { a.edit(i, |b| b.on = !b.on) }
        });
    }
    graph.add_controller(right);
    let dbl = gtk::GestureClick::builder().button(1).build();
    {
        let a = app.clone();
        dbl.connect_pressed(move |_, n, x, y| {
            let (w, h) = size(&a.ui.graph);
            let hit = nearest(&a.s.borrow().bands, x, y, w, h);
            if let (2, Some(i)) = (n, hit) { a.edit(i, |b| b.gain = 0.0) }
        });
    }
    graph.add_controller(dbl);
    let scroll = gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::VERTICAL);
    {
        let a = app.clone();
        scroll.connect_scroll(move |_, _, dy| {
            let i = a.s.borrow().sel;
            a.edit(i, |b| b.q = ((b.q * if dy < 0.0 { 1.1 } else { 1.0 / 1.1 }).clamp(0.1, 10.0) * 100.0).round() / 100.0);
            glib::Propagation::Stop
        });
    }
    graph.add_controller(scroll);
    let motion = gtk::EventControllerMotion::new();
    {
        let a = app.clone();
        motion.connect_motion(move |_, x, y| {
            let (w, h) = size(&a.ui.graph);
            let (old_f, old_h) = { let s = a.s.borrow(); (s.focus, s.hover) };
            let focus = { let s = a.s.borrow(); s.legend_rows.iter().find(|r| y < LEGEND_H && r.1 <= x && x < r.2).map(|r| r.0) };
            let hover = if focus.is_some() { None } else { nearest(&a.s.borrow().bands, x, y, w, h) };
            if (focus, hover) != (old_f, old_h) {
                { let mut s = a.s.borrow_mut(); s.focus = focus; s.hover = hover; }
                a.ui.graph.queue_draw();
            }
        });
    }
    { let a = app.clone(); motion.connect_leave(move |_| { { let mut s = a.s.borrow_mut(); s.focus = None; s.hover = None; } a.ui.graph.queue_draw(); }); }
    graph.add_controller(motion);

    // undo / redo
    let keys = gtk::ShortcutController::new();
    keys.set_scope(gtk::ShortcutScope::Global);
    for (accel, step) in [("<Control>z", -1i64), ("<Control><Shift>z", 1)] {
        let a = app.clone();
        let action = gtk::CallbackAction::new(move |_, _| {
            let p = a.s.borrow().pos as i64 + step;
            if p >= 0 { a.goto(p as usize) }
            glib::Propagation::Stop
        });
        keys.add_shortcut(gtk::Shortcut::new(gtk::ShortcutTrigger::parse_string(accel), Some(action)));
    }
    win.add_controller(keys);

    // redraw on the display's frame clock while music plays; DAC status lines from the link thread
    {
        let a = app.clone();
        let was_playing = Cell::new(false);
        graph.add_tick_callback(move |_, _| {
            let (playing, hold, rms) = { let s = a.spec.lock().unwrap(); (s.playing(), s.hold[0].max(s.hold[1]), s.rms[0].max(s.rms[1])) };
            let playing = playing || a.s.borrow().fading; // keep redrawing until the fade-out is done
            // redraw every frame while playing, and once more when it stops (paused: the DAC stops, no more data)
            let stopped = was_playing.replace(playing) && !playing; // replace first: `||` would skip it while playing
            if playing || stopped {
                a.ui.graph.queue_draw();
                a.ui.meter.queue_draw();
            }
            while let Ok(m) = srx.try_recv() {
                a.s.borrow_mut().status = m;
                a.show_status();
            }
            let due = a.s.borrow().meter_text_at.is_none_or(|t| t.elapsed() > Duration::from_millis(200)); // text relayout is costly: 5/s
            if due {
                a.s.borrow_mut().meter_text_at = Some(Instant::now());
                if !playing {
                    a.ui.meter_text.set_visible(false);
                    a.ui.meter.set_tooltip_text(Some("Input level (before EQ), left and right: nothing playing"));
                    a.ui.meter.queue_draw();
                } else {
                    let boost = { let s = a.s.borrow(); s.max_boost + s.preamp };
                    let risk = hold + boost;
                    a.ui.meter_text.set_text("may clip"); // only worth header space when it's a problem
                    a.ui.meter_text.set_visible(risk > 0.0);
                    a.ui.meter.set_tooltip_text(Some(&format!("Input level (before EQ), left and right · peak {hold:.1} dB · avg {rms:.0} dB · {}", if risk > 0.0 { format!("may clip: EQ adds +{} dB", g(boost)) } else { format!("{:.1} dB spare", -risk) })));
                }
            }
            glib::ControlFlow::Continue
        });
    }

    { let a = app.clone(); dac_dd.connect_selected_notify(move |_| if !a.quiet.get() { a.use_dac() }); }
    app.scan_dacs();
    { let a = app.clone(); glib::timeout_add_local(Duration::from_secs(2), move || { a.scan_dacs(); a.check_rate(); glib::ControlFlow::Continue }); } // plug / unplug / VM
    app.update_fit_btn();
    app.changed(false);
    app.record();
    win.present();
}

/// The app was called topping-peq until 2027-01: move its folders once so presets, curves and history carry over.
fn migrate_dirs() {
    for base in [".config", ".local/share", ".local/state", ".cache"] {
        let (old, new) = (home(&format!("{base}/topping-peq")), home(&format!("{base}/hardeq")));
        if old.is_dir() && !new.exists() {
            let _ = std::fs::rename(&old, &new);
        }
    }
}

fn main() -> glib::ExitCode {
    migrate_dirs();
    let arg = std::env::args().nth(1).map(PathBuf::from);
    let src = arg.clone().unwrap_or_else(save_path);
    let (preamp, bands) = std::fs::read_to_string(&src).ok().and_then(|t| eq::parse(&t).ok()).unwrap_or_else(|| (0.0, (0..10).map(Band::default_for).collect()));
    let opened = arg.map(|p| format!("opened {}", p.file_name().unwrap_or_default().to_string_lossy()));
    let gapp = adw::Application::builder().application_id("io.github.vbabiy.HardEQ").build();
    // one instance: a second launch activates this one (same app id over D-Bus); show the window it has
    gapp.connect_activate(move |a| match a.active_window() {
        Some(w) => w.present(),
        None => build(a, preamp, bands.clone(), opened.clone()),
    });
    gapp.run_with_args::<&str>(&[])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_abouts() {
        assert!(target_about("Harman in-ear 2019 without bass (711)").starts_with("Harman 2019 without"));
        assert!(target_about("Harman in-ear 2019 (711)").ends_with("For 711 coupler measurements."));
        assert!(target_about("IEM JM-1 DF (Tilt_ -0.9dB_Oct, B_ 2dB, T_ 2dB, 3kHz_ -2dB) Target").starts_with("Made for B&K 5128"));
        assert_eq!(target_about("Something Else"), "");
    }

    #[test]
    fn autoeq_types() {
        assert_eq!(autoeq_type("Super Review/in-ear/AFUL%20Acoustics%20MagicOne"), "in-ear");
        assert_eq!(autoeq_type("crinacle/EARS + 711 over-ear/HIFIMAN%20Arya"), "over-ear");
        assert_eq!(autoeq_type("Rtings/earbud/Apple%20AirPods"), "earbud");
        assert_eq!(autoeq_type("Someone/headphones/X"), "");
    }

    #[test]
    fn autoeq_index_and_preset_tags() {
        let md = "# Index\n- [AFUL MagicOne (foam eartips)](./Jaytiss/in-ear/AFUL%20MagicOne%20(foam%20eartips)) by Jaytiss\n- [1MORE Aero](./HypetheSonics/GRAS%20RA0045%20in-ear/1MORE%20Aero) by HypetheSonics on GRAS RA0045\n- [Focal Clear Mg](./crinacle/GRAS%2043AG-7%20over-ear/Focal%20Clear%20Mg) by crinacle on GRAS 43AG-7\n";
        let r = parse_autoeq_index(md);
        assert_eq!(r.len(), 2);
        assert_eq!((r[0].name.as_str(), r[0].path.as_str(), r[0].by.as_str()), ("AFUL MagicOne (foam eartips)", "Jaytiss/in-ear/AFUL%20MagicOne%20(foam%20eartips)", "Jaytiss"));
        assert_eq!(r[1].by, "HypetheSonics on GRAS RA0045");
        assert_eq!(preset_headphones("# Headphones: AFUL MagicOne\nPreamp: -6 dB\n").as_deref(), Some("AFUL MagicOne"));
        assert_eq!(preset_headphones("Preamp: -6 dB\n"), None);
        assert_eq!(live_rate("PEQ on, 352.8 kHz, fw 0.57  ·  82 writes ok", 176_400), "PEQ on, 176.4 kHz, fw 0.57  ·  82 writes ok");
        assert_eq!(live_rate("no DAC", 48_000), "no DAC");
        assert_eq!(sink_rate("53473\talsa_output.usb-Topping_D90_III_Discrete-00.HiFi__Headphones__sink\tPipeWire\ts32le 2ch 352800Hz\tRUNNING"), Some(352_800));
        assert!(eq::parse("# Headphones: X\nPreamp: -6 dB\n").is_ok()); // the tag doesn't break loading
        for (name, text) in TOPPING_PRESETS {
            let (_, b) = eq::parse(&format!("# Topping built-in preset (from the D90)\n{text}")).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!(b.len(), 10);
            assert!(b[0].on);
        }
    }
}
