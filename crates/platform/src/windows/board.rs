//! Fenêtre superposée : une couleur clé y est transparente, et la souris la traverse.

use crate::board::Stroke;
use crate::Display;
use anyhow::{ensure, Result};
use std::cell::Cell;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender, TryRecvError};
use windows::core::w;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::*;

/// Tableaux ouverts : la capture GDI ne lit les fenêtres superposées que si on le lui demande.
pub static OPEN: AtomicUsize = AtomicUsize::new(0);

/// Couleur que personne ne dessine.
const KEY: COLORREF = COLORREF(0x0003_0102);

thread_local!(static DRAWN: Cell<HDC> = const { Cell::new(HDC(std::ptr::null_mut())) });

pub struct Waker(isize);

impl Waker {
    pub fn wake(&self) {
        // SAFETY: au pire la fenêtre n'existe plus et l'appel échoue.
        let _ = unsafe { PostMessageW(Some(HWND(self.0 as _)), WM_APP, WPARAM(0), LPARAM(0)) };
    }
}

pub(crate) fn run(d: &Display, rx: Receiver<Stroke>, ready: Sender<Result<Waker>>) {
    // SAFETY: fenêtre et objets GDI créés, utilisés et détruits sur ce seul thread.
    unsafe {
        let o = match Overlay::new(d) {
            Ok(o) => o,
            Err(e) => return drop(ready.send(Err(e))),
        };
        OPEN.fetch_add(1, Ordering::AcqRel);
        let _ = ready.send(Ok(Waker(o.win.0 as isize)));
        let mut m = MSG::default();
        'pump: while GetMessageW(&mut m, None, 0, 0).as_bool() {
            DispatchMessageW(&m);
            loop {
                match rx.try_recv() {
                    Ok(s) => o.draw(&s),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => break 'pump,
                }
            }
        }
        OPEN.fetch_sub(1, Ordering::AcqRel);
    }
}

struct Overlay {
    win: HWND,
    mem: HDC,
    bmp: HBITMAP,
    old: HGDIOBJ,
    size: (i32, i32),
}

impl Overlay {
    unsafe fn new(d: &Display) -> Result<Self> {
        super::attach_input_desktop();
        // SAFETY: chaînes statiques ; chaque objet créé est vérifié puis libéré dans `drop`.
        unsafe {
            let module = GetModuleHandleW(None)?.into();
            let name = w!("VifdeskDessin");
            RegisterClassW(&WNDCLASSW { lpfnWndProc: Some(proc), hInstance: module, lpszClassName: name, ..Default::default() });
            let size = (d.width as i32, d.height as i32);
            let ex = WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE;
            let win = CreateWindowExW(ex, name, name, WS_POPUP, d.x, d.y, size.0, size.1, None, None, Some(module), None)?;
            let dc = GetDC(Some(win));
            let mem = CreateCompatibleDC(Some(dc));
            let bmp = CreateCompatibleBitmap(dc, size.0, size.1);
            ReleaseDC(Some(win), dc);
            let old = SelectObject(mem, bmp.into());
            let o = Self { win, mem, bmp, old, size };
            ensure!(!bmp.is_invalid(), "mémoire insuffisante pour le dessin");
            let brush = CreateSolidBrush(KEY);
            FillRect(mem, &RECT { left: 0, top: 0, right: size.0, bottom: size.1 }, brush);
            let _ = DeleteObject(brush.into());
            DRAWN.set(mem);
            SetLayeredWindowAttributes(win, KEY, 255, LWA_COLORKEY)?;
            let _ = ShowWindow(win, SW_SHOWNOACTIVATE);
            Ok(o)
        }
    }

    unsafe fn draw(&self, s: &Stroke) {
        let color = s.color.map_or(KEY, |[r, g, b]| COLORREF(u32::from_le_bytes([r, g, b, 0])));
        let points: Vec<POINT> = s.points.iter().map(|p| POINT { x: p.0, y: p.1 }).collect();
        // SAFETY: objets GDI valides de ce thread.
        unsafe {
            // Un crayon épais a des bouts et des coudes arrondis.
            let pen = CreatePen(PS_SOLID, s.width as i32, color);
            let old = SelectObject(self.mem, pen.into());
            let _ = Polyline(self.mem, &points);
            SelectObject(self.mem, old);
            let _ = DeleteObject(pen.into());
            let m = s.width as i32 + 1;
            let x = points.iter().map(|p| p.x).min().unwrap_or(0) - m;
            let y = points.iter().map(|p| p.y).min().unwrap_or(0) - m;
            let w = points.iter().map(|p| p.x).max().unwrap_or(0) + m - x;
            let h = points.iter().map(|p| p.y).max().unwrap_or(0) + m - y;
            let dc = GetDC(Some(self.win));
            let _ = BitBlt(dc, x, y, w.min(self.size.0), h.min(self.size.1), Some(self.mem), x, y, SRCCOPY);
            ReleaseDC(Some(self.win), dc);
            let _ = GdiFlush();
            // Repasse devant une fenêtre « toujours visible » ouverte entre-temps.
            let keep = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
            let _ = SetWindowPos(self.win, Some(HWND_TOPMOST), 0, 0, 0, 0, keep);
        }
    }
}

impl Drop for Overlay {
    fn drop(&mut self) {
        // SAFETY: objets créés dans `new`, libérés une seule fois.
        unsafe {
            DRAWN.set(HDC::default());
            SelectObject(self.mem, self.old);
            let _ = DeleteObject(self.bmp.into());
            let _ = DeleteDC(self.mem);
            let _ = DestroyWindow(self.win);
        }
    }
}

unsafe extern "system" fn proc(win: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if m == WM_PAINT {
        let mut ps = PAINTSTRUCT::default();
        // SAFETY: séquence BeginPaint, copie, EndPaint sur la fenêtre de ce thread.
        unsafe {
            let dc = BeginPaint(win, &mut ps);
            let r = ps.rcPaint;
            let mem = DRAWN.get();
            if !mem.is_invalid() {
                let _ = BitBlt(dc, r.left, r.top, r.right - r.left, r.bottom - r.top, Some(mem), r.left, r.top, SRCCOPY);
            }
            let _ = EndPaint(win, &ps);
        }
        return LRESULT(0);
    }
    // SAFETY: transmission des paramètres reçus.
    unsafe { DefWindowProcW(win, m, w, l) }
}
