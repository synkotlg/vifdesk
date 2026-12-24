use super::encoder::zerr;
use super::h264::{self, VideoDecoder};
use super::{copy_rect, op, tile, Rect, HEADER_LEN, MAX_DIM, MAX_PIXELS, ZSTD_WINDOW_LOG};
use anyhow::{bail, ensure, Context, Result};
use rayon::prelude::*;
use zstd::zstd_safe::{DCtx, DParameter, InBuffer, OutBuffer};
use zune_jpeg::zune_core::{bytestream::ZCursor, colorspace::ColorSpace, options::DecoderOptions};

pub struct Decoded {
    pub seq: u32,
    /// Horloge de l'hôte au moment de l'encodage.
    pub host_ms: u64,
    pub resized: bool,
    /// Zones de l'image à redessiner.
    pub dirty: Vec<Rect>,
}

/// Reconstruit l'écran distant. Les paquets doivent arriver tous et dans l'ordre. Après une erreur
/// l'état n'est plus synchronisé avec l'encodeur : il faut fermer la session.
pub struct Decoder {
    w: usize,
    h: usize,
    fb: Vec<u8>,
    zstd: DCtx<'static>,
    raw: Vec<u8>,
    /// Un décodeur par bande de la zone vidéo.
    video: [Option<VideoDecoder>; h264::MAX_BANDS],
}

/// Bande de vidéo reçue : zone, numéro, demi-définition, données.
type Band<'a> = (Rect, usize, bool, &'a [u8]);

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let (a, b) = self.0.split_at_checked(n).context("paquet vidéo tronqué")?;
        self.0 = b;
        Ok(a)
    }
    fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }
    fn u16(&mut self) -> Result<usize> {
        let b = self.take(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]) as usize)
    }
    fn u32(&mut self) -> Result<usize> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize)
    }
    fn rgb(&mut self) -> Result<[u8; 4]> {
        let b = self.take(3)?;
        Ok([b[0], b[1], b[2], 255])
    }
}

impl Decoder {
    pub fn new() -> Result<Self> {
        let mut zstd = DCtx::create();
        zstd.set_parameter(DParameter::WindowLogMax(ZSTD_WINDOW_LOG)).map_err(zerr)?;
        Ok(Self { w: 0, h: 0, fb: Vec::new(), zstd, raw: Vec::new(), video: Default::default() })
    }

    pub fn size(&self) -> (usize, usize) {
        (self.w, self.h)
    }

    /// Image courante, `w * 4` octets par ligne.
    pub fn pixels(&self) -> &[u8] {
        &self.fb
    }

    pub fn decode(&mut self, packet: &[u8]) -> Result<Decoded> {
        ensure!(packet.len() >= HEADER_LEN, "paquet vidéo tronqué");
        let mut head = Reader(packet);
        let seq = head.u32()? as u32;
        let host_ms = u64::from_le_bytes(head.take(8)?.try_into()?);
        let raw_len = head.u32()?;
        let zlen = head.u32()?;
        ensure!(raw_len <= MAX_PIXELS * 4 + (1 << 20), "paquet vidéo démesuré");
        let z = head.take(zlen)?;
        let mut trail = head;

        let mut raw = std::mem::take(&mut self.raw);
        self.inflate(z, raw_len, &mut raw)?;
        let mut out = Decoded { seq, host_ms, resized: false, dirty: Vec::new() };
        let result = self.apply(&raw, &mut trail, &mut out);
        self.raw = raw;
        result?;
        Ok(out)
    }

    fn inflate(&mut self, z: &[u8], raw_len: usize, raw: &mut Vec<u8>) -> Result<()> {
        raw.clear();
        let mut input = InBuffer::around(z);
        loop {
            // Croissance progressive : une longueur annoncée mensongère ne réserve pas la mémoire d'avance.
            let room = (raw_len - raw.len()).min(4 << 20);
            raw.reserve(room + 1);
            let before = (raw.len(), input.pos());
            let pos = raw.len();
            self.zstd.decompress_stream(&mut OutBuffer::around_pos(raw, pos), &mut input).map_err(zerr)?;
            ensure!(raw.len() <= raw_len, "paquet vidéo plus long qu'annoncé");
            if input.pos() == z.len() && raw.len() == raw_len {
                return Ok(());
            }
            ensure!(before != (raw.len(), input.pos()), "paquet vidéo incomplet");
        }
    }

    fn rect(&self, r: &mut Reader) -> Result<Rect> {
        let r = Rect::new(r.u16()?, r.u16()?, r.u16()?, r.u16()?);
        ensure!(!r.is_empty() && r.right() <= self.w && r.bottom() <= self.h, "rectangle hors de l'écran");
        Ok(r)
    }

