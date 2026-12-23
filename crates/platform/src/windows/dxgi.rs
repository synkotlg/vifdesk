//! Desktop Duplication : l'image reste sur le GPU, seules les zones modifiées en redescendent, et
//! le thread dort tant que rien ne bouge.

use super::{ctx, origin};
use crate::{Capture, Display};
use anyhow::{bail, ensure, Context, Result};
use std::time::{Duration, Instant};
use vifdesk_core::codec::{FrameRef, Rect};
use windows::core::Interface;
use windows::Win32::Foundation::{HMODULE, POINT, RECT};
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;

pub struct DxgiCapture {
    ctx: ID3D11DeviceContext,
    dup: IDXGIOutputDuplication,
    staging: ID3D11Texture2D,
    w: usize,
    h: usize,
    first: bool,
    held: bool,
    rects: Vec<RECT>,
    moves: Vec<DXGI_OUTDUPL_MOVE_RECT>,
}

fn find_output(d: &Display) -> Result<(IDXGIAdapter1, IDXGIOutput1)> {
    // SAFETY: appels COM standard, tous les retours sont vérifiés.
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
        for i in 0.. {
            let Ok(adapter) = factory.EnumAdapters1(i) else { break };
            for j in 0.. {
                let Ok(out) = adapter.EnumOutputs(j) else { break };
                let desc = out.GetDesc()?;
                let r = desc.DesktopCoordinates;
                let o = origin(d);
                if desc.AttachedToDesktop.as_bool() && (r.left, r.top) == (o.x, o.y) {
                    ensure!(
                        matches!(desc.Rotation, DXGI_MODE_ROTATION_IDENTITY | DXGI_MODE_ROTATION_UNSPECIFIED),
                        "écran pivoté"
                    );
                    return Ok((adapter, out.cast()?));
                }
            }
        }
    }
    bail!("écran introuvable côté carte graphique")
}

impl DxgiCapture {
    pub fn new(d: &Display) -> Result<Self> {
        let (adapter, output) = find_output(d)?;
        let (mut dev, mut dc) = (None, None);
        // SAFETY: les pointeurs de sortie vivent pendant les appels ; les descriptions sont complètes.
        unsafe {
            ctx(
                D3D11CreateDevice(
                    &adapter,
                    D3D_DRIVER_TYPE_UNKNOWN,
                    HMODULE::default(),
                    D3D11_CREATE_DEVICE_FLAG(0),
                    None,
                    D3D11_SDK_VERSION,
                    Some(&mut dev),
                    None,
                    Some(&mut dc),
                ),
                "création du périphérique Direct3D 11",
            )?;
            let dev: ID3D11Device = dev.context("périphérique Direct3D absent")?;
            // Un jeu ou une vidéo qui occupe la carte graphique ne doit pas retarder la relecture.
            if let Ok(g) = dev.cast::<IDXGIDevice>() {
                let _ = g.SetGPUThreadPriority(7);
            }
            let dup = ctx(output.DuplicateOutput(&dev), "duplication de l'écran")?;
            let desc = dup.GetDesc();
            ensure!(desc.ModeDesc.Format == DXGI_FORMAT_B8G8R8A8_UNORM, "format d'écran {:?}", desc.ModeDesc.Format);
            let (w, h) = (desc.ModeDesc.Width, desc.ModeDesc.Height);
            ensure!((w, h) == (d.width, d.height), "taille d'écran incohérente");
            let tex = D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_STAGING,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                ..Default::default()
            };
            let mut staging = None;
            ctx(dev.CreateTexture2D(&tex, None, Some(&mut staging)), "texture de lecture")?;
            Ok(Self {
                ctx: dc.context("contexte Direct3D absent")?,
                dup,
                staging: staging.context("texture de lecture absente")?,
                w: w as usize,
                h: h as usize,
                first: true,
                held: false,
                rects: Vec::new(),
                moves: Vec::new(),
            })
        }
    }

    fn release(&mut self) {
        if std::mem::take(&mut self.held) {
            // SAFETY: une image est bien détenue.
            let _ = unsafe { self.dup.ReleaseFrame() };
        }
    }

    /// Zones modifiées depuis la dernière image, déplacements compris.
    unsafe fn dirty(&mut self, bytes: u32) -> Result<Vec<Rect>> {
        let all = vec![Rect::new(0, 0, self.w, self.h)];
        if bytes == 0 {
            return Ok(all);
        }
        self.moves.resize(bytes as usize / size_of::<DXGI_OUTDUPL_MOVE_RECT>() + 1, Default::default());
        self.rects.resize(bytes as usize / size_of::<RECT>() + 1, Default::default());
        let (mut nm, mut nr) = (0u32, 0u32);
        // SAFETY: les tailles annoncées sont celles des vecteurs.
        unsafe {
            let cap = (self.moves.len() * size_of::<DXGI_OUTDUPL_MOVE_RECT>()) as u32;
            self.dup.GetFrameMoveRects(cap, self.moves.as_mut_ptr(), &mut nm)?;
            let cap = (self.rects.len() * size_of::<RECT>()) as u32;
            self.dup.GetFrameDirtyRects(cap, self.rects.as_mut_ptr(), &mut nr)?;
        }
        let moves = &self.moves[..nm as usize / size_of::<DXGI_OUTDUPL_MOVE_RECT>()];
        let rects = &self.rects[..nr as usize / size_of::<RECT>()];
        let mut out: Vec<Rect> = moves
            .iter()
            .map(|m| m.DestinationRect)
            .chain(rects.iter().copied())
            .map(|r| {
                let (x, y) = (r.left.max(0) as usize, r.top.max(0) as usize);
                Rect::new(x, y, (r.right.max(0) as usize).saturating_sub(x), (r.bottom.max(0) as usize).saturating_sub(y))
                    .clip(self.w, self.h)
            })
            .filter(|r| !r.is_empty())
            .collect();
        crate::simplify(&mut out);
        Ok(out)
    }
}

