//! Fenêtre OpenGL et boucle d'événements, communes à l'accueil et à la visionneuse. Rien n'est
//! redessiné tant que rien ne change.

use anyhow::{anyhow, ensure, Context, Result};
use egui_glow::glow::{self, HasContext};
use glutin::config::ConfigTemplateBuilder;
use glutin::context::{ContextApi, ContextAttributesBuilder, PossiblyCurrentContext};
use glutin::display::GetGlDisplay;
use glutin::prelude::*;
use glutin::surface::{Surface, SwapInterval, WindowSurface};
use glutin_winit::GlWindow;
use std::sync::Arc;
use std::time::{Duration, Instant};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalSize};
use winit::event::{StartCause, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::raw_window_handle::HasWindowHandle;
use winit::window::{Icon, Window, WindowId};

enum Ev {
    Wake,
    RepaintAfter(Duration),
}

/// Réveille la fenêtre depuis n'importe quel thread.
#[derive(Clone)]
pub struct Waker(EventLoopProxy<Ev>);

impl Waker {
    pub fn wake(&self) {
        let _ = self.0.send_event(Ev::Wake);
    }
}

pub struct WindowSpec {
    pub title: String,
    pub size: (f64, f64),
    pub min: (f64, f64),
    /// N'obéit qu'à la personne sur place, pas à l'invité qui contrôle ce poste.
    pub local_only: bool,
    /// Ouverte dans la barre des tâches.
    pub minimized: bool,
    /// Ouverte sans prendre le clavier à la fenêtre en cours.
    pub discreet: bool,
}

pub trait View {
    fn start(&mut self, ctx: &egui::Context, waker: Waker);
    /// Après [`Waker::wake`], même fenêtre réduite, quand rien n'est dessiné.
    fn woken(&mut self, _win: &Window) {}
    /// Vrai pour fermer la fenêtre, même réduite.
    fn done(&self) -> bool {
        false
    }
    /// Événement brut. `true` : traité, l'interface ne le verra pas.
    fn event(&mut self, _ev: &WindowEvent, _win: &Window) -> bool {
        false
    }
    /// Dessin sous l'interface.
    fn paint(&mut self, _gl: &glow::Context, _win: &Window) {}
    fn ui(&mut self, ui: &mut egui::Ui, win: &Window);
    /// Après l'interface : curseur, fermeture.
    fn after(&mut self, _win: &Window, _el: &ActiveEventLoop) {}
}

pub fn run(spec: WindowSpec, view: impl View) -> Result<()> {
    let mut el = EventLoop::<Ev>::with_user_event();
    #[cfg(windows)]
    if spec.local_only {
        use winit::platform::windows::EventLoopBuilderExtWindows;
        // SAFETY: winit appelle cette fonction sur chaque message dès que `GetMessage` l'a rendu.
        el.with_msg_hook(|m| unsafe { vifdesk_engine::platform::guard::ignores(m) });
    }
    let el = el.build().context("affichage graphique indisponible")?;
    let mut app = Shell { spec, view, waker: Waker(el.create_proxy()), gfx: None, repaint_at: None, error: None };
    el.run_app(&mut app)?;
    app.error.map_or(Ok(()), Err)
}

struct Gfx {
    // Ordre de destruction : l'interface et la surface avant le contexte, le contexte avant la fenêtre.
    egui: egui_glow::EguiGlow,
    gl: Arc<glow::Context>,
    surface: Surface<WindowSurface>,
    ctx: PossiblyCurrentContext,
    win: Window,
}

struct Shell<V> {
    spec: WindowSpec,
    view: V,
    waker: Waker,
    gfx: Option<Gfx>,
    repaint_at: Option<Instant>,
    error: Option<anyhow::Error>,
}

/// Icône dessinée par calcul : un V clair sur fond sombre.
pub fn icon_rgba(n: u32) -> Vec<u8> {
    let mut px = Vec::with_capacity((n * n * 4) as usize);
    for y in 0..n {
        for x in 0..n {
            let (u, v) = ((x as f32 + 0.5) / n as f32, (y as f32 + 0.5) / n as f32);
            let edge = |d: f32| (0.5 - d * n as f32).clamp(0.0, 1.0);
            // Carré arrondi.
            let q = ((u - 0.5).abs() - 0.28).max(0.0).hypot(((v - 0.5).abs() - 0.28).max(0.0)) - 0.2;
            // Distance au V : deux segments symétriques.
            let (a, b) = ((0.26f32, 0.30f32), (0.5f32, 0.72f32));
            let w = 0.5 - (u - 0.5).abs();
            let (dx, dy) = (b.0 - a.0, b.1 - a.1);
            let t = (((w - a.0) * dx + (v - a.1) * dy) / (dx * dx + dy * dy)).clamp(0.0, 1.0);
            let d = (w - a.0 - t * dx).hypot(v - a.1 - t * dy) - 0.075;
            let k = edge(d);
            let mix = |bg: f32, fg: f32| (bg + (fg - bg) * k) as u8;
            px.extend([mix(20.0, 198.0), mix(30.0, 240.0), mix(27.0, 92.0), (edge(q) * 255.0) as u8]);
        }
    }
    px
}

impl Gfx {
    fn new(el: &ActiveEventLoop, spec: &WindowSpec, waker: Waker) -> Result<Self> {
        let attrs = Window::default_attributes()
            .with_title(&spec.title)
            .with_inner_size(LogicalSize::new(spec.size.0, spec.size.1))
            .with_min_inner_size(LogicalSize::new(spec.min.0, spec.min.1))
            .with_theme(Some(winit::window::Theme::Dark))
            .with_active(!spec.discreet)
            .with_window_icon(Icon::from_rgba(icon_rgba(64), 64, 64).ok())
            .with_visible(false);
        let template = ConfigTemplateBuilder::new().with_depth_size(0).with_stencil_size(0).prefer_hardware_accelerated(None);
        let mut none = false;
        let (win, config) = glutin_winit::DisplayBuilder::new()
            .with_preference(glutin_winit::ApiPreference::FallbackEgl)
            .with_window_attributes(Some(attrs.clone()))
            .build(el, template, |mut c| {
                let first = c.next();
                none = first.is_none();
                first.expect("aucune configuration OpenGL")
            })
            .map_err(|e| anyhow!("OpenGL indisponible : {e}"))?;
        let win = match win {
            Some(w) => w,
            None => glutin_winit::finalize_window(el, attrs, &config)?,
        };
        let handle = win.window_handle()?.as_raw();
        #[cfg(target_os = "linux")]
        if spec.local_only {
            use winit::raw_window_handle::RawWindowHandle;
            let id = match handle {
                RawWindowHandle::Xlib(h) => h.window as u32,
                RawWindowHandle::Xcb(h) => h.window.get(),
                _ => anyhow::bail!("fenêtre d'un type inattendu"),
            };
            vifdesk_engine::platform::guard::protect(id)?;
        }
        let display = config.display();
        // SAFETY: la fenêtre vit plus longtemps que le contexte et la surface (ordre des champs).
        let (ctx, surface) = unsafe {
            let desktop = ContextAttributesBuilder::new().build(Some(handle));
            let es = ContextAttributesBuilder::new().with_context_api(ContextApi::Gles(None)).build(Some(handle));
            let ctx = display.create_context(&config, &desktop).or_else(|_| display.create_context(&config, &es))?;
            let surface = display.create_window_surface(&config, &win.build_surface_attributes(Default::default())?)?;
            (ctx.make_current(&surface)?, surface)
        };
        // On ne redessine qu'à l'arrivée d'une image : attendre la synchronisation verticale
        // n'ajouterait que de la latence.
        let _ = surface.set_swap_interval(&ctx, SwapInterval::DontWait);
        // SAFETY: le contexte est courant ; les adresses viennent du pilote.
        let gl = Arc::new(unsafe { glow::Context::from_loader_function_cstr(|s| display.get_proc_address(s)) });
        let v = gl.version();
        let needed = if v.is_embedded { (3, 0) } else { (3, 1) };
        ensure!(
            (v.major, v.minor) >= needed,
            "cet ordinateur ne fournit qu'OpenGL {}.{}, il faut au moins {}.{}.\n\nInstaller le pilote de la carte \
             graphique. Sur une machine virtuelle ou un bureau à distance, le partage sans fenêtre reste \
             possible : vifdesk password, puis vifdesk host.",
            v.major,
            v.minor,
            needed.0,
            needed.1
        );
        let egui = egui_glow::EguiGlow::new(el, gl.clone(), None, None, true);
        let w = waker.0;
        egui.egui_ctx.set_request_repaint_callback(move |i| drop(w.send_event(Ev::RepaintAfter(i.delay))));
        Ok(Self { egui, gl, surface, ctx, win })
    }
}

impl<V: View> ApplicationHandler<Ev> for Shell<V> {
    fn resumed(&mut self, el: &ActiveEventLoop) {
        if self.gfx.is_some() {
            return;
        }
        match Gfx::new(el, &self.spec, self.waker.clone()) {
            Ok(g) => {
                crate::theme::apply(&g.egui.egui_ctx);
                self.view.start(&g.egui.egui_ctx, self.waker.clone());
                g.win.set_visible(true);
                if self.spec.minimized {
                    g.win.set_minimized(true);
                }
                g.win.request_redraw();
                self.gfx = Some(g);
            }
            Err(e) => {
                self.error = Some(e);
                el.exit();
            }
        }
    }

    fn user_event(&mut self, el: &ActiveEventLoop, ev: Ev) {
        let Some(g) = &self.gfx else { return };
        match ev {
            Ev::Wake => {
                self.view.woken(&g.win);
                if self.view.done() {
                    return el.exit();
                }
                g.win.request_redraw();
            }
            Ev::RepaintAfter(d) if d.is_zero() => g.win.request_redraw(),
            Ev::RepaintAfter(d) => {
                if let Some(at) = Instant::now().checked_add(d) {
                    self.repaint_at = Some(self.repaint_at.map_or(at, |r| r.min(at)));
                }
            }
        }
    }

    fn new_events(&mut self, _: &ActiveEventLoop, cause: StartCause) {
        if let (StartCause::ResumeTimeReached { .. }, Some(g)) = (cause, &self.gfx) {
            self.repaint_at = None;
            g.win.request_redraw();
        }
    }

    fn about_to_wait(&mut self, el: &ActiveEventLoop) {
        el.set_control_flow(self.repaint_at.map_or(ControlFlow::Wait, ControlFlow::WaitUntil));
    }

    fn window_event(&mut self, el: &ActiveEventLoop, _: WindowId, ev: WindowEvent) {
        let Some(g) = &mut self.gfx else { return };
        match &ev {
            WindowEvent::CloseRequested => return el.exit(),
            WindowEvent::RedrawRequested => {
                let PhysicalSize { width, height } = g.win.inner_size();
                if width == 0 || height == 0 {
                    return;
                }
                let view = &mut self.view;
                g.egui.run(&g.win, |ui| view.ui(ui, &g.win));
                // SAFETY: contexte courant sur ce thread.
                unsafe {
                    g.gl.disable(glow::SCISSOR_TEST);
                    g.gl.viewport(0, 0, width as i32, height as i32);
                    let [r, gr, b, _] = crate::theme::BG.to_normalized_gamma_f32();
                    g.gl.clear_color(r, gr, b, 1.0);
                    g.gl.clear(glow::COLOR_BUFFER_BIT);
                }
                view.paint(&g.gl, &g.win);
                g.egui.paint(&g.win);
                if let Err(e) = g.surface.swap_buffers(&g.ctx) {
                    log::warn!("affichage : {e}");
                }
                view.after(&g.win, el);
                if view.done() {
                    el.exit();
                }
                return;
            }
            WindowEvent::Resized(_) => {
                g.win.resize_surface(&g.surface, &g.ctx);
                g.win.request_redraw();
            }
            _ => {}
        }
        if self.view.event(&ev, &g.win) {
            return;
        }
        if g.egui.on_window_event(&g.win, &ev).repaint {
            g.win.request_redraw();
        }
    }

    fn exiting(&mut self, _: &ActiveEventLoop) {
        if let Some(g) = &mut self.gfx {
            g.egui.destroy();
        }
    }
}
