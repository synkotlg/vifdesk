//! Fenêtre OpenGL et boucle d'événements, communes à toutes les fenêtres de Vifdesk. Rien n'est redessiné tant que rien ne change.
//!
//! La barre de titre et les bords sont les nôtres, pas ceux du système : dessin, déplacement, agrandissement et étirement se font ici.

use crate::theme::{self, Caption};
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
use winit::dpi::{LogicalPosition, LogicalSize, PhysicalPosition, PhysicalSize};
use winit::event::{ElementState, MouseButton, StartCause, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::raw_window_handle::HasWindowHandle;
use winit::window::{CursorIcon, Icon, ResizeDirection, Window, WindowId};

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

/// Largeur du bord qui étire la fenêtre.
const EDGE: f64 = 5.0;

/// Hauteur prise par la barre de titre. Il n'y en a pas en plein écran.
pub fn top(win: &Window) -> f64 {
    if win.fullscreen().is_some() { 0.0 } else { theme::BAR as f64 }
}

/// Place d'une image dans la fenêtre : coin, puis taille, en pixels. Le bord qui étire la fenêtre reste libre autour d'elle.
pub fn room(win: &Window) -> ((f64, f64), (f64, f64)) {
    let size = win.inner_size();
    let k = win.scale_factor();
    let edge = if win.fullscreen().is_some() || win.is_maximized() { 0.0 } else { (EDGE * k).round() };
    let top = (top(win) * k).round();
    ((edge, top), ((size.width as f64 - 2.0 * edge).max(0.0), (size.height as f64 - top - edge).max(0.0)))
}

/// Taille d'une fenêtre dont le contenu mesure `size`.
pub fn around(size: (f64, f64)) -> LogicalSize<f64> {
    LogicalSize::new(size.0, size.1 + theme::BAR as f64)
}

pub struct WindowSpec {
    pub title: String,
    /// Du contenu, sans la barre de titre.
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
    /// Nouveau titre de la fenêtre, s'il a changé.
    fn title(&mut self) -> Option<String> {
        None
    }
    /// Remet le curseur de la souris, quand elle quitte un bord de la fenêtre.
    fn cursor(&self, win: &Window) {
        win.set_cursor(CursorIcon::Default);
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
    let waker = Waker(el.create_proxy());
    let mut app = Shell { spec, view, waker, gfx: None, repaint_at: None, error: None, logo: None, size: PhysicalSize::default(), edge: None };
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
    logo: Option<egui::TextureHandle>,
    size: PhysicalSize<u32>,
    /// Bord de la fenêtre sous la souris.
    edge: Option<ResizeDirection>,
}

/// Bord sous `at`. Les coins sont plus larges que les côtés, pour être faciles à saisir.
fn edge(at: PhysicalPosition<f64>, size: PhysicalSize<u32>, scale: f64) -> Option<ResizeDirection> {
    use ResizeDirection::*;
    let (w, h) = (size.width as f64, size.height as f64);
    let near = |wide: f64| (at.x < wide, at.x >= w - wide, at.y < wide, at.y >= h - wide);
    let (left, right, up, down) = near(EDGE * scale);
    if !(left || right || up || down) {
        return None;
    }
    let (l, r, u, d) = near(3.0 * EDGE * scale);
    Some(match () {
        _ if l && u => NorthWest,
        _ if r && u => NorthEast,
        _ if l && d => SouthWest,
        _ if r && d => SouthEast,
        _ if left => West,
        _ if right => East,
        _ if up => North,
        _ => South,
    })
}

/// Barre de titre. Vrai pour fermer la fenêtre. Placée au-dessus de tout le reste, elle sert même quand les réglages sont ouverts.
///
/// L'invité peut s'en servir (voir `platform::guard`) : ne rien y mettre d'autre.
fn bar(ui: &mut egui::Ui, win: &Window, title: &str, logo: Option<&egui::TextureHandle>) -> bool {
    let mut close = false;
    let size = egui::vec2(ui.ctx().content_rect().width(), theme::BAR);
    egui::Area::new(egui::Id::unique("titre")).order(egui::Order::Tooltip).fixed_pos(egui::Pos2::ZERO).constrain(false).show(ui.ctx(), |ui| {
        let (rect, r) = ui.allocate_exact_size(size, egui::Sense::click_and_drag());
        ui.painter().rect_filled(rect, 0.0, theme::BG);
        let maximized = win.is_maximized();
        if r.double_clicked() {
            win.set_maximized(!maximized);
        } else if r.drag_started_by(egui::PointerButton::Primary) {
            if let Err(e) = win.drag_window() {
                log::debug!("déplacement : {e}");
            }
            // Le système tient la souris jusqu'au bout, et ne rend pas toujours le relâchement.
            ui.input_mut(|i| i.pointer = Default::default());
        } else if let (true, Some(at)) = (r.secondary_clicked(), r.interact_pointer_pos()) {
            win.show_window_menu(LogicalPosition::new(at.x, at.y));
        }
        ui.scope_builder(egui::UiBuilder::new().max_rect(rect).layout(egui::Layout::right_to_left(egui::Align::Center)), |ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            ui.add_space(2.0);
            close = theme::caption(ui, Caption::Close).clicked();
            if theme::caption(ui, if maximized { Caption::Restore } else { Caption::Maximize }).clicked() {
                win.set_maximized(!maximized);
            }
            if theme::caption(ui, Caption::Minimize).clicked() {
                win.set_minimized(true);
            }
            ui.add_space(8.0);
            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                ui.add_space(14.0);
                if let Some(logo) = logo {
                    ui.image((logo.id(), egui::vec2(20.0, 20.0)));
                    ui.add_space(9.0);
                }
                let text = theme::strong(title, 14.5);
                let text = if win.has_focus() { text } else { text.color(theme::MUTED) };
                ui.add(egui::Label::new(text).selectable(false).truncate());
            });
        });
        // Windows entoure lui-même la fenêtre.
        if cfg!(not(windows)) && !maximized {
            let all = ui.ctx().content_rect();
            let line = egui::Stroke::new(1.0, theme::LINE);
            ui.ctx().layer_painter(ui.layer_id()).rect_stroke(all, 0.0, line, egui::StrokeKind::Inside);
        }
    });
    close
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
            .with_inner_size(around(spec.size))
            .with_min_inner_size(around(spec.min))
            .with_decorations(false)
            .with_theme(Some(winit::window::Theme::Dark))
            .with_active(!spec.discreet)
            .with_window_icon(Icon::from_rgba(icon_rgba(64), 64, 64).ok())
            .with_visible(false);
        #[cfg(windows)]
        let attrs = {
            use winit::platform::windows::{Color, CornerPreference, WindowAttributesExtWindows};
            let [r, g, b, _] = theme::LINE.to_array();
            attrs.with_undecorated_shadow(true).with_corner_preference(CornerPreference::Round).with_border_color(Some(Color::from_rgb(r, g, b)))
        };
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
        let height = (theme::BAR as f64 * win.scale_factor()) as u32;
        #[cfg(windows)]
        vifdesk_engine::platform::guard::set_bar(height);
        #[cfg(target_os = "linux")]
        if spec.local_only {
            use winit::raw_window_handle::RawWindowHandle;
            let id = match handle {
                RawWindowHandle::Xlib(h) => h.window as u32,
                RawWindowHandle::Xcb(h) => h.window.get(),
                _ => anyhow::bail!("fenêtre d'un type inattendu"),
            };
            vifdesk_engine::platform::guard::protect(id, height)?;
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
                let image = egui::ColorImage::from_rgba_unmultiplied([64, 64], &icon_rgba(64));
                self.logo = Some(g.egui.egui_ctx.load_texture("logo", image, egui::TextureOptions::LINEAR));
                self.size = g.win.inner_size();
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
                if let Some(t) = view.title() {
                    g.win.set_title(&t);
                    self.spec.title = t;
                }
                let mut close = false;
                g.egui.run(&g.win, |ui| {
                    let top = top(&g.win) as f32;
                    if top > 0.0 {
                        close = bar(ui, &g.win, &self.spec.title, self.logo.as_ref());
                    }
                    let mut rest = ui.max_rect();
                    rest.min.y += top;
                    ui.scope_builder(egui::UiBuilder::new().max_rect(rest), |ui| view.ui(ui, &g.win));
                });
                if close {
                    return el.exit();
                }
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
                if let Some(d) = self.edge {
                    g.win.set_cursor(CursorIcon::from(d));
                }
                if view.done() {
                    el.exit();
                }
                return;
            }
            WindowEvent::Resized(size) => {
                self.size = *size;
                g.win.resize_surface(&g.surface, &g.ctx);
                g.win.request_redraw();
            }
            #[cfg(windows)]
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                vifdesk_engine::platform::guard::set_bar((theme::BAR as f64 * scale_factor) as u32);
            }
            WindowEvent::MouseInput { state: ElementState::Pressed, button: MouseButton::Left, .. } => {
                if let Some(d) = self.edge {
                    if let Err(e) = g.win.drag_resize_window(d) {
                        log::debug!("étirement : {e}");
                    }
                    return;
                }
            }
            _ => {}
        }
        let taken = self.view.event(&ev, &g.win);
        if let WindowEvent::CursorMoved { position, .. } = &ev {
            // Demander l'état de la fenêtre coûte un aller-retour sous X11 : seulement au bord.
            let now = edge(*position, self.size, g.win.scale_factor()).filter(|_| g.win.fullscreen().is_none() && !g.win.is_maximized());
            match now {
                Some(d) => g.win.set_cursor(CursorIcon::from(d)),
                None if self.edge.is_some() => self.view.cursor(&g.win),
                None => {}
            }
            self.edge = now;
        }
        if taken {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bords_et_coins() {
        let at = |x: f64, y: f64| edge(PhysicalPosition::new(x, y), PhysicalSize::new(900, 600), 1.0);
        assert_eq!(at(450.0, 300.0), None);
        assert_eq!(at(450.0, 20.0), None, "la barre de titre déplace");
        assert_eq!(at(0.0, 300.0), Some(ResizeDirection::West));
        assert_eq!(at(899.0, 300.0), Some(ResizeDirection::East));
        assert_eq!(at(450.0, 2.0), Some(ResizeDirection::North));
        assert_eq!(at(450.0, 598.0), Some(ResizeDirection::South));
        // Un coin se saisit aussi un peu à côté.
        assert_eq!(at(12.0, 1.0), Some(ResizeDirection::NorthWest));
        assert_eq!(at(897.0, 590.0), Some(ResizeDirection::SouthEast));
        assert_eq!(at(880.0, 15.0), None, "le bouton de fermeture reste accessible");
    }
}