impl Capture for DxgiCapture {
    fn next(&mut self, timeout: Duration, f: &mut dyn FnMut(&FrameRef)) -> Result<bool> {
        let deadline = Instant::now() + timeout;
        loop {
            self.release();
            let left = deadline.saturating_duration_since(Instant::now());
            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut res: Option<IDXGIResource> = None;
            // SAFETY: pointeurs de sortie locaux ; l'image acquise est rendue par `release`.
            unsafe {
                match self.dup.AcquireNextFrame(left.as_millis() as u32, &mut info, &mut res) {
                    Ok(()) => self.held = true,
                    Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(false),
                    Err(e) => return Err(e).context("duplication interrompue"),
                }
                if info.LastPresentTime == 0 && !self.first {
                    // Seul le curseur a bougé : on rend la main pour que sa forme soit relue.
                    return Ok(false);
                }
                let tex: ID3D11Texture2D = res.context("image absente")?.cast()?;
                let dirty = if self.first {
                    // La première image peut être noire si rien n'a encore été présenté : on relit
                    // l'écran entier jusqu'à en obtenir une vraie.
                    self.first = info.LastPresentTime == 0;
                    vec![Rect::new(0, 0, self.w, self.h)]
                } else {
                    self.dirty(info.TotalMetadataBufferSize)?
                };
                if dirty.is_empty() {
                    continue;
                }
                for r in &dirty {
                    let b = D3D11_BOX {
                        left: r.x as u32,
                        top: r.y as u32,
                        front: 0,
                        right: r.right() as u32,
                        bottom: r.bottom() as u32,
                        back: 1,
                    };
                    let at = POINT { x: r.x as i32, y: r.y as i32 };
                    self.ctx.CopySubresourceRegion(&self.staging, 0, at.x as u32, at.y as u32, 0, &tex, 0, Some(&b));
                }
                let mut map = D3D11_MAPPED_SUBRESOURCE::default();
                self.ctx.Map(&self.staging, 0, D3D11_MAP_READ, 0, Some(&mut map))?;
                let stride = map.RowPitch as usize;
                let len = stride * (self.h - 1) + self.w * 4;
                // SAFETY: Direct3D garantit `RowPitch * hauteur` octets lisibles jusqu'à Unmap.
                let data = std::slice::from_raw_parts(map.pData as *const u8, len);
                f(&FrameRef { data, stride, width: self.w, height: self.h, dirty: &dirty });
                self.ctx.Unmap(&self.staging, 0);
                return Ok(true);
            }
        }
    }

    fn method(&self) -> &'static str {
        "DXGI Desktop Duplication"
    }
}

impl Drop for DxgiCapture {
    fn drop(&mut self) {
        self.release();
    }
}
