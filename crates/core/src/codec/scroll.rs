//! Détection du défilement vertical.
//!
//! On travaille par colonnes d'une tuile de large : une page qui défile est presque toujours
//! entourée d'éléments fixes (menu, barre de défilement), donc comparer des lignes entières de
//! l'écran ne donnerait rien.

use super::{Rect, TILE};
use rayon::prelude::*;
use std::collections::HashMap;

/// En dessous, une copie n'économise rien de sensible.
const MIN_RUN: usize = 16;

/// Colonne de tuiles contenant des changements, avec leur étendue verticale.
#[derive(Clone, Copy)]
pub struct Column {
    pub x: usize,
    pub w: usize,
    pub y0: usize,
    pub y1: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Copy {
    pub dst: Rect,
    pub src_y: usize,
}

fn hash_row(row: &[u8]) -> (u64, bool) {
    // Une ligne d'une seule couleur est égale à elle-même décalée d'un pixel.
    let uniform = row[4..] == row[..row.len() - 4];
    const K: u64 = 0xD6E8_FEB8_6659_FD93;
    // Quatre voies indépendantes : le processeur les calcule en même temps.
    let mut h = [K, !K, K.rotate_left(17), K.rotate_left(41)];
    let blocks = row.chunks_exact(32);
    let rest = blocks.remainder();
    for b in blocks {
        // Lecture par `as_chunks` : octet par octet, le compilateur produit un code dix fois plus lent.
        for (h, c) in h.iter_mut().zip(b.as_chunks::<8>().0) {
            *h = (*h ^ u64::from_le_bytes(*c)).wrapping_mul(K).rotate_left(29);
        }
    }
    let mut out = h.into_iter().fold(row.len() as u64, |a, h| (a ^ h).wrapping_mul(K).rotate_left(31));
    for p in rest.as_chunks::<4>().0 {
        out = (out ^ u32::from_le_bytes(*p) as u64).wrapping_mul(K).rotate_left(31);
    }
    (out ^ out >> 32, uniform)
}

/// Les clés sont déjà des empreintes : les hacher de nouveau ne servirait à rien.
#[derive(Default)]
struct AsIs(u64);

impl std::hash::Hasher for AsIs {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, _: &[u8]) {
        unreachable!("clés u64 uniquement")
    }
    fn write_u64(&mut self, v: u64) {
        self.0 = v;
    }
}

/// Empreintes de `WINDOW` lignes consécutives, sans les zones vides. Une ligne isolée de texte se
/// retrouve souvent à plusieurs endroits ; un groupe de lignes, rarement.
fn windows(rows: &[(u64, bool)]) -> impl Iterator<Item = (usize, u64)> + '_ {
    const WINDOW: usize = 8;
    rows.windows(WINDOW).enumerate().filter(|(_, w)| !w.iter().all(|r| r.1)).map(|(y, w)| {
        (y, w.iter().fold(0u64, |h, r| (h.rotate_left(9) ^ r.0).wrapping_mul(0xD6E8_FEB8_6659_FD93)))
    })
}

struct Hashed {
    col: Column,
    cur: Vec<(u64, bool)>,
    prev: Vec<(u64, bool)>,
}

/// Lit les deux images ligne par ligne, dans l'ordre de la mémoire : parcourir chaque colonne de haut
/// en bas sortirait du cache à chaque ligne.
fn hash_columns(src: &[u8], src_stride: usize, prev: &[u8], prev_stride: usize, cols: &[Column]) -> Vec<Hashed> {
    let Some(top) = cols.iter().map(|c| c.y0).min() else { return Vec::new() };
    let bottom = cols.iter().map(|c| c.y1).max().unwrap_or(top);
    let n = cols.len();
    let table = |img: &[u8], stride: usize| {
        let mut t = vec![(0u64, false); (bottom - top) * n];
        t.par_chunks_mut(n * 32).enumerate().for_each(|(band, rows)| {
            for (i, row) in rows.chunks_exact_mut(n).enumerate() {
                let line = &img[(top + band * 32 + i) * stride..];
                for (h, c) in row.iter_mut().zip(cols) {
                    *h = hash_row(&line[c.x * 4..][..c.w * 4]);
                }
            }
        });
        t
    };
    let (cur, prev) = rayon::join(|| table(src, src_stride), || table(prev, prev_stride));
    let pick = |t: &[(u64, bool)], i: usize, c: &Column| (c.y0..c.y1).map(|y| t[(y - top) * n + i]).collect();
    cols.iter().enumerate().map(|(i, c)| Hashed { col: *c, cur: pick(&cur, i, c), prev: pick(&prev, i, c) }).collect()
}

