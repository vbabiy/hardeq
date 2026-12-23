//! A widget drawn with GTK's GPU renderer (GSK paths) instead of cairo, which rasterises on the CPU:
//! the graph is millions of pixels of translucent fills, so cairo at 60 fps costs most of a core.
use gtk::{gdk, glib, graphene, gsk, pango, prelude::*, subclass::prelude::*};
use std::cell::RefCell;

type DrawFn = Box<dyn Fn(&Pen, f64, f64)>;

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct Canvas {
        pub draw: RefCell<Option<DrawFn>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for Canvas {
        const NAME: &'static str = "PeqCanvas";
        type Type = super::Canvas;
        type ParentType = gtk::Widget;
    }

    impl ObjectImpl for Canvas {}

    impl WidgetImpl for Canvas {
        fn snapshot(&self, snapshot: &gtk::Snapshot) {
            let w = self.obj();
            if let Some(f) = self.draw.borrow().as_ref() {
                f(&Pen { s: snapshot, w: w.upcast_ref() }, w.width() as f64, w.height() as f64);
            }
        }
        fn measure(&self, o: gtk::Orientation, _for: i32) -> (i32, i32, i32, i32) {
            let min = if o == gtk::Orientation::Horizontal { 320 } else { 220 };
            (min, min, -1, -1)
        }
    }
}

glib::wrapper! {
    pub struct Canvas(ObjectSubclass<imp::Canvas>) @extends gtk::Widget, @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget;
}

impl Canvas {
    pub fn new() -> Canvas {
        glib::Object::builder().property("hexpand", true).property("vexpand", true).build()
    }
    pub fn set_draw(&self, f: impl Fn(&Pen, f64, f64) + 'static) {
        *self.imp().draw.borrow_mut() = Some(Box::new(f));
    }
}

pub type Rgb = (f64, f64, f64);

pub fn color(c: Rgb, a: f64) -> gdk::RGBA {
    gdk::RGBA::new(c.0 as f32, c.1 as f32, c.2 as f32, a as f32)
}

/// Polyline through points; closed when `close`.
pub fn path(pts: impl IntoIterator<Item = (f64, f64)>, close: bool) -> gsk::Path {
    let b = gsk::PathBuilder::new();
    for (i, (x, y)) in pts.into_iter().enumerate() {
        if i == 0 { b.move_to(x as f32, y as f32) } else { b.line_to(x as f32, y as f32) }
    }
    if close {
        b.close();
    }
    b.to_path()
}

/// Drawing helpers over a GTK snapshot.
pub struct Pen<'a> {
    pub s: &'a gtk::Snapshot,
    w: &'a gtk::Widget,
}

impl<'a> Pen<'a> {
    pub fn new(s: &'a gtk::Snapshot, w: &'a gtk::Widget) -> Pen<'a> {
        Pen { s, w }
    }
    pub fn widget(&self) -> &gtk::Widget {
        self.w
    }
    /// Vertical gradient bar from y down to bottom; the gradient spans y0..y1 so neighbouring bars line up.
    pub fn gradient_bar(&self, x: f64, y: f64, w: f64, bottom: f64, y0: f64, y1: f64, c: Rgb, a0: f64, a1: f64) {
        let stops = [gsk::ColorStop::new(0.0, color(c, a0)), gsk::ColorStop::new(1.0, color(c, a1))];
        self.s.append_linear_gradient(
            &graphene::Rect::new(x as f32, y as f32, w as f32, (bottom - y).max(0.0) as f32),
            &graphene::Point::new(0.0, y0 as f32),
            &graphene::Point::new(0.0, y1 as f32),
            &stops,
        );
    }
    pub fn rect(&self, x: f64, y: f64, w: f64, h: f64, c: Rgb, a: f64) {
        self.s.append_color(&color(c, a), &graphene::Rect::new(x as f32, y as f32, w as f32, h as f32));
    }
    pub fn fill(&self, p: &gsk::Path, c: Rgb, a: f64) {
        self.s.append_fill(p, gsk::FillRule::Winding, &color(c, a));
    }
    pub fn stroke(&self, p: &gsk::Path, width: f64, c: Rgb, a: f64, dash: &[f32]) {
        let st = gsk::Stroke::new(width as f32);
        st.set_line_join(gsk::LineJoin::Round);
        if !dash.is_empty() {
            st.set_dash(dash);
        }
        self.s.append_stroke(p, &st, &color(c, a));
    }
    /// Fill a path with a vertical gradient from (c, a0) at y0 to (c, a1) at y1.
    pub fn fill_gradient(&self, p: &gsk::Path, w: f64, y0: f64, y1: f64, c: Rgb, a0: f64, a1: f64) {
        self.s.push_fill(p, gsk::FillRule::Winding);
        let stops = [gsk::ColorStop::new(0.0, color(c, a0)), gsk::ColorStop::new(1.0, color(c, a1))];
        self.s.append_linear_gradient(
            &graphene::Rect::new(0.0, 0.0, w as f32, y1 as f32),
            &graphene::Point::new(0.0, y0 as f32),
            &graphene::Point::new(0.0, y1 as f32),
            &stops,
        );
        self.s.pop();
    }
    pub fn circle(&self, x: f64, y: f64, r: f64) -> gsk::Path {
        let b = gsk::PathBuilder::new();
        b.add_circle(&graphene::Point::new(x as f32, y as f32), r as f32);
        b.to_path()
    }
    fn layout(&self, t: &str, size: f64, bold: bool) -> pango::Layout {
        let l = self.w.create_pango_layout(Some(t));
        let mut fd = pango::FontDescription::from_string("sans");
        fd.set_absolute_size(size * pango::SCALE as f64);
        if bold {
            fd.set_weight(pango::Weight::Bold);
        }
        l.set_font_description(Some(&fd));
        l
    }
    pub fn text_width(&self, t: &str, size: f64) -> f64 {
        self.layout(t, size, false).pixel_size().0 as f64
    }
    /// Text with its baseline at y; returns its width.
    pub fn text(&self, x: f64, y: f64, t: &str, size: f64, c: Rgb, a: f64) -> f64 {
        self.text_ex(x, y, t, size, c, a, false)
    }
    pub fn text_ex(&self, x: f64, y: f64, t: &str, size: f64, c: Rgb, a: f64, bold: bool) -> f64 {
        let l = self.layout(t, size, bold);
        let base = l.baseline() as f64 / pango::SCALE as f64;
        self.s.save();
        self.s.translate(&graphene::Point::new(x as f32, (y - base) as f32));
        self.s.append_layout(&l, &color(c, a));
        self.s.restore();
        l.pixel_size().0 as f64
    }
}
