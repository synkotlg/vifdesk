//! Repli GDI : machines virtuelles, sessions à distance, écrans pivotés. Sans notification de
//! changement, on relit l'écran à cadence réduite et l'encodeur compare.

use super::bitmap_info;
use crate::{Capture, Display};
use anyhow::{ensure, Context, Result};
use std::time::{Duration, Instant};
use vifdesk_core::codec::{FrameRef, Rect};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN};

const INTERVAL: Duration = Duration::from_millis(33);

pub struct GdiCapture {
    screen: HDC,
    mem: HDC,
    bmp: HBITMAP,
    old: HGDIOBJ,
    bits: *mut u8,
    d: Display,
    desk: (i32, i32),
    last: Option<Instant>,
}

fn desk_size() -> (i32, i32) {
    // SAFETY: appels sans pointeur.
    unsafe { (GetSystemMetrics(SM_CXVIRTUALSCREEN), GetSystemMetrics(SM_CYVIRTUALSCREEN)) }
}

impl GdiCapture {
    pub fn new(d: &Display) -> Result<Self> {
        // SAFETY: chaque objet créé est vérifié, puis libéré dans `drop`.
        unsafe {
            let screen = GetDC(None);
            ensure!(!screen.is_invalid(), "écran inaccessible");
            let mem = CreateCompatibleDC(Some(screen));
            let mut bits = std::ptr::null_mut();
            let bi = bitmap_info(d.width as usize, d.height as usize);
            let bmp = CreateDIBSection(Some(screen), &bi, DIB_RGB_COLORS, &mut bits, None, 0);
            let Ok(bmp) = bmp else {
                let _ = DeleteDC(mem);
                ReleaseDC(None, screen);
                return Err(bmp.unwrap_err()).context("mémoire image GDI");
            };
            let old = SelectObject(mem, bmp.into());
            Ok(Self { screen, mem, bmp, old, bits: bits.cast(), d: d.clone(), desk: desk_size(), last: None })
        }
    }
}

impl Capture for GdiCapture {
    fn next(&mut self, timeout: Duration, f: &mut dyn FnMut(&FrameRef)) -> Result<bool> {
        if let Some(last) = self.last {
            let wait = (last + INTERVAL).saturating_duration_since(Instant::now());
            std::thread::sleep(wait.min(timeout));
            if wait > timeout {
                return Ok(false);
            }
        }
        ensure!(desk_size() == self.desk, "configuration d'écran modifiée");
        self.last = Some(Instant::now());
        let (w, h) = (self.d.width as usize, self.d.height as usize);
        // SAFETY: la mémoire du DIB (w * h * 4 octets) reste valide jusqu'à `drop`.
        let data = unsafe {
            BitBlt(self.mem, 0, 0, w as i32, h as i32, Some(self.screen), self.d.x, self.d.y, SRCCOPY)
                .context("copie de l'écran")?;
            let _ = GdiFlush();
            std::slice::from_raw_parts(self.bits, w * h * 4)
        };
        f(&FrameRef { data, stride: w * 4, width: w, height: h, dirty: &[Rect::new(0, 0, w, h)] });
        Ok(true)
    }

    fn method(&self) -> &'static str {
        "GDI"
    }
}

impl Drop for GdiCapture {
    fn drop(&mut self) {
        // SAFETY: objets créés dans `new`, libérés une seule fois.
        unsafe {
            SelectObject(self.mem, self.old);
            let _ = DeleteObject(self.bmp.into());
            let _ = DeleteDC(self.mem);
            ReleaseDC(None, self.screen);
        }
    }
}