pub fn detect(src: &[u8], src_stride: usize, prev: &[u8], prev_stride: usize, cols: &[Column]) -> Vec<Copy> {
    let cols: Vec<Column> = cols.iter().copied().filter(|c| c.y1 - c.y0 >= 2 * MIN_RUN).collect();
    let hashed = hash_columns(src, src_stride, prev, prev_stride, &cols);

    // Vote : chaque groupe de lignes au contenu unique désigne le décalage qui l'a amené là.
    let mut votes: HashMap<isize, usize> = HashMap::new();
    let mut seen: HashMap<u64, Option<usize>, std::hash::BuildHasherDefault<AsIs>> = HashMap::default();
    let mut voters = 0;
    for c in &hashed {
        seen.clear();
        for (y, w) in windows(&c.prev) {
            seen.entry(w).and_modify(|e| *e = None).or_insert(Some(y));
        }
        for (y, w) in windows(&c.cur) {
            if let Some(Some(py)) = seen.get(&w) {
                voters += 1;
                *votes.entry(y as isize - *py as isize).or_default() += 1;
            }
        }
    }
    votes.remove(&0);
    let Some((&dy, &n)) = votes.iter().max_by_key(|(dy, n)| (**n, std::cmp::Reverse(dy.unsigned_abs()))) else {
        return Vec::new();
    };
    if n < MIN_RUN || n * 5 < voters {
        return Vec::new();
    }

    let mut out: Vec<Copy> = Vec::new();
    for c in &hashed {
        let Some((y0, y1)) = longest_run(c, dy) else { continue };
        let (y0, y1) = (c.col.y0 + y0, c.col.y0 + y1);
        // Les colonnes voisines qui défilent ensemble sont fusionnées en un seul rectangle.
        if let Some(last) = out.last_mut() {
            let (a, b) = (last.dst.y.max(y0), last.dst.bottom().min(y1));
            if last.dst.right() == c.col.x && b > a && (b - a) * 10 >= last.dst.h.max(y1 - y0) * 9 {
                last.dst = Rect::new(last.dst.x, a, last.dst.w + c.col.w, b - a);
                last.src_y = (a as isize - dy) as usize;
                continue;
            }
        }
        out.push(Copy { dst: Rect::new(c.col.x, y0, c.col.w, y1 - y0), src_y: (y0 as isize - dy) as usize });
    }
    debug_assert!(cols.iter().all(|c| c.w <= TILE));
    out
}

/// Plus longue suite de lignes expliquées par le décalage et contenant au moins une vraie modification.
fn longest_run(c: &Hashed, dy: isize) -> Option<(usize, usize)> {
    let n = c.cur.len();
    let mut best: Option<(usize, usize)> = None;
    let mut start = None;
    let mut useful = 0;
    for y in 0..=n {
        let sy = y as isize - dy;
        let hit = y < n && sy >= 0 && (sy as usize) < n && c.cur[y].0 == c.prev[sy as usize].0;
        if hit {
            start.get_or_insert(y);
            useful += (c.cur[y].0 != c.prev[y].0) as usize;
        } else if let Some(s) = start.take() {
            if y - s >= MIN_RUN && useful * 4 >= y - s && best.is_none_or(|(a, b)| y - s > b - a) {
                best = Some((s, y));
            }
            useful = 0;
        }
    }
    best
}
