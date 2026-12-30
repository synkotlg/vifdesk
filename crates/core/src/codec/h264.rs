//! Zone vidéo : H.264 (OpenH264) et conversions de couleurs, BT.601 pleine échelle.

use super::hardware::{stands_alone, Hardware, LATE};
use super::Rect;
use anyhow::{ensure, Result};
use openh264::decoder::Decoder;
use openh264::encoder::{
    BitRate, Complexity, Encoder, EncoderConfig, FrameRate, IntraFramePeriod, RateControlMode, UsageType,
};
use openh264::formats::YUVSource;
use openh264::OpenH264API;
use openh264_sys2::{SBitrateInfo, ENCODER_OPTION, ENCODER_OPTION_BITRATE, ENCODER_OPTION_MAX_BITRATE, ENCODER_OPTION_TRACE_LEVEL, SPATIAL_LAYER_0, SPATIAL_LAYER_ALL};
use rayon::prelude::*;
use std::time::Duration;

#[derive(Default)]
pub(super) struct I420 {
    w: usize,
    h: usize,
    y: Vec<u8>,
    u: Vec<u8>,
    v: Vec<u8>,
}

impl YUVSource for I420 {
    fn dimensions(&self) -> (usize, usize) {
        (self.w, self.h)
    }
    fn strides(&self) -> (usize, usize, usize) {
        (self.w, self.w / 2, self.w / 2)
    }
    fn y(&self) -> &[u8] {
        &self.y
    }
    fn u(&self) -> &[u8] {
        &self.u
    }
    fn v(&self) -> &[u8] {
        &self.v
    }
}

/// OpenH264 n'exploite qu'un coeur par flux. La zone est donc coupée en bandes horizontales
/// indépendantes, traitées en parallèle à l'encodage comme au décodage.
pub const MAX_BANDS: usize = 4;
/// Sous cette surface par bande, le découpage coûte plus en compression qu'il ne rapporte en temps.
const BAND_PIXELS: usize = 200_000;

enum Engine {
    Soft(Box<Encoder>),
    /// Encodeur, et place de l'image NV12 qu'on lui confie.
    Hard(Box<dyn Hardware>, Vec<u8>),
}

struct Band {
    rect: Rect,
    enc: Engine,
    yuv: I420,
    /// Image réduite de moitié, en mode demi-définition.
    small: Vec<u8>,
    bps: u32,
}

/// Dimensions du flux d'une zone, toujours paires. En demi-définition, le bord est complété si besoin.
fn coded(r: Rect, half: bool) -> (usize, usize) {
    if half {
        (r.w.div_ceil(4) * 2, r.h.div_ceil(4) * 2)
    } else {
        (r.w, r.h)
    }
}

/// Zone d'une bande et son flux H.264.
pub type BandData = (Rect, Vec<u8>);

pub struct VideoEncoder {
    pub rect: Rect,
    pub kbps: u32,
    /// Demi-définition : quatre fois moins de pixels à coder, à transmettre et à décoder.
    pub half: bool,
    bands: Vec<Band>,
    fresh: bool,
}

impl VideoEncoder {
    /// Les dimensions de `rect` doivent être paires.
    pub fn new(rect: Rect, kbps: u32, half: bool) -> Result<Self> {
        Self::with(rect, kbps, half, |_, _, bps| Ok(Engine::Soft(Box::new(software(bps)?))))
    }

    /// Un encodeur de la carte graphique par bande : le client, lui, décode toujours les bandes en parallèle.
    pub(super) fn hard(rect: Rect, kbps: u32, half: bool, open: &dyn Fn(usize, usize, u32) -> Result<Box<dyn Hardware>>) -> Result<Self> {
        Self::with(rect, kbps, half, |w, h, bps| Ok(Engine::Hard(open(w, h, bps)?, Vec::new())))
    }

