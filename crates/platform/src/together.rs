//! Tous les écrans en une seule image. Chacun garde sa propre capture, sur son propre thread : aucun système n'en propose
//! une qui attende plusieurs écrans à la fois.

use crate::{Capture, Display};
use anyhow::{Context, Result};
use std::sync::{mpsc, Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use vifdesk_core::codec::{FrameRef, Rect};

/// Attente d'un écran immobile : temps que peut prendre la fermeture.
const TICK: Duration = Duration::from_millis(100);
/// Ce qu'on laisse aux écrans pour donner tous leur première image.
const FIRST: Duration = Duration::from_millis(400);

/// Écran imaginaire qui couvre tous les autres.
pub fn whole(list: &[Display]) -> Option<Display> {
    let x = list.iter().map(|d| d.x).min()?;
    let y = list.iter().map(|d| d.y).min()?;
    let right = list.iter().map(|d| d.x + d.width as i32).max()?;
    let bottom = list.iter().map(|d| d.y + d.height as i32).max()?;
    Some(Display { name: "tous les écrans".into(), x, y, width: (right - x) as u32, height: (bottom - y) as u32, primary: false })
}

#[derive(Default)]
struct Scene {
    /// Noire là où il n'y a pas d'écran.
    image: Vec<u8>,
    dirty: Vec<Rect>,
    /// Écrans dont la dernière image n'a pas encore été prise. Ils attendent, et le système retient leurs changements.
    waiting: Vec<bool>,
    /// Un écran a rendu la main plus tôt que prévu : le curseur a changé.
    nudged: bool,
    changed: bool,
    failed: Option<anyhow::Error>,
    closing: bool,
}

#[derive(Default)]
struct Shared {
    scene: Mutex<Scene>,
    /// Quelque chose à montrer.
    news: Condvar,
    /// L'image vient d'être prise, ou la capture se ferme.
    taken: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Scene> {
        self.scene.lock().unwrap_or_else(|e| e.into_inner())
    }
}

pub struct Together {
    shared: Arc<Shared>,
    threads: Vec<JoinHandle<()>>,
    size: (usize, usize),
    method: &'static str,
    first: bool,
}

type Open = fn(&Display) -> Result<Box<dyn Capture>>;

impl Together {
    pub fn new(list: &[Display], open: Open) -> Result<Self> {
        let all = whole(list).context("aucun écran")?;
        let size = (all.width as usize, all.height as usize);
        let scene = Scene { image: vec![0; size.0 * size.1 * 4], waiting: vec![false; list.len()], ..Scene::default() };
        let shared = Arc::new(Shared { scene: Mutex::new(scene), ..Shared::default() });
        let mut me = Self { shared, threads: Vec::new(), size, method: "", first: true };
        let (tx, opened) = mpsc::channel();
        for (i, d) in list.iter().enumerate() {
            let (d, shared, tx) = (d.clone(), me.shared.clone(), tx.clone());
            let at = ((d.x - all.x) as usize, (d.y - all.y) as usize);
            let watch = move || {
                let mut cap = match open(&d) {
                    Ok(c) => c,
                    Err(e) => return drop(tx.send(Err(e.context(d.name)))),
                };
                let _ = tx.send(Ok(cap.method()));
                drop(tx);
                shared.watch(i, &mut *cap, at, size);
            };
            me.threads.push(std::thread::Builder::new().name("vifdesk-ecran".into()).spawn(watch)?);
        }
        drop(tx);
        for _ in list {
            // Une erreur abandonne `me`, qui arrête les autres.
            me.method = opened.recv().context("capture interrompue")??;
        }
        Ok(me)
    }
}

impl Shared {
    fn watch(&self, i: usize, cap: &mut dyn Capture, at: (usize, usize), size: (usize, usize)) {
        loop {
            let s = self.taken.wait_while(self.lock(), |s| !s.closing && s.waiting[i]).unwrap_or_else(|e| e.into_inner());
            if s.closing {
                return;
            }
            let changed = s.changed;
            drop(s);
            cap.changed(changed);
            let t = Instant::now();
            let r = cap.next(TICK, &mut |f| self.put(i, f, at, size));
            let mut s = self.lock();
            match r {
                Ok(false) if t.elapsed() < TICK => s.nudged = true,
                Ok(_) => continue,
                Err(e) => s.failed = Some(e),
            }
            let stop = s.failed.is_some();
            drop(s);
            self.news.notify_one();
            if stop {
                return;
            }
        }
    }

    fn put(&self, i: usize, f: &FrameRef, at: (usize, usize), size: (usize, usize)) {
        let row = size.0 * 4;
        let mut s = self.lock();
        for r in f.dirty {
            let r = r.clip(f.width, f.height);
            let to = Rect::new(r.x + at.0, r.y + at.1, r.w, r.h).clip(size.0, size.1);
            if to.is_empty() {
                continue;
            }
            for y in 0..to.h {
                let from = &f.data[(r.y + y) * f.stride + r.x * 4..][..to.w * 4];
                s.image[(to.y + y) * row + to.x * 4..][..to.w * 4].copy_from_slice(from);
            }
            s.dirty.push(to);
        }
        s.waiting[i] = true;
        drop(s);
        self.news.notify_one();
    }
}

impl Capture for Together {
    fn next(&mut self, timeout: Duration, f: &mut dyn FnMut(&FrameRef)) -> Result<bool> {
        let first = std::mem::take(&mut self.first);
        let quiet = |s: &mut Scene| s.failed.is_none() && !s.nudged && !s.waiting.contains(&true);
        // Au début, une image où il manque un écran montrerait un trou noir.
        let partial = |s: &mut Scene| s.failed.is_none() && s.waiting.contains(&false);
        let (max, wait): (_, &dyn Fn(&mut Scene) -> bool) = if first { (FIRST, &partial) } else { (timeout, &quiet) };
        let (mut s, _) = self.shared.news.wait_timeout_while(self.shared.lock(), max, wait).unwrap_or_else(|e| e.into_inner());
        if let Some(e) = s.failed.take() {
            return Err(e);
        }
        s.nudged = false;
        if !first && !s.waiting.contains(&true) {
            return Ok(false);
        }
        let mut dirty = std::mem::take(&mut s.dirty);
        let (width, height) = self.size;
        if first {
            dirty = vec![Rect::new(0, 0, width, height)];
        }
        crate::simplify(&mut dirty);
        // Les écrans attendent la fin de l'encodage : ce qui change d'ici là s'accumule dans le système.
        f(&FrameRef { data: &s.image, stride: width * 4, width, height, dirty: &dirty });
        s.waiting.fill(false);
        drop(s);
        self.shared.taken.notify_all();
        Ok(true)
    }

    fn changed(&mut self, yes: bool) {
        self.shared.lock().changed = yes;
    }

    fn method(&self) -> &'static str {
        self.method
    }
}

