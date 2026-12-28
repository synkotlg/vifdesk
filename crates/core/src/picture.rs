//! Image du presse-papiers : sans perte, transparence comprise.

use anyhow::{ensure, Context, Result};
use std::fmt;

/// Au-delà, l'image n'est pas partagée : 8K, avec de la marge.
const MAX_PIXELS: usize = 40 << 20;
/// Taille compressée acceptée.
pub const MAX_PACKED: usize = 64 << 20;
const LEVEL: i32 = 3;

#[derive(Clone, PartialEq, Eq)]
pub struct Picture {
    pub width: u32,
    pub height: u32,
    /// Rouge, vert, bleu, opacité.
    pub rgba: Vec<u8>,
}

impl fmt::Debug for Picture {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "image {}x{}", self.width, self.height)
    }
}

/// Octets par pixel et par ligne, si l'image est d'une taille acceptée.
fn sizes(width: u32, height: u32) -> Result<(usize, usize)> {
    let (w, h) = (width as usize, height as usize);
    ensure!(w > 0 && h > 0 && w.checked_mul(h).is_some_and(|n| n <= MAX_PIXELS), "image de {w}x{h} refusée");
    Ok((w * 4, w * h * 4))
}

impl Picture {
    /// Chaque octet est remplacé par son écart avec celui du dessus : un cinquième de moins à envoyer pour une photo ou un
    /// dégradé, et rien de perdu pour une fenêtre.
    pub fn pack(&self) -> Result<Vec<u8>> {
        let (row, len) = sizes(self.width, self.height)?;
        ensure!(self.rgba.len() == len, "image incohérente");
        let mut flat = self.rgba.clone();
        for ((out, now), above) in flat[row..].chunks_exact_mut(row).zip(self.rgba[row..].chunks_exact(row)).zip(self.rgba.chunks_exact(row)) {
            for ((o, n), a) in out.iter_mut().zip(now).zip(above) {
                *o = n.wrapping_sub(*a);
            }
        }
        let mut out = [self.width.to_le_bytes(), self.height.to_le_bytes()].concat();
        out.extend(zstd::bulk::compress(&flat, LEVEL)?);
        ensure!(out.len() <= MAX_PACKED, "image trop lourde");
        Ok(out)
    }

    pub fn unpack(data: &[u8]) -> Result<Self> {
        let (head, data) = data.split_first_chunk::<8>().context("image interrompue")?;
        let n = |i: usize| u32::from_le_bytes([head[i], head[i + 1], head[i + 2], head[i + 3]]);
        let (width, height) = (n(0), n(4));
        let (row, len) = sizes(width, height)?;
        let mut rgba = zstd::bulk::decompress(data, len)?;
        ensure!(rgba.len() == len, "image incohérente");
        for y in 1..height as usize {
            let (above, now) = rgba[(y - 1) * row..(y + 1) * row].split_at_mut(row);
            for (n, a) in now.iter_mut().zip(above) {
                *n = n.wrapping_add(*a);
            }
        }
        Ok(Self { width, height, rgba })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aller_retour() {
        for (width, height) in [(1, 1), (1, 9), (7, 1), (640, 480)] {
            let rgba = (0u32..width * height * 4).map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8).collect();
            let p = Picture { width, height, rgba };
            assert_eq!(Picture::unpack(&p.pack().unwrap()).unwrap(), p);
        }
    }

    #[test]
    fn image_hostile() {
        let good = Picture { width: 20, height: 10, rgba: vec![9; 800] }.pack().unwrap();
        for n in 0..good.len() {
            assert!(Picture::unpack(&good[..n]).is_err(), "coupée à {n}");
        }
        // Taille annoncée fausse, nulle ou démesurée.
        for (w, h) in [(20, 11), (20, 9), (0, 10), (20, 0), (u32::MAX, u32::MAX), (1 << 16, 1 << 16)] {
            let mut bad = good.clone();
            bad[..4].copy_from_slice(&u32::to_le_bytes(w));
            bad[4..8].copy_from_slice(&u32::to_le_bytes(h));
            assert!(Picture::unpack(&bad).is_err(), "{w}x{h}");
        }
        assert!(Picture { width: 20, height: 10, rgba: vec![0; 4] }.pack().is_err());
    }
}