    fn with(rect: Rect, kbps: u32, half: bool, engine: impl Fn(usize, usize, u32) -> Result<Engine>) -> Result<Self> {
        let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
        let (w, h) = coded(rect, half);
        let n = (w * h / if half { BAND_PIXELS / 2 } else { BAND_PIXELS }).clamp(1, MAX_BANDS.min(cores));
        // Hauteurs multiples de 16 dans le flux, la taille des macroblocs.
        let step = (rect.h / n).next_multiple_of(if half { 32 } else { 16 });
        let bands = (0..n)
            .map(|i| Rect::new(rect.x, rect.y + (i * step).min(rect.h), rect.w, step.min(rect.h.saturating_sub(i * step))))
            .filter(|r| !r.is_empty())
            .map(|r| {
                let (w, h) = coded(r, half);
                Ok(Band::new(r, share(kbps, r, rect), half, engine(w, h, share(kbps, r, rect))?))
            })
            .collect::<Result<_>>()?;
        Ok(Self { rect, kbps, half, bands, fresh: true })
    }

    /// Nom de l'encodeur de la carte graphique, vide si c'est le processeur.
    pub(super) fn name(&self) -> &str {
        match &self.bands[0].enc {
            Engine::Hard(h, _) => h.name(),
            Engine::Soft(_) => "",
        }
    }

    pub fn is_hard(&self) -> bool {
        matches!(self.bands[0].enc, Engine::Hard(..))
    }

    /// Dimensions des flux.
    pub(super) fn sizes(&self) -> Vec<(usize, usize)> {
        self.bands.iter().map(|b| (b.yuv.w, b.yuv.h)).collect()
    }

    pub(super) fn coded_area(&self) -> usize {
        self.sizes().iter().map(|(w, h)| w * h).sum()
    }

    /// La prochaine image commencera un nouveau flux.
    pub(super) fn restart(&mut self) {
        self.fresh = true;
    }

    /// Encode des images NV12 toutes prêtes, une par bande, par la carte graphique.
    pub(super) fn encode_ready(&mut self, images: &[Vec<u8>], key: bool, wait: Duration) -> Result<Vec<Vec<u8>>> {
        for (b, img) in self.bands.iter_mut().zip(images) {
            if let Engine::Hard(h, _) = &mut b.enc {
                h.submit(img, key)?;
            }
        }
        self.bands.iter_mut().map(|b| b.collect(key, wait)).collect()
    }

    /// Change le débit visé sans recommencer le flux : une image complète coûterait cher à une liaison lente.
    pub fn set_kbps(&mut self, kbps: u32) {
        for b in &mut self.bands {
            b.set_bps(share(kbps, b.rect, self.rect));
        }
        self.kbps = kbps;
    }

    /// Renvoie `(première image du flux, données de chaque bande)`. Les données peuvent être vides.
    pub fn encode(&mut self, img: &[u8], stride: usize) -> Result<(bool, Vec<BandData>)> {
        let (half, key) = (self.half, self.fresh);
        let mut out: Vec<BandData> = self
            .bands
            .par_iter_mut()
            .map(|b| {
                if half {
                    let (w, h) = (b.yuv.w, b.yuv.h);
                    halve(img, stride, b.rect, w, h, &mut b.small);
                    to_i420(&b.small, w * 4, Rect::new(0, 0, w, h), &mut b.yuv);
                } else {
                    to_i420(img, stride, b.rect, &mut b.yuv);
                }
                match &mut b.enc {
                    Engine::Soft(e) => Ok((b.rect, e.encode(&b.yuv)?.to_vec())),
                    Engine::Hard(h, nv12) => {
                        b.yuv.to_nv12(nv12);
                        h.submit(nv12, key)?;
                        Ok((b.rect, Vec::new()))
                    }
                }
            })
            .collect::<Result<_>>()?;
        for (b, (_, data)) in self.bands.iter_mut().zip(&mut out).filter(|(b, _)| matches!(b.enc, Engine::Hard(..))) {
            *data = b.collect(key, LATE)?;
        }
        Ok((std::mem::take(&mut self.fresh), out))
    }
}

