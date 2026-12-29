//! Affichage de l'écran distant : une texture mise à jour par zones, dessinée par la carte graphique.

use anyhow::{anyhow, Result};
use egui_glow::glow::{self, HasContext};
use vifdesk_engine::client::Update;
use vifdesk_engine::core::codec::Rect;

pub struct Quad {
    program: glow::Program,
    vao: glow::VertexArray,
    tex: glow::Texture,
    place: Option<glow::UniformLocation>,
    size: (usize, usize),
    /// Plus grand côté d'image que gère la carte graphique.
    pub max_side: u32,
}

/// Position de l'image dans la fenêtre, en pixels réels.
#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub struct Placement {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl Placement {
    /// Centre l'image dans la place donnée par son coin et sa taille. Elle n'est agrandie que si `grow` : un agrandissement la rend
    /// floue.
    pub fn fit(img: (usize, usize), corner: (f64, f64), room: (f64, f64), grow: bool) -> Self {
        if img.0 == 0 || img.1 == 0 {
            return Self::default();
        }
        let s = (room.0 / img.0 as f64).min(room.1 / img.1 as f64);
        let s = if grow { s } else { s.min(1.0) };
        let (w, h) = ((img.0 as f64 * s).round(), (img.1 as f64 * s).round());
        Self { x: corner.0 + ((room.0 - w) / 2.0).floor(), y: corner.1 + ((room.1 - h) / 2.0).floor(), w, h }
    }

    /// Position normalisée (0 à 65535), ramenée au bord si le pointeur est dans la marge.
    pub fn normalize(&self, x: f64, y: f64) -> Option<(u16, u16)> {
        if self.w < 2.0 || self.h < 2.0 {
            return None;
        }
        let n = |v: f64, size: f64| (v.clamp(0.0, size - 1.0) / (size - 1.0) * 65535.0).round() as u16;
        Some((n(x - self.x, self.w), n(y - self.y, self.h)))
    }

    pub fn to_window(self, x: u16, y: u16) -> (f64, f64) {
        (self.x + x as f64 / 65535.0 * self.w, self.y + y as f64 / 65535.0 * self.h)
    }
}

const VERTEX: &str = "
uniform vec4 place;
out vec2 uv;
void main() {
    vec2 p = vec2(float(gl_VertexID & 1), float(gl_VertexID >> 1));
    uv = p;
    gl_Position = vec4(place.xy + p * place.zw, 0.0, 1.0);
}";

// Les octets arrivent dans l'ordre B, G, R : l'échange coûte moins ici que sur le processeur.
const FRAGMENT: &str = "
precision mediump float;
uniform sampler2D img;
in vec2 uv;
out vec4 color;
void main() { color = vec4(texture(img, uv).bgr, 1.0); }";

impl Quad {
    pub fn new(gl: &glow::Context) -> Result<Self> {
        // SAFETY: le contexte est courant ; tous les objets créés sont vérifiés.
        unsafe {
            let es = gl.version().is_embedded;
            let header = if es { "#version 300 es\n" } else { "#version 140\n" };
            let program = gl.create_program().map_err(|e| anyhow!(e))?;
            for (kind, src) in [(glow::VERTEX_SHADER, VERTEX), (glow::FRAGMENT_SHADER, FRAGMENT)] {
                let s = gl.create_shader(kind).map_err(|e| anyhow!(e))?;
                // `precision` n'existe en GLSL 1.40 que par compatibilité : on la retire hors ES.
                let src = if es { src.to_owned() } else { src.replace("precision mediump float;", "") };
                gl.shader_source(s, &format!("{header}{src}"));
                gl.compile_shader(s);
                if !gl.get_shader_compile_status(s) {
                    return Err(anyhow!("shader : {}", gl.get_shader_info_log(s)));
                }
                gl.attach_shader(program, s);
                gl.delete_shader(s);
            }
            gl.link_program(program);
            if !gl.get_program_link_status(program) {
                return Err(anyhow!("shader : {}", gl.get_program_info_log(program)));
            }
            let tex = gl.create_texture().map_err(|e| anyhow!(e))?;
            let vao = gl.create_vertex_array().map_err(|e| anyhow!(e))?;
            let place = gl.get_uniform_location(program, "place");
            let max_side = gl.get_parameter_i32(glow::MAX_TEXTURE_SIZE).max(0) as u32;
            Ok(Self { program, vao, tex, place, size: (0, 0), max_side })
        }
    }

