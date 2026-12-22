//! Encodage et décodage sans perte d'un rectangle (au plus une tuile).

use super::{op, Rect};

const TABLE_BITS: u32 = 10;
const TABLE: usize = 1 << TABLE_BITS;

/// Table de couleurs réutilisée d'une tuile à l'autre ; `gen` évite de l'effacer à chaque fois.
pub struct Scratch {
    keys: [u32; TABLE],
    vals: [u8; TABLE],
    gens: [u32; TABLE],
    gen: u32,
    colors: Vec<u32>,
    idx: Vec<u8>,
}

impl Default for Scratch {
    fn default() -> Self {
        Self {
            keys: [0; TABLE],
            vals: [0; TABLE],
            gens: [0; TABLE],
            gen: 0,
            colors: Vec::with_capacity(256),
            idx: Vec::with_capacity(super::TILE * super::TILE),
        }
    }
}

#[inline(always)]
fn px(row: &[u8], x: usize) -> u32 {
    u32::from_le_bytes(row.as_chunks::<4>().0[x]) & 0x00FF_FFFF
}

impl Scratch {
    /// Construit la palette du rectangle. Renvoie `false` au-delà de 256 couleurs.
    fn build(&mut self, img: &[u8], stride: usize, r: Rect) -> bool {
        self.gen = self.gen.wrapping_add(1);
        if self.gen == 0 {
            self.gens.fill(0);
            self.gen = 1;
        }
        self.colors.clear();
        self.idx.clear();
        let mut last = u32::MAX;
        let mut last_i = 0u8;
        for y in r.y..r.bottom() {
            let row = &img[y * stride + r.x * 4..][..r.w * 4];
            for x in 0..r.w {
                let c = px(row, x);
                if c != last {
                    let mut slot = (c.wrapping_mul(0x9E37_79B1) >> (32 - TABLE_BITS)) as usize;
                    loop {
                        if self.gens[slot] != self.gen {
                            if self.colors.len() == 256 {
                                return false;
                            }
                            self.gens[slot] = self.gen;
                            self.keys[slot] = c;
                            self.vals[slot] = self.colors.len() as u8;
                            self.colors.push(c);
                            break;
                        }
                        if self.keys[slot] == c {
                            break;
                        }
                        slot = (slot + 1) & (TABLE - 1);
                    }
                    last = c;
                    last_i = self.vals[slot];
                }
                self.idx.push(last_i);
            }
        }
        true
    }
}

pub fn put_rect(out: &mut Vec<u8>, r: Rect) {
    for v in [r.x, r.y, r.w, r.h] {
        out.extend_from_slice(&(v as u16).to_le_bytes());
    }
}

/// Une photo a très peu de pixels identiques à leur voisin ; un dégradé ou du texte lissé, beaucoup.
fn looks_photographic(img: &[u8], stride: usize, r: Rect) -> bool {
    if r.area() < 1024 || r.w < 16 || r.h < 16 {
        return false;
    }
    let mut same = 0usize;
    for y in r.y + 1..r.bottom() {
        let up = &img[(y - 1) * stride + r.x * 4..][..r.w * 4];
        let row = &img[y * stride + r.x * 4..][..r.w * 4];
        let mut left = px(row, 0);
        for x in 1..r.w {
            let c = px(row, x);
            same += (c == left || c == px(up, x)) as usize;
            left = c;
        }
    }
    same * 100 < r.area() * 35
}

#[derive(PartialEq, Eq, Debug)]
pub enum Outcome {
    Written,
    /// Contenu photographique : rien n'a été écrit, l'appelant choisit un codage avec perte.
    Photo,
}

/// Écrit l'opération la moins chère pour `r`. Avec `lossless`, ne renvoie jamais `Photo`.
pub fn encode(s: &mut Scratch, img: &[u8], stride: usize, r: Rect, lossless: bool, out: &mut Vec<u8>) -> Outcome {
    if s.build(img, stride, r) {
        let n = s.colors.len();
        if n == 1 {
            out.push(op::SOLID);
            put_rect(out, r);
            out.extend_from_slice(&s.colors[0].to_le_bytes()[..3]);
            return Outcome::Written;
        }
        let bits = match n {
            0..=2 => 1usize,
            3..=4 => 2,
            5..=16 => 4,
            _ => 8,
        };
        out.push(op::PALETTE);
        put_rect(out, r);
        out.push(bits as u8);
        out.push((n - 1) as u8);
        for c in &s.colors {
            out.extend_from_slice(&c.to_le_bytes()[..3]);
        }
        if bits == 8 {
            out.extend_from_slice(&s.idx);
        } else {
            for row in s.idx.chunks_exact(r.w) {
                for c in row.chunks(8 / bits) {
                    out.push(c.iter().enumerate().fold(0u8, |b, (i, v)| b | v << (i * bits)));
                }
            }
        }
        return Outcome::Written;
    }
    if !lossless && looks_photographic(img, stride, r) {
        return Outcome::Photo;
    }
    out.push(op::RGB);
    put_rect(out, r);
    encode_rgb(img, stride, r, out);
    Outcome::Written
}