/// Part du débit d'une bande, en bits par seconde.
fn share(kbps: u32, band: Rect, all: Rect) -> u32 {
    (kbps as usize * band.area() / all.area()).max(100) as u32 * 1000
}

/// Encodeur du processeur.
pub(super) fn software(bps: u32) -> Result<Encoder> {
    let cfg = EncoderConfig::new()
        .usage_type(UsageType::CameraVideoRealTime)
        .rate_control_mode(RateControlMode::Bitrate)
        .bitrate(BitRate::from_bps(bps))
        .max_frame_rate(FrameRate::from_hz(60.0))
        .complexity(Complexity::Low)
        // Sauter des images tiendrait mieux le débit, mais figerait des bandes entières : la fluidité passe avant.
        .skip_frames(false)
        .scene_change_detect(false)
        .adaptive_quantization(false)
        .background_detection(false)
        .intra_frame_period(IntraFramePeriod::from_num_frames(0))
        .num_threads(1);
    let mut enc = Encoder::with_api_config(OpenH264API::from_source(), cfg)?;
    // OpenH264 écrit sinon un avertissement à chaque flux.
    set(&mut enc, ENCODER_OPTION_TRACE_LEVEL, &mut 0i32);
    Ok(enc)
}

fn set<T>(enc: &mut Encoder, option: ENCODER_OPTION, value: &mut T) {
    // SAFETY: chaque appel de ce fichier passe le type attendu par l'option ; OpenH264 le copie aussitôt.
    let r = unsafe { enc.raw_api().set_option(option, std::ptr::from_mut(value).cast()) };
    if r != 0 {
        log::warn!("réglage H.264 {option} refusé : {r}");
    }
}

impl I420 {
    #[cfg(test)]
    pub(super) fn from_nv12(w: usize, h: usize, nv12: &[u8]) -> Self {
        let (y, uv) = nv12.split_at(w * h);
        let part = |n| uv.iter().skip(n).step_by(2).copied().collect();
        Self { w, h, y: y.to_vec(), u: part(0), v: part(1) }
    }

    fn new(w: usize, h: usize) -> Self {
        Self { w, h, y: vec![0; w * h], u: vec![0; w * h / 4], v: vec![0; w * h / 4] }
    }

    /// Luminance, puis couleurs entrelacées : le format des cartes graphiques.
    fn to_nv12(&self, out: &mut Vec<u8>) {
        out.clear();
        out.extend_from_slice(&self.y);
        out.resize(self.w * self.h * 3 / 2, 0);
        for ((o, u), v) in out[self.y.len()..].as_chunks_mut::<2>().0.iter_mut().zip(&self.u).zip(&self.v) {
            *o = [*u, *v];
        }
    }
}

impl Band {
    fn new(rect: Rect, bps: u32, half: bool, enc: Engine) -> Self {
        let (w, h) = coded(rect, half);
        Self { rect, enc, yuv: I420::new(w, h), small: Vec::new(), bps }
    }

    /// Flux de l'image confiée à la carte graphique.
    fn collect(&mut self, key: bool, wait: Duration) -> Result<Vec<u8>> {
        let Engine::Hard(h, _) = &mut self.enc else { return Ok(Vec::new()) };
        let data = h.collect(wait)?;
        ensure!(!key || stands_alone(&data), "image complète refusée");
        Ok(data)
    }

    fn set_bps(&mut self, bps: u32) {
        let old = std::mem::replace(&mut self.bps, bps);
        let enc = match &mut self.enc {
            Engine::Soft(e) => e,
            Engine::Hard(h, _) => return h.set_bps(bps),
        };
        // Le plafond d'abord quand le débit monte, en dernier quand il baisse : il doit toujours rester au-dessus.
        let mut order = [ENCODER_OPTION_MAX_BITRATE, ENCODER_OPTION_BITRATE];
        if old > bps {
            order.reverse();
        }
        for option in order {
            for layer in [SPATIAL_LAYER_ALL, SPATIAL_LAYER_0] {
                set(enc, option, &mut SBitrateInfo { iLayer: layer, iBitrate: bps as i32 });
            }
        }
    }
}