    fn apply(&mut self, raw: &[u8], trail: &mut Reader, out: &mut Decoded) -> Result<()> {
        let mut r = Reader(raw);
        let mut jpegs: Vec<(Rect, &[u8])> = Vec::new();
        let mut videos: Vec<Band> = Vec::new();
        let mut pal = [[0, 0, 0, 255u8]; 256];
        while !r.0.is_empty() {
            let code = r.u8()?;
            if code == op::RESIZE {
                let (w, h) = (r.u16()?, r.u16()?);
                ensure!(w > 0 && h > 0 && w <= MAX_DIM && h <= MAX_DIM && w * h <= MAX_PIXELS, "taille d'écran refusée");
                (self.w, self.h) = (w, h);
                self.fb.clear();
                self.fb.resize(w * h * 4, 0);
                self.fb.chunks_exact_mut(4).for_each(|p| p[3] = 255);
                self.video = Default::default();
                videos.clear();
                out.resized = true;
                out.dirty = vec![Rect::new(0, 0, w, h)];
                continue;
            }
            let rect = self.rect(&mut r)?;
            let stride = self.w * 4;
            match code {
                op::COPY => {
                    let (sx, sy) = (r.u16()?, r.u16()?);
                    ensure!(sx + rect.w <= self.w && sy + rect.h <= self.h, "copie hors de l'écran");
                    copy_rect(&mut self.fb, self.w, rect, sx, sy);
                }
                op::SOLID => tile::fill(&mut self.fb, stride, rect, r.rgb()?),
                op::PALETTE => {
                    let bits = r.u8()? as usize;
                    ensure!(matches!(bits, 1 | 2 | 4 | 8), "palette invalide");
                    let n = r.u8()? as usize + 1;
                    for (i, c) in pal.iter_mut().enumerate() {
                        *c = if i < n { r.rgb()? } else { [0, 0, 0, 255] };
                    }
                    tile::decode_palette(&mut self.fb, stride, rect, bits, &pal, r.take(tile::palette_payload(rect, bits))?);
                }
                op::RGB => tile::decode_rgb(&mut self.fb, stride, rect, r.take(rect.area() * 3)?),
                op::JPEG => {
                    let n = r.u32()?;
                    jpegs.push((rect, trail.take(n)?));
                }
                op::H264 => {
                    ensure!(rect.w % 2 == 0 && rect.h % 2 == 0, "zone vidéo invalide");
                    let band = r.u8()? as usize;
                    ensure!(band < h264::MAX_BANDS, "bande vidéo invalide");
                    let flags = r.u8()?;
                    ensure!(flags & !(op::FRESH | op::HALF) == 0, "réglage vidéo inconnu");
                    if flags & op::FRESH != 0 {
                        self.video[band] = Some(VideoDecoder::new()?);
                    }
                    let n = r.u32()?;
                    let data = trail.take(n)?;
                    if n > 0 {
                        videos.push((rect, band, flags & op::HALF != 0, data));
                    }
                }
                _ => bail!("opération inconnue {code}"),
            }
            if !out.resized {
                out.dirty.push(rect);
            }
        }
        self.decode_videos(&mut videos)?;
        let images: Result<Vec<Vec<u8>>> = jpegs.par_iter().map(|(r, data)| decode_jpeg(data, *r)).collect();
        for ((r, _), img) in jpegs.iter().zip(images?) {
            for (i, row) in img.chunks_exact(r.w * 4).enumerate() {
                self.fb[(r.y + i) * self.w * 4 + r.x * 4..][..r.w * 4].copy_from_slice(row);
            }
        }
        Ok(())
    }
    fn decode_videos(&mut self, videos: &mut [Band]) -> Result<()> {
        if videos.is_empty() {
            return Ok(());
        }
        // Chaque bande reçoit ses propres lignes : elles doivent être disjointes et dans l'ordre.
        let stride = self.w * 4;
        videos.sort_unstable_by_key(|(r, ..)| r.y);
        let mut decoders: Vec<Option<&mut VideoDecoder>> = self.video.iter_mut().map(Option::as_mut).collect();
        let (mut rest, mut at) = (&mut self.fb[..], 0);
        let mut jobs = Vec::new();
        for (rect, band, half, data) in videos.iter() {
            ensure!(rect.y >= at, "bandes vidéo superposées");
            let (_, tail) = rest.split_at_mut((rect.y - at) * stride);
            let (rows, tail) = tail.split_at_mut(rect.h * stride);
            (rest, at) = (tail, rect.bottom());
            let dec = decoders[*band].take().context("bande vidéo sans début ou répétée")?;
            jobs.push(h264::Job { dec, data, rect: *rect, half: *half, rows });
        }
        h264::decode_all(jobs, stride)
    }
}

fn decode_jpeg(data: &[u8], r: Rect) -> Result<Vec<u8>> {
    let opts = DecoderOptions::default()
        .jpeg_set_out_colorspace(ColorSpace::BGRA)
        .set_max_width(r.w)
        .set_max_height(r.h);
    let mut d = zune_jpeg::JpegDecoder::new_with_options(ZCursor::new(data), opts);
    d.decode_headers().map_err(|e| anyhow::anyhow!("JPEG : {e:?}"))?;
    ensure!(d.dimensions() == Some((r.w, r.h)), "dimensions JPEG inattendues");
    let img = d.decode().map_err(|e| anyhow::anyhow!("JPEG : {e:?}"))?;
    ensure!(img.len() == r.area() * 4, "JPEG incomplet");
    Ok(img)
}
