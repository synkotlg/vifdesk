//! Fenêtre animée pour les mesures.
//!   mire LARGEUR HAUTEUR IMAGES_PAR_SECONDE SECONDES [video | page | fenetre | reprise | bascule]
//!
//! `video` : photographie en mouvement. `page` : texte et images qui défilent. `fenetre` : une fenêtre de
//! texte déplacée au-dessus d'un fond photographique. `reprise` : la page défile 0,4 s, puis s'arrête 0,6 s. `bascule` : une tout
//! autre page toutes les 0,8 s. Ces deux derniers montrent le retard de la première image qui suit un calme.
//!
//! Le coin supérieur gauche porte l'heure, en 24 carrés noirs ou blancs : `sonde` y lit l'âge de l'image. Une fenêtre d'au moins
//! 1584x848 la porte aussi vers le bas à droite : une image envoyée en plusieurs fois y arrive en dernier.

use std::time::{Duration, Instant};

/// Images BGRA de la mire.
struct Scene {
    w: usize,
    h: usize,
    photo: (usize, Vec<u8>),
    page: (usize, Vec<u8>),
}

fn noise(r: &mut u32) -> u32 {
    *r = r.wrapping_mul(1664525).wrapping_add(1013904223);
    *r >> 8
}

fn photo(w: usize, h: usize) -> Vec<u8> {
    let mut big = vec![0u8; w * h * 4];
    let mut r = 1u32;
    for y in 0..h {
        for x in 0..w {
            let (fx, fy, g) = (x as f32 / 41.0, y as f32 / 33.0, (noise(&mut r) >> 20) as f32);
            let p = (y * w + x) * 4;
            big[p] = (128.0 + 80.0 * (fx + fy).sin() + g) as u8;
            big[p + 1] = (128.0 + 80.0 * (fx * 0.6 - fy).cos() + g) as u8;
            big[p + 2] = (128.0 + 80.0 * (fy * 1.4 + fx * 0.2).sin() + g) as u8;
        }
    }
    big
}

/// Lignes de faux texte lissé sur fond blanc, avec une image tous les 700 pixels.
fn page(w: usize, h: usize) -> Vec<u8> {
    let mut px = vec![255u8; w * h * 4];
    let mut r = 7u32;
    let art = photo(w / 3, 200);
    for line in 0..h / 22 {
        let y0 = line * 22 + 4;
        if y0 % 700 > 480 {
            continue;
        }
        let mut x = 24;
        let end = w - 24 - noise(&mut r) as usize % (w / 3);
        while x + 10 < end {
            if noise(&mut r).is_multiple_of(6) {
                x += 8;
                continue;
            }
            // Un « caractère » : quelques traits d'épaisseur et de gris variables.
            let shape = noise(&mut r);
            for y in 0..12 {
                for c in 0..7 {
                    let on = (shape >> ((y / 3) * 4 + c / 2)) & 1 == 1;
                    if on && y0 + y < h {
                        let g = 20 + ((shape >> (c + y % 5)) % 90) as u8;
                        px[((y0 + y) * w + x + c) * 4..][..3].fill(g);
                    }
                }
            }
            x += 9;
        }
    }
    for top in (490..h.saturating_sub(200)).step_by(700) {
        for y in 0..200 {
            let row = w / 3 * 4;
            px[((top + y) * w + 24) * 4..][..row].copy_from_slice(&art[y * row..][..row]);
        }
    }
    px
}

/// Second repère, le même que dans `sonde`.
const LOW: (usize, usize) = (1200, 832);

impl Scene {
    fn new(w: usize, h: usize) -> Self {
        Self { w, h, photo: (w + 600, photo(w + 600, h + 200)), page: (w, page(w, h * 4)) }
    }

    fn blit(dst: &mut [u8], w: usize, h: usize, at: (usize, usize), size: (usize, usize), src: &(usize, Vec<u8>), from: (usize, usize)) {
        for y in 0..size.1.min(h.saturating_sub(at.1)) {
            let n = size.0.min(w - at.0) * 4;
            dst[((at.1 + y) * w + at.0) * 4..][..n].copy_from_slice(&src.1[((from.1 + y) * src.0 + from.0) * 4..][..n]);
        }
    }

    fn draw(&self, mode: &str, t: f32, img: &mut [u8]) {
        let (w, h) = (self.w, self.h);
        let wave = |a: f32, s: f32, half: usize| (half as f32 * (1.0 + 0.97 * (t * a + s).sin())) as usize;
        match mode {
            "page" => Self::blit(img, w, h, (0, 0), (w, h), &self.page, (0, wave(0.5, 0.0, h * 3 / 2))),
            "fenetre" => {
                Self::blit(img, w, h, (0, 0), (w, h), &self.photo, (0, 0));
                let at = (wave(1.3, 0.0, w / 5), wave(1.7, 1.0, h / 5));
                Self::blit(img, w, h, at, (w * 3 / 5, h * 3 / 5), &self.page, (0, 0));
            }
            // Vitesse d'une molette : 1500 points par seconde. Tout le contenu y passe, dans un sens puis dans l'autre.
            "reprise" => {
                let run = t.floor() * 0.4 + (t.fract()).min(0.4);
                let at = (run * 1500.0) as usize % (h * 6);
                Self::blit(img, w, h, (0, 0), (w, h), &self.page, (0, at.min(h * 6 - at)));
            }
            "bascule" => Self::blit(img, w, h, (0, 0), (w, h), &self.page, (0, (t / 0.8) as usize * 977 % (h * 3))),
            _ => Self::blit(img, w, h, (0, 0), (w, h), &self.photo, (wave(0.8, 0.0, 300), wave(1.1, 1.6, 100))),
        }
        for p in img.chunks_exact_mut(4) {
            p[3] = 255;
        }
        let ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis());
        for bit in 0..24 {
            let v = if ms >> bit & 1 == 1 { 255 } else { 0 };
            for (at, top) in [(0, 0), LOW].into_iter().filter(|(x, y)| w >= x + 24 * 16 && h >= y + 16) {
                for y in top..top + 16 {
                    for x in 0..16 {
                        img[(y * w + at + bit * 16 + x) * 4..][..3].fill(v);
                    }
                }
            }
        }
    }
}