/// Une bande à décoder : flux, données, et lignes de l'image qui lui reviennent.
pub struct Job<'a> {
    pub dec: &'a mut VideoDecoder,
    pub data: &'a [u8],
    pub rect: Rect,
    pub half: bool,
    pub rows: &'a mut [u8],
}

pub struct VideoDecoder {
    dec: Decoder,
}

impl VideoDecoder {
    pub fn new() -> Result<Self> {
        Ok(Self { dec: Decoder::new()? })
    }

    /// Décode une image et rend l'écart moyen de luminance avec sa source NV12.
    pub(super) fn compare(&mut self, data: &[u8], nv12: &[u8], (w, h): (usize, usize)) -> Result<f32> {
        let Some(yuv) = self.dec.decode(data)? else { anyhow::bail!("rien à montrer") };
        ensure!(yuv.dimensions() == (w, h), "dimensions {:?} au lieu de {w}x{h}", yuv.dimensions());
        let rows = yuv.y().chunks(yuv.strides().0).zip(nv12[..w * h].chunks_exact(w));
        let gap: u64 = rows.flat_map(|(a, b)| a.iter().zip(b)).map(|(a, b)| a.abs_diff(*b) as u64).sum();
        Ok(gap as f32 / (w * h) as f32)
    }
}

pub fn decode_all(jobs: Vec<Job>, stride: usize) -> Result<()> {
    jobs.into_par_iter().try_for_each(|j| {
        let r = j.rect;
        let Some(yuv) = j.dec.dec.decode(j.data)? else { return Ok(()) };
        ensure!(yuv.dimensions() == coded(r, j.half), "dimensions vidéo inattendues");
        let (sy, su, sv) = yuv.strides();
        let (y, u, v) = (yuv.y(), yuv.u(), yuv.v());
        if j.half {
            grow((y, sy), (u, su), (v, sv), r, j.rows, stride);
            return Ok(());
        }
        let (mut us, mut vs) = (vec![0; r.w], vec![0; r.w]);
        for (i, rows) in j.rows.chunks_mut(stride * 2).enumerate() {
            double(&u[i * su..][..r.w / 2], &mut us);
            double(&v[i * sv..][..r.w / 2], &mut vs);
            for (k, row) in rows.chunks_exact_mut(stride).enumerate() {
                paint(&y[(i * 2 + k) * sy..][..r.w], &us, &vs, &mut row[r.x * 4..][..r.w * 4]);
            }
        }
        Ok(())
    })
}

