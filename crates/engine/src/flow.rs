//! Contrôle de débit de l'image.
//!
//! Règle : ne jamais laisser une file d'attente se former sur le réseau. Tant que le client n'a pas
//! accusé réception de ce qui est en route, on n'encode rien ; les changements s'accumulent dans
//! l'écran lui-même, et l'image suivante montre directement l'état le plus récent.

use std::collections::VecDeque;
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use vifdesk_core::codec::{EncodeParams, Refine};
use vifdesk_core::proto::{Quality, Settings};

#[derive(Default)]
struct Inner {
    stop: bool,
    display: usize,
    settings: Settings,
    inflight: VecDeque<(u32, usize, Instant)>,
    bytes: usize,
    limit: usize,
    frames: usize,
    acked_bytes: u64,
    last_latency: Duration,
}

#[derive(Default)]
pub struct Flow {
    inner: Mutex<Inner>,
    cv: Condvar,
}

#[derive(PartialEq, Eq, Debug)]
pub enum Credit {
    Ready,
    Blocked,
    Stop,
}

impl Flow {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn stop(&self) {
        self.lock().stop = true;
        self.cv.notify_all();
    }

    pub fn set_settings(&self, s: Settings) {
        self.lock().settings = s;
        self.cv.notify_all();
    }

    pub fn set_display(&self, n: usize) {
        self.lock().display = n;
        self.cv.notify_all();
    }

    pub fn view(&self) -> (usize, Settings) {
        let i = self.lock();
        (i.display, i.settings)
    }

    pub fn sent(&self, seq: u32, bytes: usize) {
        let mut i = self.lock();
        i.inflight.push_back((seq, bytes, Instant::now()));
        i.bytes += bytes;
    }

    pub fn ack(&self, seq: u32) {
        let mut i = self.lock();
        while let Some(&(s, n, t)) = i.inflight.front() {
            // Comparaison circulaire : le compteur peut repasser par zéro.
            if seq.wrapping_sub(s) > u32::MAX / 2 {
                break;
            }
            i.inflight.pop_front();
            i.bytes -= n;
            i.acked_bytes += n as u64;
            i.last_latency = t.elapsed();
        }
        self.cv.notify_all();
    }

    /// Attend le droit d'envoyer une image, au plus `max`.
    pub fn wait(&self, max: Duration) -> Credit {
        let deadline = Instant::now() + max;
        let mut i = self.lock();
        loop {
            if i.stop {
                return Credit::Stop;
            }
            // Une image est toujours permise à vide, même si elle dépasse la limite à elle seule.
            if i.inflight.is_empty() || (i.bytes < i.limit && i.inflight.len() < i.frames) {
                return Credit::Ready;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Credit::Blocked;
            }
            i = self.cv.wait_timeout(i, left).unwrap_or_else(|e| e.into_inner()).0;
        }
    }

    fn set_limits(&self, bytes: usize, frames: usize) {
        let mut i = self.lock();
        i.limit = bytes;
        i.frames = frames;
    }

    fn acked(&self) -> (u64, Duration) {
        let i = self.lock();
        (i.acked_bytes, i.last_latency)
    }
}

/// État du réseau vu par QUIC.
pub struct Path {
    pub rtt: Duration,
    pub min_rtt: Duration,
    pub cwnd: u64,
}

/// Règle la quantité de données en route et la qualité selon l'état de la liaison.
pub struct Rate {
    scale: f64,
    last_cut: Instant,
    window_start: Instant,
    blocked: Duration,
    acked_at_start: u64,
    quality: f64,
    video_kbps: f64,
    limit: usize,
}

impl Rate {
    pub fn new() -> Self {
        let now = Instant::now();
        Self {
            scale: 1.0,
            last_cut: now,
            window_start: now,
            blocked: Duration::ZERO,
            acked_at_start: 0,
            quality: 75.0,
            video_kbps: 6000.0,
            limit: 128 * 1024,
        }
    }

    pub fn blocked(&mut self, d: Duration) {
        self.blocked += d;
    }

