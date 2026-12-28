//! Codec d'écran hybride.
//!
//! L'écran est découpé en tuiles de 64x64. Seules les tuiles modifiées sont transmises, chacune
//! avec la représentation la moins chère :
//!
//! * défilement : une copie de rectangle, quelques octets ;
//! * interface et texte : palette ou différences, sans perte, dans un flux zstd persistant dont
//!   l'historique couvre les images précédentes ;
//! * photo : JPEG, puis affinage sans perte dès que la zone se stabilise ;
//! * vidéo : H.264 limité au rectangle animé.
//!
//! Pixels : 32 bits par pixel, ordre mémoire B, G, R, X.

mod decoder;
mod encoder;
mod h264;
pub mod hardware;
mod scroll;
mod tile;

pub use decoder::{Decoded, Decoder};
pub use encoder::{EncodeParams, Encoder, EncoderStats, FrameRef, Half, Refine};

pub const TILE: usize = 64;
/// Bornes acceptées par le décodeur : un hôte malveillant ne doit pas pouvoir épuiser la mémoire.
pub const MAX_DIM: usize = 16384;
pub const MAX_PIXELS: usize = 64 << 20;

pub(crate) const HEADER_LEN: usize = 4 + 8 + 4 + 4;
pub(crate) const ZSTD_WINDOW_LOG: u32 = 22;

pub(crate) mod op {
    pub const RESIZE: u8 = 0;
    pub const COPY: u8 = 1;
    pub const SOLID: u8 = 2;
    pub const PALETTE: u8 = 3;
    pub const RGB: u8 = 4;
    pub const JPEG: u8 = 5;
    pub const H264: u8 = 6;
    /// Réglages d'une bande vidéo : début d'un flux, demi-définition.
    pub const FRESH: u8 = 1;
    pub const HALF: u8 = 2;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Rect {
    pub x: usize,
    pub y: usize,
    pub w: usize,
    pub h: usize,
}

impl Rect {
    pub const fn new(x: usize, y: usize, w: usize, h: usize) -> Self {
        Self { x, y, w, h }
    }
    pub fn right(&self) -> usize {
        self.x + self.w
    }
    pub fn bottom(&self) -> usize {
        self.y + self.h
    }
    pub fn area(&self) -> usize {
        self.w * self.h
    }
    pub fn is_empty(&self) -> bool {
        self.w == 0 || self.h == 0
    }
    pub fn clip(&self, w: usize, h: usize) -> Rect {
        let x = self.x.min(w);
        let y = self.y.min(h);
        Rect::new(x, y, self.right().min(w) - x, self.bottom().min(h) - y)
    }
    pub fn union(&self, o: &Rect) -> Rect {
        if self.is_empty() {
            return *o;
        }
        if o.is_empty() {
            return *self;
        }
        let x = self.x.min(o.x);
        let y = self.y.min(o.y);
        Rect::new(x, y, self.right().max(o.right()) - x, self.bottom().max(o.bottom()) - y)
    }
    /// Élargi de `n` de chaque côté, sans dépasser l'origine.
    pub fn grow(&self, n: usize) -> Rect {
        let (x, y) = (self.x.saturating_sub(n), self.y.saturating_sub(n));
        Rect::new(x, y, self.right() + n - x, self.bottom() + n - y)
    }
    pub fn contains(&self, o: &Rect) -> bool {
        o.x >= self.x && o.y >= self.y && o.right() <= self.right() && o.bottom() <= self.bottom()
    }
}

/// Copie un rectangle à l'intérieur d'une même image. L'encodeur et le décodeur utilisent cette
/// même fonction : leurs deux images restent identiques même si source et destination se chevauchent.
pub(crate) fn copy_rect(fb: &mut [u8], width: usize, dst: Rect, src_x: usize, src_y: usize) {
    let stride = width * 4;
    let n = dst.w * 4;
    let mut row = |i: usize| {
        let s = (src_y + i) * stride + src_x * 4;
        let d = (dst.y + i) * stride + dst.x * 4;
        fb.copy_within(s..s + n, d);
    };
    if dst.y > src_y {
        (0..dst.h).rev().for_each(&mut row);
    } else {
        (0..dst.h).for_each(&mut row);
    }
}

#[cfg(test)]
mod tests;