/// Compile une boucle sur les pixels en deux versions : celle du processeur minimal, et celle d'AVX2, prise quand il existe.
macro_rules! two_speeds {
    ($(#[$doc:meta])* fn $name:ident($($arg:ident: $t:ty),*) $body:block) => {
        $(#[$doc])*
        fn $name($($arg: $t),*) {
            #[inline(always)]
            fn plain($($arg: $t),*) $body
            #[cfg(target_arch = "x86_64")]
            {
                #[target_feature(enable = "avx2")]
                fn wide($($arg: $t),*) {
                    plain($($arg),*)
                }
                if is_x86_feature_detected!("avx2") {
                    // Sans danger : le processeur vient de dire qu'il connaît AVX2.
                    return unsafe { wide($($arg),*) };
                }
            }
            plain($($arg),*)
        }
    };
}

/// Un point (bleu et vert, rouge et opacité). Écrit pour tenir sur 16 bits : 454 = 256 + 198, 359 = 256 + 103, 183 = 256 - 73.
#[inline(always)]
fn pixel(y: u8, u: u8, v: u8) -> (u16, u16) {
    let (y, u, v) = (y as i16, u as i16 - 128, v as i16 - 128);
    let b = (y + u + ((198 * u) >> 8)).clamp(0, 255) as u16;
    let g = (y - v - ((88 * u - 73 * v) >> 8)).clamp(0, 255) as u16;
    let r = (y + v + ((103 * v) >> 8)).clamp(0, 255) as u16;
    (b | g << 8, r | 0xFF00)
}

two_speeds! {
    /// Une ligne de l'écran, depuis sa luminance et ses couleurs, une valeur par point.
    fn paint(y: &[u8], u: &[u8], v: &[u8], out: &mut [u8]) {
        const N: usize = 16;
        let whole = |(a, b): (u16, u16)| (a as u32 | (b as u32) << 16).to_le_bytes();
        let ((ys, y), (us, u), (vs, v)) = (y.as_chunks::<N>(), u.as_chunks::<N>(), v.as_chunks::<N>());
        let (blocks, rest) = out.as_chunks_mut::<{ N * 4 }>();
        for (((d, y), u), v) in blocks.iter_mut().zip(ys).zip(us).zip(vs) {
            // Calculer le bloc avant de l'écrire : le compilateur ne traite plusieurs points à la fois qu'ainsi.
            let (mut lo, mut hi) = ([0; N], [0; N]);
            for i in 0..N {
                (lo[i], hi[i]) = pixel(y[i], u[i], v[i]);
            }
            for (i, d) in d.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                *d = whole((lo[i], hi[i]));
            }
        }
        for (((d, y), u), v) in rest.as_chunks_mut::<4>().0.iter_mut().zip(y).zip(u).zip(v) {
            *d = whole(pixel(*y, *u, *v));
        }
    }
}

/// Répète chaque valeur deux fois.
fn double(src: &[u8], out: &mut [u8]) {
    for (o, s) in out.as_chunks_mut::<2>().0.iter_mut().zip(src) {
        // En un seul nombre : octet par octet, le compilateur ne traite pas plusieurs valeurs à la fois.
        *o = (*s as u16 * 0x0101).to_ne_bytes();
    }
}

/// Moyenne arrondie de deux lignes d'octets.
fn blend(a: &[u8], b: &[u8], out: &mut [u8]) {
    for ((o, a), b) in out.iter_mut().zip(a).zip(b) {
        *o = ((*a as u16 + *b as u16 + 1) >> 1) as u8;
    }
}

/// Double une ligne en largeur : un point sur deux est la moyenne de ses voisins.
fn widen(src: &[u8], out: &mut [u8]) {
    let n = src.len();
    for (o, w) in out.as_chunks_mut::<2>().0.iter_mut().zip(src.windows(2)) {
        *o = [w[0], ((w[0] as u16 + w[1] as u16 + 1) >> 1) as u8];
    }
    out[2 * n - 2..2 * n].fill(src[n - 1]);
}

type Plane<'a> = (&'a [u8], usize);

/// Remet une bande en demi-définition à la taille de l'écran, en lissant luminance et couleurs.
fn grow(y: Plane, u: Plane, v: Plane, r: Rect, rows: &mut [u8], stride: usize) {
    let (w, h) = coded(r, true);
    let line = |p: Plane<'_>, i: usize, n: usize, out: &mut [u8]| widen(&p.0[i * p.1..][..n], out);
    let (mut y0, mut y1, mut mid) = (vec![0; w * 2], vec![0; w * 2], vec![0; w * 2]);
    let (mut c, mut us, mut vs) = (vec![0; w], vec![0; w * 2], vec![0; w * 2]);
    line(y, 0, w, &mut y1);
    for (i, pair) in rows.chunks_mut(stride * 2).enumerate() {
        std::mem::swap(&mut y0, &mut y1);
        line(y, (i + 1).min(h - 1), w, &mut y1);
        blend(&y0, &y1, &mut mid);
        if i % 2 == 0 {
            line(u, i / 2, w / 2, &mut c);
            widen(&c, &mut us);
            line(v, i / 2, w / 2, &mut c);
            widen(&c, &mut vs);
        }
        for (row, y) in pair.chunks_exact_mut(stride).zip([&y0, &mid]) {
            paint(&y[..r.w], &us[..r.w], &vs[..r.w], &mut row[r.x * 4..][..r.w * 4]);
        }
    }
}

