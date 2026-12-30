//! Contrôle de débit de l'image.
//!
//! Règle : ne jamais laisser une file d'attente se former sur le réseau. Tant que le client n'a pas
//! accusé réception de ce qui est en route, on n'encode rien ; les changements s'accumulent dans
//! l'écran lui-même, et l'image suivante montre directement l'état le plus récent.

use std::collections::VecDeque;
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use vifdesk_core::codec::{EncodeParams, Half, Refine};
use vifdesk_core::proto::{Quality, Rights, Settings};

#[derive(Default)]
struct Inner {
    stop: bool,
    display: u8,
    settings: Settings,
    rights: Rights,
    inflight: VecDeque<(u32, usize, Instant)>,
    bytes: usize,
    limit: usize,
    frames: usize,
    acked_bytes: u64,
    last_latency: Duration,
}

impl Inner {
    fn heard(&self) -> bool {
        self.rights.sound && self.settings.sound
    }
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
    /// L'hôte ne montre plus son écran.
    Hidden,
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

    pub fn set_display(&self, n: u8) {
        self.lock().display = n;
        self.cv.notify_all();
    }

    pub fn set_rights(&self, r: Rights) {
        self.lock().rights = r;
        self.cv.notify_all();
    }

    /// Attend que l'écran soit montré. Faux à la fin de la session.
    pub fn shown(&self) -> bool {
        self.until(|i| i.rights.screen)
    }

    /// Attend que le client puisse et veuille entendre le poste. Faux à la fin de la session.
    pub fn heard(&self) -> bool {
        self.until(Inner::heard)
    }

    pub fn hears(&self) -> bool {
        let i = self.lock();
        !i.stop && i.heard()
    }

    /// Attend `max`, moins si la session finit.
    pub fn pause(&self, max: Duration) {
        drop(self.cv.wait_timeout_while(self.lock(), max, |i| !i.stop));
    }

    fn until(&self, ready: impl Fn(&Inner) -> bool) -> bool {
        self.cv.wait_while(self.lock(), |i| !i.stop && !ready(i)).is_ok_and(|i| !i.stop)
    }

