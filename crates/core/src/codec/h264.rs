//! Zone vidéo : H.264 (OpenH264) et conversions de couleurs, BT.601 pleine échelle.

use super::Rect;
use anyhow::Result;
use openh264::decoder::Decoder;
use openh264::encoder::{
    BitRate, Complexity, Encoder, EncoderConfig, FrameRate, IntraFramePeriod, RateControlMode, UsageType,
};
use openh264::formats::YUVSource;
use openh264::OpenH264API;
use rayon::prelude::*;

#[derive(Default)]
struct I420 {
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

struct Band {
    rect: Rect,
    enc: Encoder,
    yuv: I420,
}

/// Zone d'une bande et son flux H.264.
pub type BandData = (Rect, Vec<u8>);

pub struct VideoEncoder {
    pub rect: Rect,
    pub kbps: u32,
    bands: Vec<Band>,
    fresh: bool,
}

impl VideoEncoder {
    /// Les dimensions de `rect` doivent être paires.
    pub fn new(rect: Rect, kbps: u32) -> Result<Self> {
        let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
        let n = (rect.area() / BAND_PIXELS).clamp(1, MAX_BANDS.min(cores));
        // Hauteurs multiples de 16, la taille des macroblocs.
        let step = (rect.h / n).next_multiple_of(16);
        let bands = (0..n)
            .map(|i| Rect::new(rect.x, rect.y + (i * step).min(rect.h), rect.w, step.min(rect.h.saturating_sub(i * step))))
            .filter(|r| !r.is_empty())
            .map(|r| Band::new(r, kbps as usize * r.area() / rect.area()))
            .collect::<Result<_>>()?;
        Ok(Self { rect, kbps, bands, fresh: true })
    }

    /// Renvoie `(première image du flux, données de chaque bande)`. Les données peuvent être vides.
    pub fn encode(&mut self, img: &[u8], stride: usize) -> Result<(bool, Vec<BandData>)> {
        let out = self
            .bands
            .par_iter_mut()
            .map(|b| {
                to_i420(img, stride, b.rect, &mut b.yuv);
                Ok((b.rect, b.enc.encode(&b.yuv)?.to_vec()))
            })
            .collect::<Result<_>>()?;
        Ok((std::mem::take(&mut self.fresh), out))
    }
}

impl Band {
    fn new(rect: Rect, kbps: usize) -> Result<Self> {
        let cfg = EncoderConfig::new()
            .usage_type(UsageType::CameraVideoRealTime)
            .rate_control_mode(RateControlMode::Bitrate)
            .bitrate(BitRate::from_bps(kbps.max(100) as u32 * 1000))
            .max_frame_rate(FrameRate::from_hz(60.0))
            .complexity(Complexity::Low)
            .skip_frames(false)
            .scene_change_detect(false)
            .adaptive_quantization(false)
            .background_detection(false)
            .intra_frame_period(IntraFramePeriod::from_num_frames(0))
            .num_threads(1);
        let enc = Encoder::with_api_config(OpenH264API::from_source(), cfg)?;
        let (w, h) = (rect.w, rect.h);
        let yuv = I420 { w, h, y: vec![0; w * h], u: vec![0; w * h / 4], v: vec![0; w * h / 4] };
        Ok(Self { rect, enc, yuv })
    }
}

/// Une bande à décoder : flux, données, et lignes de l'image qui lui reviennent.
pub struct Job<'a> {
    pub dec: &'a mut VideoDecoder,
    pub data: &'a [u8],
    pub rect: Rect,
    pub rows: &'a mut [u8],
}

pub struct VideoDecoder {
    dec: Decoder,
}

impl VideoDecoder {
    pub fn new() -> Result<Self> {
        Ok(Self { dec: Decoder::new()? })
    }
}

pub fn decode_all(jobs: Vec<Job>, stride: usize) -> Result<()> {
    jobs.into_par_iter().try_for_each(|j| {
        let r = j.rect;
        let Some(yuv) = j.dec.dec.decode(j.data)? else { return Ok(()) };
        anyhow::ensure!(yuv.dimensions() == (r.w, r.h), "dimensions vidéo inattendues");
        let (sy, su, sv) = yuv.strides();
        let (y, u, v) = (yuv.y(), yuv.u(), yuv.v());
        let mut chroma = vec![[0i32; 3]; r.w];
        for (i, rows) in j.rows.chunks_mut(stride * 2).enumerate() {
            for ((c, u), v) in chroma.chunks_exact_mut(2).zip(&u[i * su..][..r.w / 2]).zip(&v[i * sv..][..r.w / 2]) {
                let (u, v) = (*u as i32 - 128, *v as i32 - 128);
                c.fill([(454 * u) >> 8, (88 * u + 183 * v) >> 8, (359 * v) >> 8]);
            }
            for (k, row) in rows.chunks_exact_mut(stride).enumerate() {
                let y = &y[(i * 2 + k) * sy..][..r.w];
                let dst = &mut row[r.x * 4..][..r.w * 4];
                for ((d, y), c) in dst.as_chunks_mut::<4>().0.iter_mut().zip(y).zip(&chroma) {
                    let y = *y as i32;
                    let (b, g, r) = ((y + c[0]).clamp(0, 255), (y - c[1]).clamp(0, 255), (y + c[2]).clamp(0, 255));
                    *d = (b | g << 8 | r << 16 | 0xFF << 24).to_le_bytes();
                }
            }
        }
        Ok(())
    })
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
        for (((u, v), a), b) in u.iter_mut().zip(v).zip(a.as_chunks::<8>().0).zip(b.as_chunks::<8>().0) {
            let s = |c: usize| a[c] as i32 + a[c + 4] as i32 + b[c] as i32 + b[c + 4] as i32;
            let (bl, gr, re) = (s(0), s(1), s(2));
            *u = (((128 * bl - 85 * gr - 43 * re) >> 10) + 128) as u8;
            *v = (((128 * re - 107 * gr - 21 * bl) >> 10) + 128) as u8;
        }
    }
}