/// Trois plans (V, B-V, R-V), chaque ligne étant codée par différence avec celle du dessus.
fn encode_rgb(img: &[u8], stride: usize, r: Rect, out: &mut Vec<u8>) {
    let start = out.len();
    let area = r.area();
    out.resize(start + area * 3, 0);
    let (g, rest) = out[start..].split_at_mut(area);
    let (b, rr) = rest.split_at_mut(area);
    for y in 0..r.h {
        let cur = &img[(r.y + y) * stride + r.x * 4..][..r.w * 4];
        let span = y * r.w..(y + 1) * r.w;
        let (g, b, rr) = (&mut g[span.clone()], &mut b[span.clone()], &mut rr[span]);
        if y == 0 {
            let mut p = [0u8; 3];
            for x in 0..r.w {
                let c = &cur[x * 4..x * 4 + 4];
                let v = [c[1], c[0].wrapping_sub(c[1]), c[2].wrapping_sub(c[1])];
                g[x] = v[0].wrapping_sub(p[0]);
                b[x] = v[1].wrapping_sub(p[1]);
                rr[x] = v[2].wrapping_sub(p[2]);
                p = v;
            }
        } else {
            let up = &img[(r.y + y - 1) * stride + r.x * 4..][..r.w * 4];
            for ((((c, u), g), b), rr) in cur.chunks_exact(4).zip(up.chunks_exact(4)).zip(g).zip(b).zip(rr) {
                let dg = c[1].wrapping_sub(u[1]);
                *g = dg;
                *b = c[0].wrapping_sub(u[0]).wrapping_sub(dg);
                *rr = c[2].wrapping_sub(u[2]).wrapping_sub(dg);
            }
        }
    }
}

pub fn fill(fb: &mut [u8], stride: usize, r: Rect, c: [u8; 4]) {
    for y in r.y..r.bottom() {
        for p in fb[y * stride + r.x * 4..][..r.w * 4].chunks_exact_mut(4) {
            p.copy_from_slice(&c);
        }
    }
}

pub fn palette_payload(r: Rect, bits: usize) -> usize {
    (r.w * bits).div_ceil(8) * r.h
}

/// `data` doit contenir exactement `palette_payload(r, bits)` octets.
pub fn decode_palette(fb: &mut [u8], stride: usize, r: Rect, bits: usize, pal: &[[u8; 4]; 256], data: &[u8]) {
    let line = (r.w * bits).div_ceil(8);
    let mask = ((1u16 << bits) - 1) as u8;
    let per = 8 / bits;
    for (y, src) in data.chunks_exact(line).enumerate() {
        let dst = &mut fb[(r.y + y) * stride + r.x * 4..][..r.w * 4];
        if bits == 8 {
            for (p, i) in dst.chunks_exact_mut(4).zip(src) {
                p.copy_from_slice(&pal[*i as usize]);
            }
        } else {
            for (group, byte) in dst.chunks_mut(4 * per).zip(src) {
                let mut b = *byte;
                for p in group.chunks_exact_mut(4) {
                    p.copy_from_slice(&pal[(b & mask) as usize]);
                    b >>= bits;
                }
            }
        }
    }
}

/// `data` doit contenir exactement `r.area() * 3` octets.
pub fn decode_rgb(fb: &mut [u8], stride: usize, r: Rect, data: &[u8]) {
    let area = r.area();
    let (g, rest) = data.split_at(area);
    let (b, rr) = rest.split_at(area);
    for y in 0..r.h {
        let span = y * r.w..(y + 1) * r.w;
        let (g, b, rr) = (&g[span.clone()], &b[span.clone()], &rr[span]);
        let at = (r.y + y) * stride + r.x * 4;
        if y == 0 {
            let mut p = [0u8; 3];
            for (x, d) in fb[at..at + r.w * 4].chunks_exact_mut(4).enumerate() {
                p = [p[0].wrapping_add(g[x]), p[1].wrapping_add(b[x]), p[2].wrapping_add(rr[x])];
                d.copy_from_slice(&[p[1].wrapping_add(p[0]), p[0], p[2].wrapping_add(p[0]), 255]);
            }
        } else {
            let (above, cur) = fb.split_at_mut(at);
            let up = &above[at - stride..][..r.w * 4];
            for ((((d, u), g), b), rr) in cur[..r.w * 4].chunks_exact_mut(4).zip(up.chunks_exact(4)).zip(g).zip(b).zip(rr) {
                d[0] = u[0].wrapping_add(*b).wrapping_add(*g);
                d[1] = u[1].wrapping_add(*g);
                d[2] = u[2].wrapping_add(*rr).wrapping_add(*g);
                d[3] = 255;
            }
        }
    }
}
