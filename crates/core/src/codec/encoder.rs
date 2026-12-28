use super::h264::{luma, VideoEncoder};
use super::hardware::{Bench, Cards};
use super::scroll::{self, Column};
use super::tile::{self, Outcome, Scratch};
use super::{copy_rect, op, Rect, HEADER_LEN, MAX_DIM, MAX_PIXELS, TILE, ZSTD_WINDOW_LOG};
use anyhow::{anyhow, ensure, Result};
use rayon::prelude::*;
use std::cell::RefCell;
use std::sync::Arc;
use std::time::Instant;
use zstd::zstd_safe::{zstd_sys::ZSTD_EndDirective, CCtx, CParameter, InBuffer, OutBuffer};

/// Au-delà, le travail est réparti sur plusieurs coeurs ; en dessous, réveiller des threads coûte plus cher.
const PARALLEL_TILES: usize = 12;
const SCROLL_TILES: usize = 6;
/// Attente du réseau qui trahit une liaison saturée, et temps pendant lequel on s'en souvient.
const BUSY_MS: u64 = 40;
const BUSY_MEMORY_MS: u64 = 1000;
/// Taille avant compression à partir de laquelle une tuile de texte pèse sur une liaison saturée.
const HEAVY: usize = 600;
/// Sous cette taille d'image, le texte exact coûte moins que la première image d'une vidéo.
const HEAVY_FRAME: usize = 40_000;
/// Une tuile photographique modifiée ce nombre de fois de suite est considérée comme de la vidéo.
const HOT: u8 = 6;
/// De même, pour une tuile qui touche une vidéo en cours.
const HOT_NEAR: u8 = 2;
const HOT_GAP_MS: u64 = 150;
const VIDEO_MIN_TILES: usize = 12;
/// Débit par million de pixels, en kb/s, sous lequel la vidéo passe en demi-définition, et au-dessus duquel elle en sort.
const HALF_BELOW: usize = 2000;
const HALF_ABOVE: usize = 3000;
const VIDEO_IDLE_MS: u64 = 300;
/// Délai de calme avant de repasser une zone avec perte en qualité finale.
pub(super) const REFINE_DELAY_MS: u64 = 200;

thread_local!(static SCRATCH: RefCell<Scratch> = RefCell::new(Scratch::default()));

/// Image source ; `dirty` liste les zones susceptibles d'avoir changé (surestimer est sans danger).
pub struct FrameRef<'a> {
    pub data: &'a [u8],
    pub stride: usize,
    pub width: usize,
    pub height: usize,
    pub dirty: &'a [Rect],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refine {
    /// La zone stabilisée devient identique au pixel près.
    Lossless,
    /// La zone stabilisée repasse en JPEG de haute qualité : pour les liaisons lentes.
    High,
}

/// Vidéo en demi-définition, remise à la taille de l'écran chez le client.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Half {
    Never,
    /// Quand le débit ne suffit pas à une image entière correcte.
    Auto,
    Always,
}

#[derive(Clone, Copy, Debug)]
pub struct EncodeParams {
    pub jpeg_quality: u8,
    pub video_kbps: u32,
    pub allow_video: bool,
    pub half: Half,
    pub refine: Refine,
    /// Nombre maximal de tuiles affinées dans cette image.
    pub refine_budget: usize,
    /// Temps passé à attendre la liaison avant cette image. Sans lui, une liaison lente ferait
    /// passer une vidéo pour une suite d'images isolées.
    pub waited_ms: u64,
}

