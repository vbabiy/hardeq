//! GTK4 window for the Topping D90 III Discrete PEQ (Rust port of ../topping_peq_gui.py, same files).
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
fn save_path() -> PathBuf { home(".config/topping-peq/eq.txt") }
fn prefs_path() -> PathBuf { home(".config/topping-peq/gui.json") }
fn history_path() -> PathBuf { home(".config/topping-peq/history.json") }
fn presets_dir() -> PathBuf { home(".config/topping-peq/presets") }
fn curves_dir() -> PathBuf { home(".local/share/topping-peq/curves") }
fn tunings_dir() -> PathBuf { PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../tunings")) }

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
    shown: Vec<f64>, // spectrum as displayed: eases toward the newest data every frame, so motion is smooth at any data rate
}

struct Ui {
    win: adw::ApplicationWindow,
    title: adw::WindowTitle,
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
}

struct App {
    s: RefCell<State>,
    ui: Ui,
    quiet: Cell<bool>, // set while the code itself updates widgets, so their signals don't count as edits
    spec: Arc<Mutex<spectrum::Spec>>,
    link: mpsc::Sender<dac::Target>,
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
            let label = format!("Preamp {}{:.1} dB{}", if s.preamp >= 0.0 { "+" } else { "" }, s.preamp, if auto { " · auto" } else { "" });
            (s.preamp, s.bands.clone(), label, s.restoring)
        };
        self.quiet.set(true);
        if auto {
            self.ui.pre.set_value(preamp);
        }
        self.quiet.set(false);
        self.ui.pre.set_sensitive(!auto);
        self.ui.pre_btn.set_label(&label);
        self.ui.explain.set_text(&eq::explain(preamp, &bands, bypass));
        self.refresh();
        self.ui.graph.queue_draw();
        let _ = self.link.send(dac::targets(preamp, &bands, bypass));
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
        let files: Vec<(PathBuf, bool)> = txts(presets_dir()).into_iter().map(|p| (p, true)).chain(txts(tunings_dir()).into_iter().map(|p| (p, false))).collect();
        if files.is_empty() {
            list.append(&gtk::Label::builder().label("No presets yet: name the current EQ above and Save").css_classes(["dim-label"]).margin_top(8).margin_bottom(8).build());
        }
        for (path, mine) in files {
            let stem = path.file_stem().unwrap_or_default().to_string_lossy().to_string();
            let row = gtk::Box::builder().spacing(6).margin_start(6).margin_end(6).margin_top(2).margin_bottom(2).build();
            let lbl = gtk::Label::builder().label(format!("{stem}{}", if mine { "" } else { "  (tuning)" })).xalign(0.0).build();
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
            if mine {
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
            Err(e) => self.ui.explain.set_text(&format!("Could not load {stem}: {e}")),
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
        if self.s.borrow().focus == Some(name) {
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
            let target = self.spec.lock().unwrap().db.clone();
            let mut s = self.s.borrow_mut();
            s.shown.iter_mut().zip(&target).for_each(|(v, t)| *v += (t - *v) * 0.45);
            s.shown.clone()
        };
        let playing = {
            let s = self.s.borrow();
            let (_, _, _, eqc, _) = s.cache.as_ref().unwrap();
            let spec = self.spec.lock().unwrap();
            let playing = spec.playing();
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
                for p in &pts {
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
        let key = format!("{w}x{h} {playing} {:?} {:?} {:?} {:?}", { let s = self.s.borrow(); (s.sel, s.focus, s.hover, s.grab.map(|g| g.0)) }, self.s.borrow().curve_names, bypass, self.ui.graph.scale_factor());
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
        pen.text(10.0, LEGEND_H + 20.0, &format!("{fps:.0} fps"), 12.0, (0.55, 0.9, 0.55), 0.8);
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
            if focus == Some(name) {
                pen.rect(lx, 3.0, wd - 8.0, LEGEND_H - 6.0, WHITE, 0.12);
            }
            if *name == "Target" {
                pen.rect(lx + 6.0, ly - 5.0, 9.0, 4.0, *c, 1.0);
                pen.rect(lx + 19.0, ly - 5.0, 9.0, 4.0, *c, 1.0);
            } else {
                pen.rect(lx + 6.0, ly - 5.0, 22.0, 4.0, *c, 1.0);
            }
            pen.text(lx + 34.0, ly, name, 12.0, WHITE, if focus == Some(name) { 1.0 } else { 0.75 });
            lx += wd;
        }
        if let Some(help) = items.iter().find(|i| Some(i.0) == focus).map(|i| i.2) {
            pen.text(10.0, ly, help, 12.0, (1.0, 0.85, 0.5), 1.0);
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
    let css = gtk::CssProvider::new();
    let mut rules: String = BAND_RGB.iter().enumerate().map(|(i, (r, g, b))| format!(".band{i} {{ color: rgb({:.0},{:.0},{:.0}); font-weight: bold; }}\n", r * 255., g * 255., b * 255.)).collect();
    rules += ".compare-card { background: #2b2b31; border-radius: 12px; border: 1px solid alpha(white, 0.08); box-shadow: 0 8px 28px alpha(black, 0.55); }\n\
              .strip { border-radius: 10px; padding: 6px 2px; background: alpha(white, 0.03); }\n\
              .strip.off > *:not(:first-child) { opacity: 0.35; }\n\
              .strip.off > box:first-child > button:first-child { filter: grayscale(1); opacity: 0.5; }\n\
              .strip.selected { background: alpha(white, 0.10); box-shadow: inset 0 0 0 2px alpha(white, 0.35); }";
    css.load_from_string(&rules);
    gtk::style_context_add_provider_for_display(&gdk::Display::default().unwrap(), &css, gtk::STYLE_PROVIDER_PRIORITY_APPLICATION);

    let win = adw::ApplicationWindow::builder().application(gapp).title("Topping D90 PEQ").default_width(1400).default_height(1000).build();
    let title = adw::WindowTitle::new("Topping D90 PEQ", "not connected yet");
    let head = adw::HeaderBar::builder().title_widget(&title).build();

    // header, left: EQ switch, reset, preamp pill, stereo meter
    let eq_on = gtk::Switch::builder().active(true).valign(gtk::Align::Center).tooltip_text("A/B: turn the EQ off to compare (preamp kept, so loudness stays fair)").build();
    let byp = gtk::Box::builder().spacing(8).margin_start(4).margin_end(6).build();
    byp.append(&gtk::Label::new(Some("EQ")));
    byp.append(&eq_on);
    let flat = gtk::Button::builder().icon_name("edit-undo-symbolic").css_classes(["flat"]).tooltip_text("Reset all: every band back to its default (Bell, 0 dB, Q 1.41), Auto preamp on").build();
    let auto = gtk::CheckButton::builder().label("Auto preamp").active(true).tooltip_text("Lower the volume by the biggest boost so nothing clips").build();
    let pre = gtk::SpinButton::with_range(-30.0, 0.0, 0.5);
    pre.set_value(preamp);
    let pre_box = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(8).margin_top(8).margin_bottom(8).margin_start(8).margin_end(8).build();
    let pre_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    pre_row.append(&gtk::Label::new(Some("Preamp dB")));
    pre_row.append(&pre);
    pre_box.append(&auto);
    pre_box.append(&pre_row);
    let pre_btn = gtk::MenuButton::builder().popover(&gtk::Popover::builder().child(&pre_box).build()).css_classes(["pill"]).tooltip_text("Overall volume before the EQ").build();
    let meter = gtk::DrawingArea::builder().content_width(140).content_height(26).valign(gtk::Align::Center).build();
    let meter_text = gtk::Label::builder().xalign(0.0).css_classes(["caption", "dim-label"]).build();
    for wd in [byp.upcast_ref::<gtk::Widget>(), flat.upcast_ref(), pre_btn.upcast_ref(), meter.upcast_ref(), meter_text.upcast_ref()] {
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
    pbox.append(&gtk::ScrolledWindow::builder().child(&preset_list).propagate_natural_height(true).max_content_height(420).build());
    let presets_pop = gtk::Popover::builder().child(&pbox).build();
    let presets_btn = gtk::MenuButton::builder().label("Presets").popover(&presets_pop).tooltip_text("Save or load EQs").build();
    let hist_list = gtk::ListBox::builder().css_classes(["boxed-list"]).build();
    let hbox = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(6).margin_top(8).margin_bottom(8).margin_start(8).margin_end(8).width_request(420).build();
    hbox.append(&gtk::Label::builder().label("Click a change to go back to it · Ctrl+Z undo · Ctrl+Shift+Z redo").css_classes(["dim-label", "caption"]).build());
    hbox.append(&gtk::ScrolledWindow::builder().child(&hist_list).propagate_natural_height(true).max_content_height(480).build());
    head.pack_end(&gtk::MenuButton::builder().label("History").popover(&gtk::Popover::builder().child(&hbox).build()).tooltip_text("Every change, newest first").build());
    head.pack_end(&presets_btn);
    let cmp_box = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    cmp_box.append(&gtk::Label::new(Some("Compare")));
    cmp_box.append(&gtk::Image::from_icon_name("pan-down-symbolic"));
    let expand = gtk::ToggleButton::builder().child(&cmp_box).css_classes(["flat"]).tooltip_text("Pick your headphones and a target curve to show on the graph").build();
    head.pack_end(&expand);

    // graph + floating Compare card (not a popover: a searchable DropDown inside a popover gets no typing)
    let graph = gpu::Canvas::new();
    let card = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(8).width_request(360).css_classes(["compare-card"]).halign(gtk::Align::End).valign(gtk::Align::Start).margin_top(LEGEND_H as i32 + 8).margin_end(16).build();
    card.append(&gtk::Label::builder().label("COMPARE CURVES").xalign(0.0).css_classes(["caption-heading", "dim-label"]).margin_top(12).margin_start(14).margin_end(14).build());
    let prefs: serde_json::Value = std::fs::read_to_string(prefs_path()).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
    let mut dds = vec![];
    for (key, folder, label) in [("src", "headphones", "Headphones"), ("tgt", "targets", "Target")] {
        let mut names: Vec<String> = std::fs::read_dir(curves_dir().join(folder)).into_iter().flatten().flatten().filter_map(|e| e.path().file_stem().map(|s| s.to_string_lossy().to_string()).filter(|_| e.path().extension().is_some_and(|x| x == "csv"))).collect();
        names.sort_by_key(|n| n.to_lowercase());
        names.insert(0, NONE.into());
        let dd = gtk::DropDown::from_strings(&names.iter().map(String::as_str).collect::<Vec<_>>());
        dd.set_factory(Some(&short_factory(30)));
        dd.set_list_factory(Some(&short_factory(80)));
        dd.set_enable_search(true); // type to filter the 467 headphones
        dd.set_search_match_mode(gtk::StringFilterMatchMode::Substring); // "99" must find "Meze 99"
        dd.set_expression(Some(gtk::PropertyExpression::new(gtk::StringObject::static_type(), None::<gtk::Expression>, "string")));
        if let Some(i) = prefs.get(key).and_then(|v| v.as_str()).and_then(|p| names.iter().position(|n| n == p)) {
            dd.set_selected(i as u32);
        }
        let field = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(4).margin_start(14).margin_end(14).build();
        field.append(&gtk::Label::builder().label(label).xalign(0.0).css_classes(["caption", "dim-label"]).build());
        field.append(&dd);
        card.append(&field);
        dds.push((dd, key, folder, names));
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
    let explain = gtk::Label::builder().xalign(0.0).wrap(true).margin_start(12).margin_end(12).margin_top(6).css_classes(["heading"]).tooltip_text("drag a dot or turn a knob · scroll = finer · right-click dot = on/off · double-click = reset").build();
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
            preamp, bands, sel: 0, grab: None, hover: None, focus: None, legend_rows: vec![], curves: [None, None], curve_names: [NONE.into(), NONE.into()],
            max_boost: 0.0, note: Some(if hist.is_empty() { "opened".into() } else { opened.unwrap_or_default() }).filter(|n| !n.is_empty()), hist, pos, pending: None, restoring: false, cache: None, meter_text_at: None, layer: None, fps: (0, Instant::now(), 0.0), shown: vec![-120.0; spectrum::POINTS], preview: None,
        }),
        ui: Ui { win: win.clone(), title, graph: graph.clone(), meter: meter.clone(), meter_text, eq_on: eq_on.clone(), auto: auto.clone(), pre: pre.clone(), pre_btn, explain, strips, hist_list: hist_list.clone(), preset_list, preset_name: preset_name.clone(), presets_btn, fit_btn: fit_btn.clone(), fit_report },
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
    {
        let a = app.clone();
        let do_save = move || {
            let name = a.ui.preset_name.text().trim().replace('/', "-");
            if name.is_empty() {
                a.ui.preset_name.grab_focus();
                return;
            }
            let (p, b) = { let s = a.s.borrow(); (s.preamp, s.bands.clone()) };
            write_file(&presets_dir().join(format!("{name}.txt")), &eq::dump(p, &b));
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
    for (dd, key, folder, names) in dds {
        let a = app.clone();
        let k = if key == "src" { 0 } else { 1 };
        let load = move |dd: &gtk::DropDown, save: bool| {
            let name = names[dd.selected() as usize].clone();
            let curve = if name == NONE { None } else { Curve::read(&curves_dir().join(folder).join(format!("{name}.csv"))) };
            { let mut s = a.s.borrow_mut(); s.curves[k] = curve; s.curve_names[k] = name.clone(); }
            a.update_fit_btn();
            if save {
                let mut p: serde_json::Value = std::fs::read_to_string(prefs_path()).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(serde_json::json!({}));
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
        graph.add_tick_callback(move |_, _| {
            let (playing, hold, rms) = { let s = a.spec.lock().unwrap(); (s.playing(), s.hold[0].max(s.hold[1]), s.rms[0].max(s.rms[1])) };
            if playing {
                a.ui.graph.queue_draw();
                a.ui.meter.queue_draw();
            }
            while let Ok(m) = srx.try_recv() {
                a.ui.title.set_subtitle(&m);
            }
            let due = a.s.borrow().meter_text_at.is_none_or(|t| t.elapsed() > Duration::from_millis(200)); // text relayout is costly: 5/s
            if due {
                a.s.borrow_mut().meter_text_at = Some(Instant::now());
                if !playing {
                    a.ui.meter_text.set_text("silent");
                    a.ui.meter.set_tooltip_text(Some("Input level (before EQ), left and right: nothing playing"));
                    a.ui.meter.queue_draw();
                } else {
                    let boost = { let s = a.s.borrow(); s.max_boost + s.preamp };
                    let risk = hold + boost;
                    a.ui.meter_text.set_text(&if risk > 0.0 { "may clip".into() } else { format!("{:.1} dB spare", -risk) });
                    a.ui.meter.set_tooltip_text(Some(&format!("Input level (before EQ), left and right · peak {hold:.1} dB · avg {rms:.0} dB{}", if risk > 0.0 { format!(" · EQ adds +{} dB", g(boost)) } else { String::new() })));
                }
            }
            glib::ControlFlow::Continue
        });
    }

    app.update_fit_btn();
    app.changed(false);
    app.record();
    win.present();
}

fn main() -> glib::ExitCode {
    let arg = std::env::args().nth(1).map(PathBuf::from);
    let src = arg.clone().unwrap_or_else(save_path);
    let (preamp, bands) = std::fs::read_to_string(&src).ok().and_then(|t| eq::parse(&t).ok()).unwrap_or_else(|| (0.0, (0..10).map(Band::default_for).collect()));
    let opened = arg.map(|p| format!("opened {}", p.file_name().unwrap_or_default().to_string_lossy()));
    let gapp = adw::Application::builder().application_id("local.topping.peq.rs").build();
    gapp.connect_activate(move |a| build(a, preamp, bands.clone(), opened.clone()));
    gapp.run_with_args::<&str>(&[])
}