/// Réduit une zone de moitié, par moyenne de quatre pixels. Au-delà du bord, le dernier pixel est répété.
fn halve(img: &[u8], stride: usize, r: Rect, w: usize, h: usize, out: &mut Vec<u8>) {
    out.resize(w * h * 4, 0);
    for (i, dst) in out.chunks_exact_mut(w * 4).enumerate() {
        let row = |y: usize| &img[(r.y + y.min(r.h - 1)) * stride + r.x * 4..][..r.w * 4];
        let (a, b) = (row(i * 2), row(i * 2 + 1));
        let whole = r.w / 2;
        for ((d, a), b) in dst.as_chunks_mut::<4>().0.iter_mut().zip(a.as_chunks::<8>().0).zip(b.as_chunks::<8>().0) {
            let (a, b) = (u64::from_le_bytes(*a), u64::from_le_bytes(*b));
            // Deux octets sur quatre à la fois, avec la place pour la retenue.
            const M: u64 = 0x00FF_00FF_00FF_00FF;
            let (lo, hi) = ((a & M) + (b & M), (a >> 8 & M) + (b >> 8 & M));
            let sum = |v: u64| ((v as u32).wrapping_add((v >> 32) as u32).wrapping_add(0x0002_0002) >> 2) & 0x00FF_00FF;
            *d = (sum(lo) | sum(hi) << 8).to_le_bytes();
        }
        for x in whole..w {
            dst.copy_within((x - 1) * 4..x * 4, x * 4);
        }
    }
}

/// Luminance d'une ligne de pixels.
pub fn luma(src: &[u8], dst: &mut [u8]) {
    for (d, p) in dst.iter_mut().zip(src.as_chunks::<4>().0) {
        let p = u32::from_le_bytes(*p);
        *d = ((29 * (p & 0xFF) + 150 * (p >> 8 & 0xFF) + 77 * (p >> 16 & 0xFF)) >> 8) as u8;
    }
}

fn to_i420(img: &[u8], stride: usize, r: Rect, out: &mut I420) {
    let w = r.w;
    for (i, ((y, u), v)) in
        out.y.chunks_exact_mut(w * 2).zip(out.u.chunks_exact_mut(w / 2)).zip(out.v.chunks_exact_mut(w / 2)).enumerate()
    {
        let top = r.y + i * 2;
        let a = &img[top * stride + r.x * 4..][..w * 4];
        let b = &img[(top + 1) * stride + r.x * 4..][..w * 4];
        let (y0, y1) = y.split_at_mut(w);
        luma(a, y0);
        luma(b, y1);
        chroma(a, b, u, v);
    }
}