    pub fn upload(&mut self, gl: &glow::Context, size: (usize, usize), pixels: &[u8], up: Update) {
        let (w, h) = size;
        if w == 0 || h == 0 {
            return;
        }
        // SAFETY: les rectangles viennent du décodeur, qui les a vérifiés ; ils sont en plus rognés ici.
        unsafe {
            gl.bind_texture(glow::TEXTURE_2D, Some(self.tex));
            gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 4);
            if self.size != size || up.resized {
                self.size = size;
                for (k, v) in [
                    (glow::TEXTURE_MIN_FILTER, glow::LINEAR),
                    (glow::TEXTURE_MAG_FILTER, glow::LINEAR),
                    (glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE),
                    (glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE),
                ] {
                    gl.tex_parameter_i32(glow::TEXTURE_2D, k, v as i32);
                }
                let data = glow::PixelUnpackData::Slice(Some(pixels));
                let (fmt, ty) = (glow::RGBA, glow::UNSIGNED_BYTE);
                gl.tex_image_2d(glow::TEXTURE_2D, 0, glow::RGBA8 as i32, w as i32, h as i32, 0, fmt, ty, data);
            } else {
                gl.pixel_store_i32(glow::UNPACK_ROW_LENGTH, w as i32);
                for r in merge(up.dirty) {
                    let r = r.clip(w, h);
                    if r.is_empty() {
                        continue;
                    }
                    let start = (r.y * w + r.x) * 4;
                    let end = ((r.bottom() - 1) * w + r.right()) * 4;
                    let data = glow::PixelUnpackData::Slice(Some(&pixels[start..end]));
                    gl.tex_sub_image_2d(
                        glow::TEXTURE_2D,
                        0,
                        r.x as i32,
                        r.y as i32,
                        r.w as i32,
                        r.h as i32,
                        glow::RGBA,
                        glow::UNSIGNED_BYTE,
                        data,
                    );
                }
                gl.pixel_store_i32(glow::UNPACK_ROW_LENGTH, 0);
            }
            gl.bind_texture(glow::TEXTURE_2D, None);
        }
    }

    pub fn draw(&self, gl: &glow::Context, p: Placement, win: (u32, u32)) {
        let (ww, wh) = (win.0 as f32, win.1 as f32);
        // SAFETY: contexte courant, objets créés dans `new`.
        unsafe {
            gl.disable(glow::BLEND);
            gl.disable(glow::CULL_FACE);
            gl.disable(glow::DEPTH_TEST);
            gl.use_program(Some(self.program));
            gl.bind_vertex_array(Some(self.vao));
            gl.active_texture(glow::TEXTURE0);
            gl.bind_texture(glow::TEXTURE_2D, Some(self.tex));
            // OpenGL compte les ordonnées depuis le bas.
            gl.uniform_4_f32(
                self.place.as_ref(),
                p.x as f32 / ww * 2.0 - 1.0,
                1.0 - p.y as f32 / wh * 2.0,
                p.w as f32 / ww * 2.0,
                -(p.h as f32) / wh * 2.0,
            );
            gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
            gl.bind_vertex_array(None);
        }
    }
}

/// Beaucoup de petits envois coûtent plus cher qu'un seul grand.
fn merge(rects: Vec<Rect>) -> Vec<Rect> {
    if rects.len() <= 48 {
        return rects;
    }
    vec![rects.iter().fold(Rect::new(0, 0, 0, 0), |a, r| a.union(r))]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placement() {
        let p = Placement::fit((1920, 1080), (0.0, 0.0), (1920.0, 1200.0), false);
        assert_eq!(p, Placement { x: 0.0, y: 60.0, w: 1920.0, h: 1080.0 });
        assert_eq!(p.normalize(0.0, 60.0), Some((0, 0)));
        assert_eq!(p.normalize(1919.0, 1139.0), Some((65535, 65535)));
        assert_eq!(p.normalize(5000.0, 0.0), Some((65535, 0)));
        assert_eq!(Placement::fit((800, 600), (0.0, 0.0), (1600.0, 1200.0), false).w, 800.0);
        assert_eq!(Placement::fit((800, 600), (0.0, 0.0), (1600.0, 1200.0), true).w, 1600.0);
        assert_eq!(Placement::fit((0, 0), (0.0, 0.0), (10.0, 10.0), true).normalize(1.0, 1.0), None);
    }
}
