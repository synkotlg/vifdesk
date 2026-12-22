//! Fenêtre animée pour les mesures : contenu photographique en mouvement (X11 seulement).
//!   mire LARGEUR HAUTEUR IMAGES_PAR_SECONDE SECONDES

#[cfg(target_os = "linux")]
fn main() -> anyhow::Result<()> {
    use std::time::{Duration, Instant};
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::*;
    let a: Vec<u64> = std::env::args().skip(1).map(|a| a.parse()).collect::<Result<_, _>>()?;
    let (w, h, fps, secs) = (a[0] as usize, a[1] as usize, a[2], a[3]);
    let (c, n) = x11rb::connect(None)?;
    let s = &c.setup().roots[n];
    let (win, gc) = (c.generate_id()?, c.generate_id()?);
    let aux = CreateWindowAux::new().override_redirect(1);
    c.create_window(s.root_depth, win, s.root, 200, 150, w as u16, h as u16, 0, WindowClass::INPUT_OUTPUT, 0, &aux)?;
    c.create_gc(gc, win, &CreateGCAux::new())?;
    c.map_window(win)?;
    // Grande image texturée, parcourue par un travelling.
    let (bw, bh) = (w + 600, h + 200);
    let mut big = vec![0u8; bw * bh * 4];
    let mut r = 1u32;
    for y in 0..bh {
        for x in 0..bw {
            r = r.wrapping_mul(1664525).wrapping_add(1013904223);
            let (fx, fy, g) = (x as f32 / 41.0, y as f32 / 33.0, (r >> 28) as f32);
            let p = (y * bw + x) * 4;
            big[p] = (128.0 + 80.0 * (fx + fy).sin() + g) as u8;
            big[p + 1] = (128.0 + 80.0 * (fx * 0.6 - fy).cos() + g) as u8;
            big[p + 2] = (128.0 + 80.0 * (fy * 1.4 + fx * 0.2).sin() + g) as u8;
        }
    }
    let start = Instant::now();
    let mut img = vec![0u8; w * h * 4];
    for i in 0..fps * secs {
        let t = i as f32 / fps as f32;
        let (ox, oy) = ((300.0 + 290.0 * (t * 0.8).sin()) as usize, (100.0 + 95.0 * (t * 1.1).cos()) as usize);
        for y in 0..h {
            img[y * w * 4..][..w * 4].copy_from_slice(&big[((y + oy) * bw + ox) * 4..][..w * 4]);
        }
        for (k, band) in img.chunks(w * 4 * 64).enumerate() {
            let rows = band.len() / (w * 4);
            c.put_image(ImageFormat::Z_PIXMAP, win, gc, w as u16, rows as u16, 0, (k * 64) as i16, 0, s.root_depth, band)?;
        }
        c.get_input_focus()?.reply()?;
        std::thread::sleep((start + Duration::from_secs_f64((i + 1) as f64 / fps as f64)).saturating_duration_since(Instant::now()));
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn main() {}