two_speeds! {
    /// Couleurs de deux lignes de pixels : une valeur pour quatre points.
    fn chroma(a: &[u8], b: &[u8], u: &mut [u8], v: &mut [u8]) {
        for (((u, v), a), b) in u.iter_mut().zip(v).zip(a.as_chunks::<8>().0).zip(b.as_chunks::<8>().0) {
            // Deux octets sur quatre à la fois : bleu et rouge, puis vert.
            const M: u64 = 0x00FF_00FF_00FF_00FF;
            let (a, b) = (u64::from_le_bytes(*a), u64::from_le_bytes(*b));
            let sum = |v: u64| (v as u32).wrapping_add((v >> 32) as u32);
            let (br, g) = (sum((a & M) + (b & M)), sum((a >> 8 & M) + (b >> 8 & M)));
            let (bl, re, gr) = ((br & 0xFFFF) as i32, (br >> 16) as i32, (g & 0xFFFF) as i32);
            *u = (((128 * bl - 85 * gr - 43 * re) >> 10) + 128) as u8;
            *v = (((128 * re - 107 * gr - 21 * bl) >> 10) + 128) as u8;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Les formules sur 16 bits et la version AVX2 rendent exactement les formules d'origine, pour toute largeur.
    #[test]
    fn couleurs_au_point_pres() {
        let all: Vec<[u8; 3]> = (0..1 << 18).map(|i: u32| [(i % 64 * 255 / 63) as u8, (i / 64 % 64 * 255 / 63) as u8, (i / 4096 * 255 / 63) as u8]).collect();
        let plane = |c: usize| all.iter().map(|p| p[c]).collect::<Vec<u8>>();
        let (y, u, v) = (plane(0), plane(1), plane(2));
        for n in [all.len(), 50, 18, 2] {
            let mut out = vec![0; n * 4];
            paint(&y[..n], &u[..n], &v[..n], &mut out);
            for (p, out) in all.iter().zip(out.chunks_exact(4)) {
                let (y, u, v) = (p[0] as i32, p[1] as i32 - 128, p[2] as i32 - 128);
                let want = [y + ((454 * u) >> 8), y - ((88 * u + 183 * v) >> 8), y + ((359 * v) >> 8), 255];
                assert_eq!(out, want.map(|c| c.clamp(0, 255) as u8), "{p:?}");
            }
        }
        let img: Vec<u8> = (0..2 * 98 * 4).map(|i: usize| (i * i % 253) as u8).collect();
        let (a, b) = img.split_at(98 * 4);
        let (mut us, mut vs) = ([0; 49], [0; 49]);
        chroma(a, b, &mut us, &mut vs);
        for i in 0..49 {
            let s = |c: usize| [a, b].iter().map(|l| l[i * 8 + c] as i32 + l[i * 8 + c + 4] as i32).sum::<i32>();
            let want = [128 * s(0) - 85 * s(1) - 43 * s(2), 128 * s(2) - 107 * s(1) - 21 * s(0)].map(|c| ((c >> 10) + 128) as u8);
            assert_eq!([us[i], vs[i]], want);
        }
    }

    #[test]
    fn demi_definition_a_toutes_les_tailles() {
        for (w, h) in [(64, 64), (66, 70), (130, 98), (254, 258)] {
            let r = Rect::new(4, 2, w, h);
            let stride = (w + 10) * 4;
            // Dégradé doux : l'aller-retour doit le rendre presque identique, bords compris.
            let mut img = vec![255u8; stride * (h + 4)];
            for (i, p) in img.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                let (x, y) = (i % (w + 10), i / (w + 10));
                p[..3].copy_from_slice(&[(x / 2) as u8, (y / 2) as u8, 128]);
            }
            let mut enc = VideoEncoder::new(r, 4000, true).unwrap();
            let (fresh, bands) = enc.encode(&img, stride).unwrap();
            assert!(fresh && bands.len() == 1);
            let mut out = vec![0u8; img.len()];
            let mut run = |half| {
                let mut dec = VideoDecoder::new().unwrap();
                let rows = &mut out[r.y * stride..r.bottom() * stride];
                decode_all(vec![Job { dec: &mut dec, data: &bands[0].1, rect: r, half, rows }], stride)
            };
            assert!(run(false).is_err(), "taille non vérifiée");
            run(true).unwrap();
            for y in 0..h + 4 {
                for x in 0..w + 10 {
                    let p = y * stride + x * 4;
                    let inside = (r.x..r.right()).contains(&x) && (r.y..r.bottom()).contains(&y);
                    if inside {
                        let gap = (0..3).map(|c| img[p + c].abs_diff(out[p + c])).max().unwrap();
                        assert!(gap < 14, "{w}x{h} en {x},{y} : écart {gap}");
                    } else {
                        assert_eq!(out[p..p + 4], [0; 4], "débordement en {x},{y}");
                    }
                }
            }
        }
    }
}