    /// À appeler avant chaque image.
    pub fn update(&mut self, flow: &Flow, path: &Path, fps: u8) {
        let now = Instant::now();
        // Un aller-retour nettement plus long que le minimum trahit une file d'attente en chemin.
        let queue = path.rtt.saturating_sub(path.min_rtt);
        let tolerated = Duration::from_millis(25).max(path.min_rtt / 2);
        if queue > tolerated {
            if now - self.last_cut > path.rtt.max(Duration::from_millis(20)) {
                self.scale = (self.scale * 0.8).max(0.15);
                self.last_cut = now;
            }
        } else {
            self.scale = (self.scale * 1.02).min(1.0);
        }
        self.limit = ((path.cwnd as f64 * self.scale) as usize).clamp(12 * 1024, 8 << 20);
        let frames = 3 + (path.rtt.as_secs_f64() * fps as f64).ceil() as usize;
        flow.set_limits(self.limit, frames.min(30));

        let span = now - self.window_start;
        if span >= Duration::from_millis(400) {
            let ratio = self.blocked.as_secs_f64() / span.as_secs_f64();
            let (acked, _) = flow.acked();
            let kbps = (acked - self.acked_at_start) as f64 * 8.0 / 1000.0 / span.as_secs_f64();
            if ratio > 0.25 {
                self.quality = (self.quality - 10.0).max(30.0);
                // Liaison saturée : ce qui est effectivement passé est la capacité.
                self.video_kbps = (kbps * 0.8).clamp(400.0, self.video_kbps);
            } else if ratio < 0.05 {
                self.quality = (self.quality + 4.0).min(85.0);
                self.video_kbps = (self.video_kbps * 1.1).min(20_000.0);
            }
            self.window_start = now;
            self.blocked = Duration::ZERO;
            self.acked_at_start = acked;
        }
    }

    pub fn params(&self, q: Quality, pixels: usize) -> EncodeParams {
        // Environ 10 Mb/s suffisent à une vidéo 1080p60 nette.
        let mbps = pixels as f64 / (1920.0 * 1080.0);
        let budget = (self.limit / 8000).clamp(4, 256);
        let auto = EncodeParams {
            jpeg_quality: self.quality as u8,
            video_kbps: self.video_kbps.min(10_000.0 * mbps.max(0.2)) as u32,
            allow_video: true,
            refine: Refine::Lossless,
            refine_budget: budget,
            waited_ms: 0,
        };
        match q {
            Quality::Auto => auto,
            Quality::Speed => EncodeParams {
                jpeg_quality: auto.jpeg_quality.min(55),
                video_kbps: (auto.video_kbps / 2).max(400),
                refine: Refine::High,
                ..auto
            },
            Quality::Sharp => EncodeParams { jpeg_quality: 92, video_kbps: auto.video_kbps * 2, ..auto },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LAN: Path = Path { rtt: Duration::from_millis(1), min_rtt: Duration::from_millis(1), cwnd: 128 * 1024 };

    #[test]
    fn jamais_plus_que_la_limite_en_route() {
        let f = Flow::default();
        Rate::new().update(&f, &LAN, 60);
        assert_eq!(f.wait(Duration::ZERO), Credit::Ready);
        f.sent(1, 10 << 20);
        assert_eq!(f.wait(Duration::from_millis(5)), Credit::Blocked);
        f.ack(1);
        assert_eq!(f.wait(Duration::ZERO), Credit::Ready);
        f.stop();
        assert_eq!(f.wait(Duration::ZERO), Credit::Stop);
    }

    #[test]
    fn accuse_reception_groupe_et_circulaire() {
        let f = Flow::default();
        for s in [u32::MAX - 1, u32::MAX, 0, 1] {
            f.sent(s, 100);
        }
        f.ack(0);
        assert_eq!(f.lock().inflight.len(), 1);
        // Un vieil accusé ne libère rien.
        f.ack(u32::MAX);
        assert_eq!(f.lock().bytes, 100);
    }

    #[test]
    fn reduit_quand_une_file_se_forme() {
        let (f, mut r) = (Flow::default(), Rate::new());
        r.update(&f, &LAN, 60);
        let before = r.limit;
        std::thread::sleep(Duration::from_millis(210));
        r.update(&f, &Path { rtt: Duration::from_millis(200), ..LAN }, 60);
        assert!(r.limit < before);
    }
}
