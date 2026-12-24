//! Mesure le codec seul, sans réseau ni écran : temps et taille par image en 1920x1080.

use std::time::Instant;
use vifdesk_core::codec::{Decoder, EncodeParams, Encoder, FrameRef, Half, Rect};

const W: usize = 1920;
const H: usize = 1080;

/// Image de type éditeur de texte, décalée verticalement de `off` lignes.
fn text(px: &mut [u8], off: usize) {
    for y in 0..H {
        let v = y + off;
        let (line, sub) = (v / 18, v % 18);
        for x in 0..W {
            let ch = (line * 131 + x / 9 * 7919) % 97;
            let ink = x > 60 && x < 1400 && sub > 3 && sub < 15 && x % 9 < 7 && (ch * (sub / 2 + 1) + x % 9 * ch) % 5 < 2;
            let c = if ink { 40 + (ch % 6) as u8 * 20 } else if x < 60 { 230 } else { 250 };
            px[(y * W + x) * 4..][..4].copy_from_slice(&[c, c, c, 255]);
        }
    }
}

fn photo(big: &[u8], px: &mut [u8], ox: usize, oy: usize, r: Rect) {
    for y in 0..r.h {
        px[((r.y + y) * W + r.x) * 4..][..r.w * 4].copy_from_slice(&big[((y + oy) * 2600 + ox) * 4..][..r.w * 4]);
    }
}

fn main() {
    let mut big = vec![0u8; 2600 * 1400 * 4];
    let mut r = 1u32;
    for (i, p) in big.chunks_exact_mut(4).enumerate() {
        r = r.wrapping_mul(1664525).wrapping_add(1013904223);
        let (fx, fy, g) = ((i % 2600) as f32 / 41.0, (i / 2600) as f32 / 33.0, (r >> 28) as f32);
        p[0] = (128.0 + 80.0 * (fx + fy).sin() + g) as u8;
        p[1] = (128.0 + 80.0 * (fx * 0.6 - fy).cos() + g) as u8;
        p[2] = (128.0 + 80.0 * (fy * 1.4 + fx * 0.2).sin() + g) as u8;
    }
    let full = Rect::new(0, 0, W, H);
    type Step = Box<dyn Fn(&mut [u8], usize)>;
    let b = std::rc::Rc::new(big);
    let video = |r: Rect| -> Step {
        let b = b.clone();
        Box::new(move |px, i| photo(&b, px, (i * 5) % 600, (i * 3) % 300, r))
    };
    let cases: Vec<(&str, Step, bool)> = vec![
        ("écran immobile", Box::new(|_, _| {}), true),
        ("un caractère tapé", Box::new(|px, i| px[(500 * W + 700 + (i % 60) * 9) * 4..][..28].fill(20)), true),
        ("défilement de page", Box::new(|px, i| text(px, i * 36)), true),
        ("changement de fenêtre", Box::new(|px, i| text(px, i * 5003)), true),
        ("vidéo 1280x720", video(Rect::new(100, 100, 1280, 720)), true),
        ("vidéo plein écran", video(full), true),
        ("photo plein écran (JPEG)", video(full), false),
    ];
    println!("{:<26} {:>9} {:>9} {:>10}", "scénario", "encodage", "décodage", "taille");
    for (name, step, allow_video) in cases {
        let mut px = vec![0u8; W * H * 4];
        text(&mut px, 0);
        let (mut enc, mut dec) = (Encoder::new().unwrap(), Decoder::new().unwrap());
        let p = EncodeParams { allow_video, video_kbps: 10_000, refine_budget: 0, ..Default::default() };
        let (mut te, mut td, mut bytes) = (Vec::new(), Vec::new(), 0);
        for i in 0..std::env::var("N").ok().and_then(|n| n.parse().ok()).unwrap_or(70) {
            step(&mut px, i);
            let f = FrameRef { data: &px, stride: W * 4, width: W, height: H, dirty: &[full] };
            let t = Instant::now();
            let pkt = enc.encode(Some(&f), &p, 1000 + i as u64 * 16).unwrap();
            let e = t.elapsed().as_secs_f64() * 1000.0;
            let t = Instant::now();
            if let Some(k) = &pkt {
                dec.decode(k).unwrap();
            }
            // Les premières images (démarrage, passage en mode vidéo) sont exclues.
            if i >= 20 {
                te.push(e);
                td.push(t.elapsed().as_secs_f64() * 1000.0);
                bytes += pkt.map_or(0, |k| k.len());
            }
        }
        let med = |v: &mut Vec<f64>| {
            v.sort_by(f64::total_cmp);
            v[v.len() / 2]
        };
        println!("{name:<26} {:>6.2} ms {:>6.2} ms {:>7.1} Ko", med(&mut te), med(&mut td), bytes as f64 / 50.0 / 1000.0);
    }

    // Une vidéo doit bouger partout à chaque image, même quand le débit manque : mieux vaut flou que figé.
    println!("\n{:<26} {:>9} {:>9} {:>9} {:>10}", "vidéo 60 images/s", "figé", "encodage", "débit", "écart");
    for (kbps, half) in [10_000, 5000, 2500, 1200, 600].into_iter().flat_map(|k| [(k, Half::Never), (k, Half::Always)]) {
        let (mut enc, mut dec) = (Encoder::new().unwrap(), Decoder::new().unwrap());
        let p = EncodeParams { video_kbps: kbps, half, refine_budget: 0, ..Default::default() };
        let mut px = vec![0u8; W * H * 4];
        let (mut still, mut seen, mut bytes, mut diff, mut te) = (0, 0, 0, 0u64, Vec::new());
        let mut last = vec![Vec::new(); 8];
        for i in 0..150 {
            photo(&b, &mut px, 300 + (290.0 * (i as f32 * 0.03).sin()) as usize, 150 + (140.0 * (i as f32 * 0.04).cos()) as usize, full);
            let f = FrameRef { data: &px, stride: W * 4, width: W, height: H, dirty: &[full] };
            let t = Instant::now();
            // Au bout de sa course, la photo peut ne pas bouger.
            let Some(k) = enc.encode(Some(&f), &p, 1000 + i as u64 * 16).unwrap() else { continue };
            let e = t.elapsed().as_secs_f64() * 1000.0;
            dec.decode(&k).unwrap();
            for (n, l) in last.iter_mut().enumerate() {
                let row = &dec.pixels()[(n * H / 8 + 60) * W * 4..][..W * 4];
                if i >= 30 {
                    seen += 1;
                    still += (row == &l[..]) as u32;
                    let src = &px[(n * H / 8 + 60) * W * 4..][..W * 4];
                    diff += row.iter().zip(src).enumerate().filter(|(n, _)| n % 4 != 3).map(|(_, (a, b))| a.abs_diff(*b) as u64).sum::<u64>();
                }
                *l = row.to_vec();
            }
            if i >= 30 {
                te.push(e);
                bytes += k.len();
            }
        }
        te.sort_by(f64::total_cmp);
        println!(
            "{:<26} {:>7.1} % {:>6.2} ms {:>4.1} Mb/s {:>10.2}",
            format!("{:.1} Mb/s, {}", kbps as f64 / 1000.0, if half == Half::Always { "moitié" } else { "entière" }),
            still as f64 * 100.0 / seen as f64,
            te[te.len() / 2],
            bytes as f64 * 8.0 * 60.0 / 120.0 / 1e6,
            diff as f64 / (seen as f64 * W as f64 * 3.0),
        );
    }
}