impl Drop for Together {
    fn drop(&mut self) {
        self.shared.lock().closing = true;
        self.shared.taken.notify_all();
        // Desktop Duplication n'existe qu'une fois par écran : la capture suivante doit trouver la place libre.
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering::Relaxed};

    /// Écran d'essai : uni, de la couleur `COLORS[x / 100]`, redessiné quand elle change.
    struct Fake {
        n: usize,
        size: (usize, usize),
        last: Option<u32>,
    }

    static COLORS: [AtomicU32; 2] = [AtomicU32::new(1), AtomicU32::new(2)];
    static OPEN: AtomicU32 = AtomicU32::new(0);
    const BROKEN: u32 = 99;

    impl Capture for Fake {
        fn next(&mut self, timeout: Duration, f: &mut dyn FnMut(&FrameRef)) -> Result<bool> {
            let end = Instant::now() + timeout;
            loop {
                let c = COLORS[self.n].load(Relaxed);
                anyhow::ensure!(c != BROKEN, "écran débranché");
                if self.last.replace(c) != Some(c) {
                    let (w, h) = self.size;
                    let data = c.to_le_bytes().repeat(w * h);
                    f(&FrameRef { data: &data, stride: w * 4, width: w, height: h, dirty: &[Rect::new(0, 0, w, h)] });
                    return Ok(true);
                }
                if Instant::now() >= end {
                    return Ok(false);
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        fn method(&self) -> &'static str {
            "essai"
        }
    }

    impl Drop for Fake {
        fn drop(&mut self) {
            OPEN.fetch_sub(1, Relaxed);
        }
    }

    fn open(d: &Display) -> Result<Box<dyn Capture>> {
        anyhow::ensure!(d.width > 0, "écran refusé");
        OPEN.fetch_add(1, Relaxed);
        Ok(Box::new(Fake { n: (d.x != 0) as usize, size: (d.width as usize, d.height as usize), last: None }))
    }

    fn display(x: i32, y: i32, width: u32, height: u32) -> Display {
        Display { name: "essai".into(), x, y, width, height, primary: x == 0 }
    }

    #[test]
    fn deux_ecrans() {
        // Le second est à gauche, plus bas : rien au-dessus de lui ni sous le premier.
        let list = [display(0, 0, 40, 20), display(-30, 10, 30, 20)];
        let all = whole(&list).unwrap();
        assert_eq!((all.x, all.y, all.width, all.height), (-30, 0, 70, 30));
        let mut cap = Together::new(&list, open).unwrap();
        let at = |f: &FrameRef, x: usize, y: usize| u32::from_le_bytes(f.data[y * f.stride + x * 4..][..4].try_into().unwrap());
        let mut seen = Vec::new();
        assert!(cap
            .next(Duration::ZERO, &mut |f| {
                assert_eq!((f.width, f.height, f.dirty), (70, 30, &[Rect::new(0, 0, 70, 30)][..]));
                seen = [(0, 0), (0, 10), (29, 29), (30, 0), (69, 19), (69, 20)].iter().map(|p| at(f, p.0, p.1)).collect();
            })
            .unwrap());
        assert_eq!(seen, [0, 2, 2, 1, 1, 0], "première image complète");
        assert!(!cap.next(Duration::from_millis(20), &mut |_| panic!("rien n'a changé")).unwrap());
        COLORS[1].store(7, Relaxed);
        let mut zones = Vec::new();
        assert!(cap.next(Duration::from_secs(5), &mut |f| { zones = f.dirty.to_vec(); seen = vec![at(f, 0, 10), at(f, 30, 0)] }).unwrap());
        assert_eq!((zones, seen), (vec![Rect::new(0, 10, 30, 20)], vec![7, 1]));
        COLORS[1].store(BROKEN, Relaxed);
        assert!(cap.next(Duration::from_secs(5), &mut |_| {}).is_err(), "un écran perdu fait rouvrir la capture");
        drop(cap);
        assert_eq!(OPEN.load(Relaxed), 0, "tout est fermé au retour");
        // Un écran refusé referme aussi les autres.
        assert!(Together::new(&[display(0, 0, 40, 20), display(40, 0, 0, 0)], open).is_err());
        assert_eq!(OPEN.load(Relaxed), 0);
    }
}