impl Default for EncodeParams {
    fn default() -> Self {
        Self { jpeg_quality: 75, video_kbps: 8000, allow_video: true, half: Half::Auto, refine: Refine::Lossless, refine_budget: 64, waited_ms: 0 }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct EncoderStats {
    pub changed_tiles: usize,
    pub scroll_copies: usize,
    pub photo_tiles: usize,
    pub refined_tiles: usize,
    pub video: bool,
    pub half: bool,
    /// Vidéo encodée par la carte graphique.
    pub hard: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum Fidelity {
    #[default]
    Exact,
    High,
    Lossy,
}

#[derive(Clone, Copy, Default)]
struct TileState {
    fidelity: Fidelity,
    changed_ms: u64,
    heat: u8,
    heat_ms: u64,
}

struct Video {
    enc: VideoEncoder,
    last_change_ms: u64,
    /// Part moyenne de la zone modifiée à chaque image.
    activity: f32,
    since_ms: u64,
    /// Temps moyen d'une image, en ms, et ce qu'il était avec le processeur.
    spent: f32,
    soft: f32,
}

impl Video {
    fn new(enc: VideoEncoder, now_ms: u64) -> Self {
        Self { enc, last_change_ms: now_ms, activity: 1.0, since_ms: now_ms, spent: 0.0, soft: 0.0 }
    }

    fn replace(&mut self, enc: VideoEncoder, now_ms: u64) {
        self.soft = if enc.is_hard() { self.spent } else { 0.0 };
        (self.enc, self.since_ms, self.spent) = (enc, now_ms, 0.0);
    }
}

pub struct Encoder {
    w: usize,
    h: usize,
    cols: usize,
    rows: usize,
    /// Dernier contenu source transmis (avant perte éventuelle), sans espace entre les lignes.
    prev: Vec<u8>,
    tiles: Vec<TileState>,
    cand: Vec<bool>,
    zstd: CCtx<'static>,
    raw: Vec<u8>,
    seq: u32,
    video: Option<Video>,
    /// Carte graphique, si l'appelant sait s'en servir.
    bench: Option<Bench>,
    /// Dernière attente sensible du réseau et son heure.
    wait: (u64, u64),
    changed_ms: u64,
    /// Taille de la dernière image modifiée.
    last_len: usize,
    stats: EncoderStats,
}

/// Tuile à encoder : le plus petit rectangle modifié à l'intérieur de la tuile.
type Change = (usize, Rect);

impl Encoder {
    pub fn new() -> Result<Self> {
        let mut zstd = CCtx::create();
        for p in [
            CParameter::CompressionLevel(1),
            CParameter::WindowLog(ZSTD_WINDOW_LOG),
            CParameter::HashLog(17),
            CParameter::ContentSizeFlag(false),
            CParameter::ChecksumFlag(false),
        ] {
            zstd.set_parameter(p).map_err(zerr)?;
        }
        Ok(Self {
            w: 0,
            h: 0,
            cols: 0,
            rows: 0,
            prev: Vec::new(),
            tiles: Vec::new(),
            cand: Vec::new(),
            zstd,
            raw: Vec::new(),
            seq: 0,
            video: None,
            bench: None,
            wait: (0, 0),
            changed_ms: 0,
            last_len: 0,
            stats: EncoderStats::default(),
        })
    }

    /// Permet de confier la vidéo à la carte graphique, si elle fait ses preuves. `None` la rend au processeur.
    pub fn use_hardware(&mut self, cards: Option<Arc<dyn Cards>>) {
        self.bench = cards.map(Bench::new);
        if self.bench.is_none() && self.video.as_ref().is_some_and(|v| v.enc.is_hard()) {
            self.video = None;
        }
    }

    /// Ce qu'a donné le dernier essai de la carte graphique, une seule fois.
    pub fn verdict(&mut self) -> Option<String> {
        self.bench.as_mut()?.verdict.take()
    }

    pub fn stats(&self) -> EncoderStats {
        self.stats
    }

    /// Numéro de la dernière image produite.
    pub fn seq(&self) -> u32 {
        self.seq
    }

    /// Temps restant avant qu'une zone avec perte puisse être affinée ; `None` si tout est net.
    pub fn refine_due_in(&self, now_ms: u64) -> Option<u64> {
        let due = self.tiles.iter().filter(|t| t.fidelity == Fidelity::Lossy).map(|t| t.changed_ms).min()?;
        Some((due + REFINE_DELAY_MS).saturating_sub(now_ms))
    }

    fn tile_rect(&self, tx: usize, ty: usize) -> Rect {
        Rect::new(tx * TILE, ty * TILE, TILE, TILE).clip(self.w, self.h)
    }

    /// Encode les différences entre `frame` et ce que le client affiche déjà, puis affine les zones
    /// calmes. Renvoie `None` s'il n'y a rien à envoyer.
    pub fn encode(&mut self, frame: Option<&FrameRef>, p: &EncodeParams, now_ms: u64) -> Result<Option<Vec<u8>>> {
        self.stats = EncoderStats::default();
        self.raw.clear();
        let mut trail: Vec<u8> = Vec::new();

        // Une image qui passe sans attendre ne veut pas dire que la liaison s'est libérée.
        if p.waited_ms > BUSY_MS {
            self.wait = (p.waited_ms, now_ms);
        }
        let busy = self.wait.0 > 0 && now_ms <= self.wait.1 + BUSY_MEMORY_MS;
        let p = &EncodeParams { waited_ms: if busy { p.waited_ms.max(self.wait.0) } else { p.waited_ms }, ..*p };
        if let Some(f) = frame {
            self.encode_changes(f, p, now_ms, &mut trail)?;
        }
        // Un curseur qui clignote ne doit pas empêcher le reste de redevenir net.
        if self.stats.changed_tiles >= VIDEO_MIN_TILES {
            self.changed_ms = now_ms;
        }
        if self.video.as_ref().is_some_and(|v| now_ms > v.last_change_ms + VIDEO_IDLE_MS + p.waited_ms) {
            self.video = None;
            if let Some(b) = &mut self.bench {
                b.cancel();
            }
        }
        // Tant que ça bouge sur une liaison saturée, tout le débit va au mouvement.
        if !busy || now_ms >= self.changed_ms + REFINE_DELAY_MS + p.waited_ms {
            self.refine(p, now_ms, &mut trail)?;
        }

        if self.raw.is_empty() {
            return Ok(None);
        }
        self.seq = self.seq.wrapping_add(1);
        let out = self.finish(now_ms, &trail)?;
        if self.stats.changed_tiles > 0 {
            self.last_len = out.len();
        }
        Ok(Some(out))
    }

    fn reset(&mut self, w: usize, h: usize) -> Result<()> {
        ensure!(w > 0 && h > 0 && w <= MAX_DIM && h <= MAX_DIM && w * h <= MAX_PIXELS, "taille d'écran {w}x{h} non gérée");
        self.w = w;
        self.h = h;
        self.cols = w.div_ceil(TILE);
        self.rows = h.div_ceil(TILE);
        self.prev.clear();
        self.prev.resize(w * h * 4, 0);
        self.tiles.clear();
        self.tiles.resize(self.cols * self.rows, TileState::default());
        self.cand.clear();
        self.cand.resize(self.cols * self.rows, false);
        self.video = None;
        self.raw.push(op::RESIZE);
        self.raw.extend_from_slice(&(w as u16).to_le_bytes());
        self.raw.extend_from_slice(&(h as u16).to_le_bytes());
        Ok(())
    }

    fn mark(&mut self, r: Rect) {
        let r = r.clip(self.w, self.h);
        if r.is_empty() {
            return;
        }
        for ty in r.y / TILE..=(r.bottom() - 1) / TILE {
            self.cand[ty * self.cols..][r.x / TILE..=(r.right() - 1) / TILE].fill(true);
        }
    }

    fn encode_changes(&mut self, f: &FrameRef, p: &EncodeParams, now_ms: u64, trail: &mut Vec<u8>) -> Result<()> {
        ensure!(
            f.stride >= f.width * 4 && f.data.len() >= f.stride * f.height.saturating_sub(1) + f.width * 4,
            "image source tronquée"
        );
        let full = [Rect::new(0, 0, f.width, f.height)];
        let mut dirty = f.dirty;
        if (f.width, f.height) != (self.w, self.h) {
            self.reset(f.width, f.height)?;
            dirty = &full;
        }
        self.cand.fill(false);
        for r in dirty {
            self.mark(*r);
        }
        let mut changes = self.diff(f);
        if changes.is_empty() {
            return Ok(());
        }
        if changes.len() >= SCROLL_TILES && self.video.is_none() && self.apply_scroll(f, &changes, now_ms) {
            changes = self.diff(f);
        }
        self.stats.changed_tiles = changes.len();
        for (t, _) in &changes {
            self.tiles[*t].changed_ms = now_ms;
        }
        self.encode_video(f, p, &mut changes, now_ms, trail);

        // Tuiles restantes, réparties par rangée : chaque rangée possède sa tranche de `prev`.
        let stride = self.w * 4;
        let cols = self.cols;
        let mut by_row: Vec<(&[Change], &mut [u8])> = Vec::new();
        let mut rest = &changes[..];
        for (ty, band) in self.prev.chunks_mut(stride * TILE).enumerate() {
            let n = rest.partition_point(|(t, _)| t / cols == ty);
            if n > 0 {
                by_row.push((&rest[..n], band));
                rest = &rest[n..];
            }
        }
        let run = |(list, band): (&[Change], &mut [u8])| {
            let mut ops = Vec::with_capacity(list.len() * 1024);
            let (mut photos, mut heavy) = (Vec::new(), Vec::new());
            SCRATCH.with_borrow_mut(|s| {
                for (t, r) in list {
                    let top = t / cols * TILE;
                    for y in r.y..r.bottom() {
                        let src = &f.data[y * f.stride + r.x * 4..][..r.w * 4];
                        band[(y - top) * stride + r.x * 4..][..r.w * 4].copy_from_slice(src);
                    }
                    let before = ops.len();
                    if tile::encode(s, f.data, f.stride, *r, false, &mut ops) == Outcome::Photo {
                        photos.push(*t);
                    } else if ops.len() - before > HEAVY {
                        heavy.push(*t);
                    }
                }
            });
            (ops, photos, heavy)
        };
        let done: Vec<(Vec<u8>, Vec<usize>, Vec<usize>)> = if changes.len() >= PARALLEL_TILES {
            by_row.into_par_iter().map(run).collect()
        } else {
            by_row.into_iter().map(run).collect()
        };
        // Une tuile entièrement recouverte par un codage exact redevient nette.
        for (t, r) in &changes {
            if *r == self.tile_rect(t % cols, t / cols) {
                self.tiles[*t].fidelity = Fidelity::Exact;
            }
        }
        let (mut photos, mut heavy) = (Vec::new(), Vec::new());
        for (ops, ph, hv) in done {
            self.raw.extend_from_slice(&ops);
            photos.extend(ph);
            heavy.extend(hv);
        }
        // Liaison saturée : chaque image coûte cher, on passe plus vite à la vidéo, et même du texte en
        // mouvement (une fenêtre qu'on déplace) y a droit. Il redevient net dès qu'il s'arrête.
        let busy = p.waited_ms > BUSY_MS;
        let step = match p.waited_ms {
            // Chaque image exacte se paie en demi-secondes : deux changements de suite suffisent.
            w if w > 400 => HOT / 2,
            _ if busy => 2,
            _ => 1,
        };
        photos.iter().for_each(|t| self.tiles[*t].fidelity = Fidelity::Lossy);
        let costly = busy && self.last_len > HEAVY_FRAME;
        // Ce qui déborde d'une vidéo, comme la fenêtre qu'on déplace, saturerait de nouveau la liaison.
        let near = self.near_video(p);
        let joins = |t: &usize| near.is_some_and(|n| n.contains(&self.tile_rect(t % cols, t / cols)));
        let heavy: Vec<usize> = heavy.into_iter().filter(|t| costly || joins(t)).collect();
        for t in photos.iter().chain(&heavy) {
            let s = &mut self.tiles[*t];
            s.heat = if now_ms <= s.heat_ms + HOT_GAP_MS + p.waited_ms { s.heat.saturating_add(step) } else { 1 };
            s.heat_ms = now_ms;
        }
        self.stats.photo_tiles = photos.len();
        self.put_jpegs(&photos, p.jpeg_quality, trail)
    }

    /// Rectangle modifié de chaque tuile candidate, dans l'ordre des tuiles.
    fn diff(&self, f: &FrameRef) -> Vec<Change> {
        let stride = self.w * 4;
        let row = |ty: usize| {
            let mut out = Vec::new();
            for tx in 0..self.cols {
                let t = ty * self.cols + tx;
                if !self.cand[t] {
                    continue;
                }
                let r = self.tile_rect(tx, ty);
                let line = |y: usize| {
                    let a = &f.data[y * f.stride + r.x * 4..][..r.w * 4];
                    let b = &self.prev[y * stride + r.x * 4..][..r.w * 4];
                    (a, b)
                };
                let differs = |y: &usize| {
                    let (a, b) = line(*y);
                    a != b
                };
                let Some(y0) = (r.y..r.bottom()).find(differs) else { continue };
                let y1 = (y0..r.bottom()).rev().find(differs).unwrap_or(y0);
                let (mut x0, mut x1) = (r.w, 0);
                for y in y0..=y1 {
                    let (a, b) = line(y);
                    if a == b {
                        continue;
                    }
                    let px = || a.chunks_exact(4).zip(b.chunks_exact(4));
                    x0 = x0.min(px().position(|(a, b)| a != b).unwrap_or(r.w));
                    x1 = x1.max(r.w - px().rev().position(|(a, b)| a != b).unwrap_or(r.w));
                    if x0 == 0 && x1 == r.w {
                        break;
                    }
                }
                out.push((t, Rect::new(r.x + x0, y0, x1 - x0, y1 + 1 - y0)));
            }
            out
        };
        if self.cand.iter().filter(|c| **c).count() >= PARALLEL_TILES {
            (0..self.rows).into_par_iter().flat_map_iter(row).collect()
        } else {
            (0..self.rows).flat_map(row).collect()
        }
    }

    fn apply_scroll(&mut self, f: &FrameRef, changes: &[Change], now_ms: u64) -> bool {
        let mut cols: Vec<Column> = Vec::new();
        for tx in 0..self.cols {
            let mut c: Option<Column> = None;
            for (_, r) in changes.iter().filter(|(t, _)| t % self.cols == tx) {
                let full = self.tile_rect(tx, 0);
                let c = c.get_or_insert(Column { x: full.x, w: full.w, y0: r.y, y1: r.bottom() });
                c.y0 = c.y0.min(r.y);
                c.y1 = c.y1.max(r.bottom());
            }
            cols.extend(c);
        }
        let copies = scroll::detect(f.data, f.stride, &self.prev, self.w * 4, &cols);
        for c in &copies {
            // La copie déplace aussi l'éventuelle perte de qualité de la zone source.
            let src = Rect::new(c.dst.x, c.src_y, c.dst.w, c.dst.h);
            let worst = self.tiles_in(src).map(|t| self.tiles[t].fidelity).fold(Fidelity::Exact, |a, b| {
                if a == Fidelity::Lossy || b == Fidelity::Lossy {
                    Fidelity::Lossy
                } else if a == Fidelity::High {
                    a
                } else {
                    b
                }
            });
            if worst != Fidelity::Exact {
                for t in self.tiles_in(c.dst).collect::<Vec<_>>() {
                    self.tiles[t].fidelity = worst;
                    self.tiles[t].changed_ms = now_ms;
                }
            }
            copy_rect(&mut self.prev, self.w, c.dst, c.dst.x, c.src_y);
            self.raw.push(op::COPY);
            tile::put_rect(&mut self.raw, c.dst);
            self.raw.extend_from_slice(&(c.dst.x as u16).to_le_bytes());
            self.raw.extend_from_slice(&(c.src_y as u16).to_le_bytes());
            self.mark(c.dst);
        }
        self.stats.scroll_copies = copies.len();
        !copies.is_empty()
    }

    fn tiles_in(&self, r: Rect) -> impl Iterator<Item = usize> {
        let cols = self.cols;
        let (x0, x1) = (r.x / TILE, (r.right() - 1) / TILE);
        (r.y / TILE..=(r.bottom() - 1) / TILE).flat_map(move |ty| (x0..=x1).map(move |tx| ty * cols + tx))
    }

    /// Abords d'une vidéo en cours, si les images exactes qui s'y ajoutent dépassent ce que la liaison peut porter.
    fn near_video(&self, p: &EncodeParams) -> Option<Rect> {
        // Quatre images de vidéo à 60 par seconde.
        let fair = p.video_kbps as usize * 1000 / 8 / 15;
        let v = self.video.as_ref().filter(|_| p.waited_ms > BUSY_MS || self.last_len > fair)?;
        Some(v.enc.rect.grow(2 * TILE).clip(self.w, self.h))
    }

    /// Met à jour la zone vidéo et retire de `changes` les tuiles qu'elle prend en charge.
    fn encode_video(&mut self, f: &FrameRef, p: &EncodeParams, changes: &mut Vec<Change>, now_ms: u64, trail: &mut Vec<u8>) {
        if !p.allow_video {
            self.video = None;
            return;
        }
        let current = self.video.as_ref().map(|v| v.enc.rect);
        let near = self.near_video(p);
        let hot: Vec<usize> = (0..self.tiles.len())
            .filter(|t| {
                let s = &self.tiles[*t];
                let joins = near.is_some_and(|n| n.contains(&self.tile_rect(t % self.cols, t / self.cols)));
                s.heat >= if joins { HOT_NEAR } else { HOT } && now_ms <= s.heat_ms + HOT_GAP_MS + p.waited_ms
            })
            .collect();
        let outside = hot.iter().filter(|t| {
            let r = self.tile_rect(**t % self.cols, **t / self.cols);
            current.is_none_or(|c| !c.contains(&r))
        });
        if outside.count() >= VIDEO_MIN_TILES {
            let tight = p.waited_ms > BUSY_MS || near.is_some();
            let mut area = hot.iter().fold(Rect::new(0, 0, 0, 0), |a, t| a.union(&self.tile_rect(t % self.cols, t / self.cols)));
            if tight {
                // Chaque nouvelle zone coûte une image complète : on la prend assez large pour qu'elle dure.
                area = area.union(&current.unwrap_or(area)).grow(2 * TILE).clip(self.w, self.h);
            }
            // openh264 exige des dimensions paires ; une colonne ou ligne impaire reste en tuiles.
            let area = Rect::new(area.x, area.y, area.w & !1, area.h & !1);
            let total = area.w.div_ceil(TILE) * area.h.div_ceil(TILE);
            if hot.len() * if tight { 5 } else { 2 } >= total {
                match VideoEncoder::new(area, p.video_kbps, wants_half(p, area, None)) {
                    Ok(enc) => self.video = Some(Video::new(enc, now_ms)),
                    Err(e) => log::warn!("H.264 indisponible, la vidéo reste en JPEG : {e}"),
                }
            }
        }
        let Some(v) = &mut self.video else { return };
        let area = v.enc.rect;
        let stride = self.w * 4;
        let mut inside = Vec::new();
        changes.retain(|(t, r)| {
            if area.contains(r) {
                inside.push((*t, *r));
            }
            !area.contains(r)
        });
        let total = area.w.div_ceil(TILE) * area.h.div_ceil(TILE);
        v.activity = v.activity * 0.95 + inside.len() as f32 / total as f32 * 0.05;
        if inside.is_empty() {
            return;
        }
        if v.activity < 0.2 {
            // La vidéo est finie ou minuscule : retour aux tuiles.
            self.video = None;
            changes.extend(inside);
            changes.sort_unstable_by_key(|(t, _)| *t);
            return;
        }
        v.last_change_ms = now_ms;
        // En plein écran, cette recopie prendrait à elle seule autant de temps que l'encodage sur un seul coeur.
        let cols = self.cols;
        self.prev.par_chunks_mut(stride * TILE).enumerate().for_each(|(ty, band)| {
            let from = inside.partition_point(|(t, _)| t / cols < ty);
            for (_, r) in inside[from..].iter().take_while(|(t, _)| t / cols == ty) {
                for y in r.y..r.bottom() {
                    let src = &f.data[y * f.stride + r.x * 4..][..r.w * 4];
                    band[(y - ty * TILE) * stride + r.x * 4..][..r.w * 4].copy_from_slice(src);
                }
            }
        });
        for (t, _) in &inside {
            let s = &mut self.tiles[*t];
            s.heat = s.heat.saturating_add(1);
            s.heat_ms = now_ms;
        }
        let half = wants_half(p, area, Some(v.enc.half));
        if half != v.enc.half {
            // Seul un changement de définition impose de recommencer le flux.
            if let Ok(enc) = VideoEncoder::new(area, p.video_kbps, half) {
                v.replace(enc, now_ms);
            }
        } else if let Some(b) = &mut self.bench {
            if !v.enc.is_hard() {
                if let Some(enc) = b.offer(&v.enc, v.spent, now_ms - v.since_ms, now_ms, p.waited_ms <= BUSY_MS) {
                    v.replace(enc, now_ms);
                }
            } else if now_ms > v.since_ms + 1000 && b.drags(v.spent, v.soft) {
                if let Ok(enc) = VideoEncoder::new(area, p.video_kbps, half) {
                    b.refuse(now_ms, format!("devenu trop lent : {:.1} ms par image, processeur : {:.1} ms", v.spent, v.soft));
                    v.replace(enc, now_ms);
                }
            }
        }
        if v.enc.kbps.abs_diff(p.video_kbps) * 10 > v.enc.kbps {
            v.enc.set_kbps(p.video_kbps);
        }
        let start = Instant::now();
        let encoded = v.enc.encode(&self.prev, stride);
        let ms = start.elapsed().as_secs_f32() * 1000.0;
        v.spent = if v.spent == 0.0 { ms } else { v.spent * 0.95 + ms * 0.05 };
        match encoded {
            Ok((fresh, bands)) => {
                for (i, (rect, data)) in bands.iter().enumerate() {
                    self.raw.push(op::H264);
                    tile::put_rect(&mut self.raw, *rect);
                    let flags = if fresh { op::FRESH } else { 0 } | if v.enc.half { op::HALF } else { 0 };
                    self.raw.extend_from_slice(&[i as u8, flags]);
                    self.raw.extend_from_slice(&(data.len() as u32).to_le_bytes());
                    trail.extend_from_slice(data);
                }
                self.stats.video = true;
                self.stats.half = v.enc.half;
                self.stats.hard = v.enc.is_hard();
                for t in self.tiles_in(area).collect::<Vec<_>>() {
                    self.tiles[t].fidelity = Fidelity::Lossy;
                    self.tiles[t].changed_ms = now_ms;
                }
            }
            Err(e) => {
                log::warn!("échec H.264, retour au JPEG : {e:#}");
                if let Some(b) = self.bench.as_mut().filter(|_| v.enc.is_hard()) {
                    b.refuse(now_ms, format!("arrêté en cours de route : {e:#}"));
                }
                self.video = None;
                changes.extend(inside);
                changes.sort_unstable_by_key(|(t, _)| *t);
            }
        }
    }

    /// Regroupe les tuiles photo voisines (moins d'en-têtes JPEG) et les compresse en parallèle.
    fn put_jpegs(&mut self, photos: &[usize], quality: u8, trail: &mut Vec<u8>) -> Result<()> {
        const MAX_ROWS: usize = 3;
        let mut rects: Vec<Rect> = Vec::new();
        let mut i = 0;
        while i < photos.len() {
            let mut j = i + 1;
            while j < photos.len() && photos[j] == photos[j - 1] + 1 && !photos[j].is_multiple_of(self.cols) {
                j += 1;
            }
            let (a, b) = (photos[i], photos[j - 1]);
            let ty = a / self.cols;
            let r = self.tile_rect(a % self.cols, ty).union(&self.tile_rect(b % self.cols, ty));
            match rects.iter_mut().rev().take(4).find(|o| {
                o.x == r.x && o.w == r.w && o.bottom() == r.y && o.h + r.h <= MAX_ROWS * TILE
            }) {
                Some(o) => o.h += r.h,
                None => rects.push(r),
            }
            i = j;
        }
        let (w, prev) = (self.w, &self.prev);
        let jobs: Result<Vec<Vec<u8>>> = rects.par_iter().map(|r| encode_jpeg(prev, w * 4, *r, quality)).collect();
        for (r, data) in rects.iter().zip(jobs?) {
            self.raw.push(op::JPEG);
            tile::put_rect(&mut self.raw, *r);
            self.raw.extend_from_slice(&(data.len() as u32).to_le_bytes());
            trail.extend_from_slice(&data);
        }
        Ok(())
    }

    fn refine(&mut self, p: &EncodeParams, now_ms: u64, trail: &mut Vec<u8>) -> Result<()> {
        if p.refine_budget == 0 {
            return Ok(());
        }
        let video = self.video.as_ref().map(|v| v.enc.rect);
        let todo: Vec<usize> = (0..self.tiles.len())
            .filter(|t| {
                let s = &self.tiles[*t];
                let pending = s.fidelity == Fidelity::Lossy || (s.fidelity == Fidelity::High && p.refine == Refine::Lossless);
                pending
                    && now_ms >= s.changed_ms + REFINE_DELAY_MS
                    && video.is_none_or(|v| !v.contains(&self.tile_rect(t % self.cols, t / self.cols)))
            })
            .take(p.refine_budget)
            .collect();
        if todo.is_empty() {
            return Ok(());
        }
        self.stats.refined_tiles = todo.len();
        match p.refine {
            Refine::High => {
                self.put_jpegs(&todo, 92, trail)?;
                todo.iter().for_each(|t| self.tiles[*t].fidelity = Fidelity::High);
            }
            Refine::Lossless => {
                let stride = self.w * 4;
                let ops: Vec<Vec<u8>> = todo
                    .par_iter()
                    .with_min_len(4)
                    .map(|t| {
                        let mut out = Vec::with_capacity(TILE * TILE * 3 + 16);
                        let r = self.tile_rect(t % self.cols, t / self.cols);
                        SCRATCH.with_borrow_mut(|s| tile::encode(s, &self.prev, stride, r, true, &mut out));
                        out
                    })
                    .collect();
                ops.iter().for_each(|o| self.raw.extend_from_slice(o));
                todo.iter().for_each(|t| self.tiles[*t].fidelity = Fidelity::Exact);
            }
        }
        Ok(())
    }

    /// En-tête, puis opérations compressées, puis données déjà compressées (JPEG, H.264).
    fn finish(&mut self, now_ms: u64, trail: &[u8]) -> Result<Vec<u8>> {
        let mut out: Vec<u8> = Vec::with_capacity(HEADER_LEN + trail.len() + self.raw.len() / 3 + 1024);
        out.extend_from_slice(&self.seq.to_le_bytes());
        out.extend_from_slice(&now_ms.to_le_bytes());
        out.extend_from_slice(&(self.raw.len() as u32).to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        let mut input = InBuffer::around(&self.raw);
        loop {
            if out.capacity() - out.len() < 1024 {
                out.reserve(self.raw.len() / 2 + 4096);
            }
            let pos = out.len();
            let mut buf = OutBuffer::around_pos(&mut out, pos);
            let left = self.zstd.compress_stream2(&mut buf, &mut input, ZSTD_EndDirective::ZSTD_e_flush).map_err(zerr)?;
            if left == 0 && input.pos() == self.raw.len() {
                break;
            }
        }
        let zlen = (out.len() - HEADER_LEN) as u32;
        out[HEADER_LEN - 4..HEADER_LEN].copy_from_slice(&zlen.to_le_bytes());
        out.extend_from_slice(trail);
        Ok(out)
    }
}

/// `now` : définition actuelle. L'écart entre les deux seuils évite d'hésiter, car chaque changement coûte une
/// image complète.
fn wants_half(p: &EncodeParams, area: Rect, now: Option<bool>) -> bool {
    match p.half {
        Half::Never => false,
        Half::Always => true,
        Half::Auto => {
            let per_mpx = p.video_kbps as usize * 1_000_000 / area.area().max(1);
            per_mpx < if now == Some(true) { HALF_ABOVE } else { HALF_BELOW }
        }
    }
}

pub(super) fn zerr(code: usize) -> anyhow::Error {
    anyhow!("zstd : {}", zstd::zstd_safe::get_error_name(code))
}

struct View<'a> {
    img: &'a [u8],
    stride: usize,
    r: Rect,
}

impl jpeg_encoder::ImageBuffer for View<'_> {
    fn get_jpeg_color_type(&self) -> jpeg_encoder::JpegColorType {
        jpeg_encoder::JpegColorType::Ycbcr
    }
    fn width(&self) -> u16 {
        self.r.w as u16
    }
    fn height(&self) -> u16 {
        self.r.h as u16
    }
    fn fill_buffers(&self, y: u16, buffers: &mut [Vec<u8>; 4]) {
        let row = &self.img[(self.r.y + y as usize) * self.stride + self.r.x * 4..][..self.r.w * 4];
        let [by, bu, bv, _] = buffers;
        let start = by.len();
        by.resize(start + self.r.w, 0);
        luma(row, &mut by[start..]);
        let px = row.as_chunks::<4>().0;
        let split = |p: &[u8; 4]| {
            let p = u32::from_le_bytes(*p) as i32;
            (p & 0xFF, p >> 8 & 0xFF, p >> 16 & 0xFF)
        };
        bu.extend(px.iter().map(|p| {
            let (b, g, r) = split(p);
            (((128 * b - 85 * g - 43 * r) >> 8) + 128) as u8
        }));
        bv.extend(px.iter().map(|p| {
            let (b, g, r) = split(p);
            (((128 * r - 107 * g - 21 * b) >> 8) + 128) as u8
        }));
    }
}

fn encode_jpeg(img: &[u8], stride: usize, r: Rect, quality: u8) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(r.area() / 6 + 1024);
    let mut e = jpeg_encoder::Encoder::new(&mut out, quality.clamp(5, 100));
    let sampling = if quality >= 90 { jpeg_encoder::SamplingFactor::F_1_1 } else { jpeg_encoder::SamplingFactor::F_2_2 };
    e.set_sampling_factor(sampling);
    e.encode_image(View { img, stride, r })?;
    Ok(out)
}
