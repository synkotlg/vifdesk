//! Fenêtre découpée à la forme des traits (extension SHAPE) : pas besoin de gestionnaire de composition.

use super::connect;
use crate::board::Stroke;
use crate::Display;
use anyhow::Result;
use std::sync::mpsc::{Receiver, Sender};
use x11rb::connection::Connection;
use x11rb::protocol::shape::{self, ConnectionExt as _, SK, SO};
use x11rb::protocol::xproto::{self, ConnectionExt as _, *};
use x11rb::rust_connection::RustConnection;

/// Le thread attend directement les traits : le serveur X redessine seul la fenêtre.
pub struct Waker;

impl Waker {
    pub fn wake(&self) {}
}

struct Overlay {
    conn: RustConnection,
    win: Window,
    ink: Pixmap,
    mask: Pixmap,
    ink_gc: Gcontext,
    mask_gc: Gcontext,
}

pub(crate) fn run(d: &Display, rx: Receiver<Stroke>, ready: Sender<Result<Waker>>) {
    let o = match Overlay::new(d) {
        Ok(o) => o,
        Err(e) => return drop(ready.send(Err(e))),
    };
    let _ = ready.send(Ok(Waker));
    for s in rx {
        if let Err(e) = o.draw(&s) {
            log::warn!("dessin interrompu : {e:#}");
            return;
        }
    }
    // Fermer la connexion détruit la fenêtre.
}

impl Overlay {
    fn new(d: &Display) -> Result<Self> {
        let (conn, screen) = connect()?;
        conn.shape_query_version()?.reply()?;
        let (w, h) = (d.width as u16, d.height as u16);
        let id = || conn.generate_id();
        let (win, ink, mask, ink_gc, mask_gc) = (id()?, id()?, id()?, id()?, id()?);
        conn.create_pixmap(screen.root_depth, ink, screen.root, w, h)?;
        conn.create_pixmap(1, mask, screen.root, w, h)?;
        let gc = CreateGCAux::new().cap_style(CapStyle::ROUND).join_style(JoinStyle::ROUND).graphics_exposures(0);
        conn.create_gc(ink_gc, ink, &gc)?;
        conn.create_gc(mask_gc, mask, &gc.foreground(0))?;
        let all = Rectangle { x: 0, y: 0, width: w, height: h };
        conn.poly_fill_rectangle(mask, mask_gc, &[all])?;
        let aux = CreateWindowAux::new().override_redirect(1).background_pixmap(ink);
        let class = WindowClass::INPUT_OUTPUT;
        conn.create_window(screen.root_depth, win, screen.root, d.x as i16, d.y as i16, w, h, 0, class, 0, &aux)?;
        conn.shape_mask(SO::SET, SK::BOUNDING, win, 0, 0, mask)?;
        // Aucune zone sensible : les clics passent au travers.
        conn.shape_rectangles(SO::SET, SK::INPUT, xproto::ClipOrdering::UNSORTED, win, 0, 0, &[])?;
        conn.map_window(win)?.check()?;
        Ok(Self { conn, win, ink, mask, ink_gc, mask_gc })
    }

    fn draw(&self, s: &Stroke) -> Result<()> {
        let c = &self.conn;
        let points: Vec<Point> = s.points.iter().map(|p| Point { x: p.0 as i16, y: p.1 as i16 }).collect();
        let pen = ChangeGCAux::new().line_width(s.width);
        let on = s.color.is_some() as u32;
        c.change_gc(self.mask_gc, &pen.foreground(on))?;
        c.poly_line(CoordMode::ORIGIN, self.mask, self.mask_gc, &points)?;
        if let Some([r, g, b]) = s.color {
            c.change_gc(self.ink_gc, &pen.foreground(u32::from_be_bytes([0, r, g, b])))?;
            c.poly_line(CoordMode::ORIGIN, self.ink, self.ink_gc, &points)?;
        }
        c.configure_window(self.win, &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE))?;
        c.shape_mask(shape::SO::SET, SK::BOUNDING, self.win, 0, 0, self.mask)?;
        // Les zones nouvelles sont peintes par le serveur ; un trait repassant sur un autre, non.
        let m = s.width as i16 + 1;
        let (x0, y0) = points.iter().fold((i16::MAX, i16::MAX), |a, p| (a.0.min(p.x), a.1.min(p.y)));
        let (x1, y1) = points.iter().fold((0, 0), |a: (i16, i16), p| (a.0.max(p.x), a.1.max(p.y)));
        let (x, y) = ((x0 - m).max(0), (y0 - m).max(0));
        c.copy_area(self.ink, self.win, self.ink_gc, x, y, x, y, (x1 + m - x) as u16, (y1 + m - y) as u16)?;
        c.flush()?;
        Ok(())
    }
}