    pub fn view(&self) -> (u8, Settings) {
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
            if !i.rights.screen {
                return Credit::Hidden;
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

/// Suit le temps d'encodage de la vidéo : si le processeur ne tient pas la cadence, elle passe en demi-définition.
pub struct Effort {
    /// Temps moyen d'une image, rapporté à celui dont elle dispose.
    load: f64,
    half: bool,
    since: Option<Instant>,
    /// Durée minimale en demi-définition ; elle double à chaque rechute, pour ne pas hésiter sans fin.
    hold: Duration,
}

impl Effort {
    pub fn new() -> Self {
        Self { load: 0.0, half: false, since: None, hold: Duration::from_secs(5) }
    }

    pub fn half(&self) -> bool {
        self.half
    }

    /// Une image de vidéo a été encodée à `now`, en `took`, pour un intervalle de `gap` entre deux images.
    pub fn video(&mut self, now: Instant, took: Duration, gap: Duration) {
        /// Au-delà, il ne reste plus assez de temps pour la capture et l'envoi.
        const TOO_SLOW: f64 = 0.7;
        /// L'image entière coûte environ deux fois plus : il faut de la marge pour y revenir.
        const EASY: f64 = 0.25;
        self.load = self.load * 0.95 + took.as_secs_f64() / gap.as_secs_f64() * 0.05;
        let since = *self.since.get_or_insert(now);
        if !self.half && self.load > TOO_SLOW {
            // Rester longtemps en pleine définition prouve que le poste a de nouveau de la marge.
            self.hold = if now - since < Duration::from_secs(60) { (self.hold * 2).min(Duration::from_secs(600)) } else { Duration::from_secs(10) };
            (self.half, self.since, self.load) = (true, Some(now), 0.5);
        } else if self.half && self.load < EASY && now - since > self.hold {
            (self.half, self.since, self.load) = (false, Some(now), 0.5);
        }
    }
}

/// État du réseau vu par QUIC.
pub struct Path {
    pub rtt: Duration,
    /// Quantité que la connexion accepte en route ; elle baisse dès qu'une file d'attente se forme.
    pub cwnd: u64,
}

/// Règle la quantité de données en route et la qualité selon l'état de la liaison.
pub struct Rate {
    window_start: Instant,
    blocked: Duration,
    acked_at_start: u64,
    quality: f64,
    video_kbps: f64,
    /// Débit vidéo qui a saturé la liaison. On ne s'en approche plus que doucement : y retomber fige l'image.
    ceiling: f64,
    limit: usize,
    /// Taille d'une image qui se verra vite.
    budget: usize,
}

impl Rate {
    pub fn new() -> Self {
        let now = Instant::now();
        Self {
            window_start: now,
            blocked: Duration::ZERO,
            acked_at_start: 0,
            quality: 75.0,
            video_kbps: 6000.0,
            ceiling: f64::INFINITY,
            limit: 128 * 1024,
            budget: usize::MAX,
        }
    }

    pub fn blocked(&mut self, d: Duration) {
        self.blocked += d;
    }

    /// À appeler avant chaque image.
    pub fn update(&mut self, flow: &Flow, path: &Path, fps: u8) {
        let now = Instant::now();
        self.limit = (path.cwnd as usize).clamp(12 * 1024, 8 << 20);
        // Ce que la liaison transmet en 12 ms : au-delà, l'image part en plusieurs fois.
        let rtt = path.rtt.as_secs_f64().max(0.001);
        self.budget = ((self.limit as f64 / rtt * 0.012) as usize).max(8 * 1024);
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
                // Un arrêt passager fausse cette mesure : jamais plus de la moitié en moins d'un coup.
                self.ceiling = self.video_kbps * 0.85;
                self.video_kbps = (kbps * 0.8).clamp((self.video_kbps / 2.0).max(400.0), self.video_kbps.max(400.0));
            } else if ratio < 0.05 {
                self.quality = (self.quality + 4.0).min(85.0);
                let step = if self.video_kbps * 1.1 > self.ceiling { 1.005 } else { 1.1 };
                self.video_kbps = (self.video_kbps * step).min(20_000.0);
                // Le plafond remonte peu à peu : la liaison a pu s'améliorer, environ du double en une minute.
                self.ceiling *= 1.005;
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
            half: Half::Auto,
            refine: Refine::Lossless,
            refine_budget: budget,
            waited_ms: 0,
            budget: self.budget,
            focus: (0, 0),
        };
        match q {
            Quality::Auto => auto,
            Quality::Speed => EncodeParams {
                jpeg_quality: auto.jpeg_quality.min(55),
                video_kbps: (auto.video_kbps / 2).max(400),
                half: Half::Always,
                refine: Refine::High,
                ..auto
            },
            Quality::Sharp => EncodeParams { jpeg_quality: 92, video_kbps: auto.video_kbps * 2, half: Half::Never, ..auto },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LAN: Path = Path { rtt: Duration::from_millis(1), cwnd: 128 * 1024 };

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

    /// Avance le réglage d'un pas de 400 ms, avec `kbps` reçus et une part `ratio` du temps passée à attendre.
    fn step(r: &mut Rate, f: &Flow, seq: &mut u32, kbps: f64, ratio: f64) {
        *seq += 1;
        f.sent(*seq, (kbps * 50.0) as usize);
        f.ack(*seq);
        r.window_start = Instant::now() - Duration::from_millis(400);
        r.blocked = Duration::from_millis((400.0 * ratio) as u64);
        r.update(f, &LAN, 60);
    }

    #[test]
    fn debit_prudent_apres_saturation() {
        let (mut r, f, mut seq) = (Rate::new(), Flow::default(), 0);
        for _ in 0..3 {
            step(&mut r, &f, &mut seq, 6000.0, 0.0);
        }
        let high = r.video_kbps;
        assert!(high > 7900.0);
        // Un arrêt où presque rien ne passe ne fait pas tomber le débit au plancher d'un coup.
        step(&mut r, &f, &mut seq, 100.0, 0.5);
        assert!((r.video_kbps - high / 2.0).abs() < 1.0);
        // Dix secondes plus tard, il est remonté sans retrouver le niveau qui a saturé la liaison.
        for _ in 0..25 {
            step(&mut r, &f, &mut seq, 6000.0, 0.0);
        }
        assert!((high * 0.75..high * 0.95).contains(&r.video_kbps), "{}", r.video_kbps);
        // Une liaison qui s'améliore finit par servir.
        for _ in 0..300 {
            step(&mut r, &f, &mut seq, 6000.0, 0.0);
        }
        assert!(r.video_kbps > high * 1.5);
        // Une vraie baisse est suivie en quelques pas.
        for _ in 0..6 {
            step(&mut r, &f, &mut seq, 600.0, 0.5);
        }
        assert!(r.video_kbps < 700.0, "{}", r.video_kbps);
    }

    #[test]
    fn demi_definition_si_le_processeur_ne_suit_pas() {
        let (gap, start) = (Duration::from_millis(16), Instant::now());
        let mut e = Effort::new();
        let mut now = start;
        let mut run = |e: &mut Effort, ms: u64, secs: u32| {
            let mut changes = 0;
            for _ in 0..secs * 60 {
                now += gap;
                let was = e.half();
                e.video(now, Duration::from_millis(ms), gap);
                changes += (was != e.half()) as u32;
            }
            changes
        };
        assert_eq!(run(&mut e, 7, 5), 0);
        assert_eq!(run(&mut e, 14, 2), 1);
        assert!(e.half());
        // Une charge moyenne ne suffit pas pour revenir ; une charge légère si, après un délai.
        assert_eq!(run(&mut e, 6, 60), 0);
        assert_eq!(run(&mut e, 2, 5), 1);
        assert!(!e.half());
        // Un poste toujours trop lent hésite de moins en moins.
        let mut changes = 0;
        for _ in 0..600 {
            let ms = if e.half() { 3 } else { 14 };
            changes += run(&mut e, ms, 1);
        }
        assert!(changes < 14, "{changes} changements en dix minutes");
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
    fn suit_la_fenetre_de_la_connexion() {
        let (f, mut r) = (Flow::default(), Rate::new());
        r.update(&f, &LAN, 60);
        let before = r.limit;
        r.update(&f, &Path { cwnd: 64 * 1024, ..LAN }, 60);
        assert!(r.limit < before);
    }
}