fn main() -> anyhow::Result<()> {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let n = |i: usize| a[i].parse::<usize>();
    let (w, h, fps, secs) = (n(0)?, n(1)?, n(2)?, n(3)?);
    let mode = a.get(4).cloned().unwrap_or_default();
    let scene = Scene::new(w, h);
    let mut img = vec![0u8; w * h * 4];
    let mut show = window(w, h)?;
    let start = Instant::now();
    for i in 0..fps * secs {
        let t = i as f32 / fps as f32;
        let still = match &mode[..] {
            "reprise" => t.fract() > 0.4,
            "bascule" => i > 0 && (t / 0.8) as usize == ((i - 1) as f32 / fps as f32 / 0.8) as usize,
            _ => false,
        };
        if !still {
            scene.draw(&mode, t, &mut img);
            show(&img)?;
        }
        let next = start + Duration::from_secs_f64((i + 1) as f64 / fps as f64);
        std::thread::sleep(next.saturating_duration_since(Instant::now()));
    }
    Ok(())
}

type Show = Box<dyn FnMut(&[u8]) -> anyhow::Result<()>>;

#[cfg(target_os = "linux")]
fn window(w: usize, h: usize) -> anyhow::Result<Show> {
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::*;
    let (c, n) = x11rb::connect(None)?;
    let s = &c.setup().roots[n];
    let (depth, win, gc, back) = (s.root_depth, c.generate_id()?, c.generate_id()?, c.generate_id()?);
    let aux = CreateWindowAux::new().override_redirect(1);
    c.create_window(depth, win, s.root, 0, 0, w as u16, h as u16, 0, WindowClass::INPUT_OUTPUT, 0, &aux)?;
    c.create_gc(gc, win, &CreateGCAux::new())?;
    c.create_pixmap(depth, back, win, w as u16, h as u16)?;
    c.map_window(win)?;
    Ok(Box::new(move |img| {
        // Dessinée à part puis montrée d'un coup, comme le font les vraies applications : par bandes, la capture verrait
        // deux moments du défilement dans la même image.
        for (k, band) in img.chunks(w * 4 * 64).enumerate() {
            let rows = band.len() / (w * 4);
            c.put_image(ImageFormat::Z_PIXMAP, back, gc, w as u16, rows as u16, 0, (k * 64) as i16, 0, depth, band)?;
        }
        c.copy_area(back, win, gc, 0, 0, 0, 0, w as u16, h as u16)?;
        c.get_input_focus()?.reply()?;
        Ok(())
    }))
}

#[cfg(windows)]
fn window(w: usize, h: usize) -> anyhow::Result<Show> {
    use windows::core::w;
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::Graphics::Gdi::*;
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::*;
    unsafe extern "system" fn proc(win: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
        // SAFETY: transmission des paramètres reçus.
        unsafe { DefWindowProcW(win, m, w, l) }
    }
    // SAFETY: fenêtre créée et utilisée sur ce seul thread ; les structures vivent pendant les appels.
    let (win, dc) = unsafe {
        let module = GetModuleHandleW(None)?.into();
        let class = WNDCLASSW { lpfnWndProc: Some(proc), hInstance: module, lpszClassName: w!("VifdeskMire"), ..Default::default() };
        RegisterClassW(&class);
        let style = WS_POPUP | WS_VISIBLE;
        let ex = WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW;
        let win = CreateWindowExW(ex, w!("VifdeskMire"), w!("Mire"), style, 0, 0, w as i32, h as i32, None, None, Some(module), None)?;
        (win, GetDC(Some(win)))
    };
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w as i32,
            biHeight: -(h as i32),
            biPlanes: 1,
            biBitCount: 32,
            ..Default::default()
        },
        ..Default::default()
    };
    Ok(Box::new(move |img| {
        // SAFETY: `img` contient `w * h` pixels, comme l'annonce `info`.
        unsafe {
            let mut m = MSG::default();
            while PeekMessageW(&mut m, Some(win), 0, 0, PM_REMOVE).as_bool() {
                DispatchMessageW(&m);
            }
            SetDIBitsToDevice(dc, 0, 0, w as u32, h as u32, 0, 0, 0, h as u32, img.as_ptr().cast(), &info, DIB_RGB_COLORS);
            let _ = GdiFlush();
        }
        Ok(())
    }))
}
