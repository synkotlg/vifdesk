//! Quantité de données que la connexion laisse en route.
//!
//! Les algorithmes usuels ne conviennent pas à l'image d'un écran. Cubic divise l'envoi à chaque paquet
//! perdu : sur un Wi-Fi ordinaire, quelques pertes par seconde suffisent à étouffer l'image. BBR se met
//! en pause périodiquement pour mesurer le délai, ce qui se voit. Ici, le signal de saturation est
//! l'allongement du trajet, c'est-à-dire une file d'attente qui se forme ; les pertes ne comptent que si
//! elles sont nombreuses.
//!
//! Un trajet qui s'allonge peut aussi venir du Wi-Fi ou du trafic d'un autre. On vérifie donc l'effet de
//! chaque réduction : si le trajet reste aussi long et que le débit baisse, elle n'a servi à rien. Elle est
//! alors annulée, et cet allongement devient toléré. Si le débit ne baisse pas, la file était bien la nôtre.
//!
//! Cette surveillance, faite tour par tour, ne voit pas une file qui se remplit en cours de route : un défilement ou un
//! affinage remplit la box en un quart de seconde, et le premier paquet de chaque tour est passé avant. [`Gauge`] mesure donc
//! en plus le débit d'arrivée, et plafonne aussitôt ce qui est en route.

use quinn::congestion::{Controller, ControllerFactory};
use quinn_proto::RttEstimator;
use std::any::Any;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

const INITIAL: u64 = 128 * 1024;
const MAX: u64 = 16 << 20;
/// Au-delà de cette part de paquets perdus, la liaison est saturée ou mauvaise : on réduit.
const LOSS_LIMIT: f64 = 0.05;
/// Allongement que l'on finit par tolérer quand il ne vient pas de nous.
const MAX_SLACK: Duration = Duration::from_millis(80);
/// Tours chargés observés avant de réduire, puis avant de juger l'effet.
const ROUNDS: u8 = 3;
/// Durée après laquelle le plus court trajet connu est oublié, car la route a pu changer.
const MEMORY: Duration = Duration::from_secs(10);

pub struct Factory;

impl ControllerFactory for Factory {
    fn build(self: Arc<Self>, now: Instant, mtu: u16) -> Box<dyn Controller> {
        Box::new(Calm::new(now, mtu))
    }
}

/// Bilan d'un tour, soit à peu près un aller-retour.
#[derive(Clone, Default)]
struct Round {
    packets: u32,
    acked: u64,
    lost: u64,
    shortest: Option<Duration>,
}

/// Réduction dont on attend l'effet.
#[derive(Clone)]
struct Trial {
    window: u64,
    trip: Duration,
    /// Octets reçus par seconde avant la réduction.
    rate: f64,
    ratio: f64,
}

/// Tours chargés en cours d'observation.
#[derive(Clone)]
struct Watch {
    shortest: Duration,
    rounds: u8,
    acked: u64,
    since: Instant,
}

impl Watch {
    fn new(since: Instant) -> Self {
        Self { shortest: Duration::MAX, rounds: 0, acked: 0, since }
    }
}

/// Envois de fichiers en cours dans ce programme.
static SENDING: AtomicUsize = AtomicUsize::new(0);

/// À garder pendant l'envoi d'un fichier : le plafond de `Gauge` ne s'applique plus, seule la fenêtre règle le débit.
///
/// Un envoi continu laisse à la fenêtre le temps de se régler. Le plafond, lui, se tromperait sur un Wi-Fi irrégulier : quand c'est
/// lui qui limite le débit, toute attente semble venir de nous, et il se resserre pour rien (mesuré : 20 % plus lent).
pub struct Bulk(());

impl Bulk {
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        SENDING.fetch_add(1, Ordering::Relaxed);
        Self(())
    }
}

impl Drop for Bulk {
    fn drop(&mut self) {
        SENDING.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Attente que l'on accepte de créer sur la liaison.
const QUEUE: f64 = 0.020;
/// Durée sur laquelle se mesure le débit d'arrivée : au moins, et au plus.
const SPAN: (Duration, Duration) = (Duration::from_millis(12), Duration::from_millis(40));
/// Mémoire du meilleur débit d'arrivée, comptée seulement quand la liaison est chargée.
const BEST: Duration = Duration::from_millis(200);

/// Débit réel de la liaison, et plafond de ce qui est en route quand une file d'attente apparaît.
///
/// L'attente d'un paquet s'explique par ce qui le précédait, au débit de la liaison. Ce qui dépasse cette explication est de
/// l'irrégularité (Wi-Fi), que réduire l'envoi ne ferait pas disparaître : elle s'ajoute au plafond.
#[derive(Clone)]
struct Gauge {
    /// Octets en route, et ce qu'ils étaient au départ de chaque paquet récent.
    flight: u64,
    sent: VecDeque<(Instant, u64)>,
    /// Arrivées depuis que des données se suivent sans trou : heure et total reçu.
    seen: VecDeque<(Instant, u64)>,
    total: u64,
    /// Meilleur débit de la période en cours et de la précédente, en octets par seconde.
    best: [f64; 2],
    loaded: Duration,
    /// Irrégularité habituelle, en secondes, et celle de la période en cours : somme et durée.
    shake: f64,
    stray: (f64, f64),
    cap: Option<u64>,
    /// Tours passés sous le plafond sans que l'attente cède.
    vain: u8,
    /// Dernier paquet arrivé dans la série en cours : heure d'envoi et nombre de paquets de la série.
    batch: Option<(Instant, u32)>,
    last: Option<Instant>,
    judged: Instant,
}

impl Gauge {
    fn new(now: Instant) -> Self {
        Self {
            flight: 0,
            sent: VecDeque::new(),
            seen: VecDeque::new(),
            total: 0,
            best: [0.0; 2],
            loaded: Duration::ZERO,
            shake: 0.0,
            stray: (0.0, 0.0),
            cap: None,
            vain: 0,
            batch: None,
            last: None,
            judged: now,
        }
    }

    fn sent(&mut self, now: Instant, bytes: u64) {
        self.sent.push_back((now, self.flight));
        if self.sent.len() > 4096 {
            self.sent.pop_front();
        }
        self.flight += bytes;
    }

    fn arrived(&mut self, sent: Instant, bytes: u64) {
        self.total += bytes;
        let (at, n) = self.batch.unwrap_or((sent, 0));
        self.batch = Some((at.max(sent), n + 1));
    }

    /// Une série d'accusés est lue. `base` : plus court trajet connu. `flight` : octets encore en route.
    fn update(&mut self, now: Instant, base: Duration, slack: Duration, flight: u64, floor: u64) {
        let Some((sent, packets)) = self.batch.take() else { return };
        self.flight = flight;
        while self.sent.front().is_some_and(|(at, _)| *at < sent) {
            self.sent.pop_front();
        }
        let ahead = self.sent.front().map_or(0, |(_, n)| *n) as f64;
        let trip = now.saturating_duration_since(sent);
        let extra = trip.saturating_sub(base).as_secs_f64();
        let since = self.last.replace(now).map_or(Duration::ZERO, |t| now - t);

        self.seen.push_back((now, self.total));
        while self.seen.get(1).is_some_and(|(at, _)| now - *at >= SPAN.1) {
            self.seen.pop_front();
        }
        let (from, had) = self.seen[0];
        let rate = if now - from >= SPAN.0 { (self.total - had) as f64 / (now - from).as_secs_f64() } else { 0.0 };
        self.best[0] = self.best[0].max(rate);
        let best = self.best[0].max(self.best[1]);
        if extra > QUEUE / 2.0 {
            // Une liaison plus lente qu'avant ne se voit que chargée : c'est là que l'ancien débit s'oublie.
            let took = since.min(SPAN.1);
            self.loaded += took;
            // Un paquet seul peut attendre son accusé 25 ms : il ne dit rien de l'irrégularité.
            if packets > 1 && best > 0.0 {
                self.stray.0 += (extra - ahead / best).max(0.0) * took.as_secs_f64();
                self.stray.1 += took.as_secs_f64();
            }
            if self.loaded > BEST {
                self.loaded = Duration::ZERO;
                let (sum, time) = std::mem::take(&mut self.stray);
                // Quand le débit vient de tomber, l'ancien n'explique plus l'attente : elle est à nous, pas au Wi-Fi.
                if time > 0.0 && self.best[0] > self.best[1] * 0.75 {
                    self.shake += (sum / time - self.shake) * 0.5;
                }
                self.best = [rate, self.best[0]];
            }
        }
        if flight <= floor / 5 {
            // Plus rien ne suit : le trou jusqu'aux prochaines données ne compterait pas comme un débit.
            self.seen.clear();
        }
        if best <= 0.0 {
            return;
        }
        let free = QUEUE + self.shake.max(slack.as_secs_f64()).min(MAX_SLACK.as_secs_f64());
        // Une attente aussi longue ne laisse pas de doute : la liaison vient de ralentir, ce qui arrive en ce moment est ce qu'elle vaut.
        let best = if extra > 3.0 * free && rate > 0.0 { rate.min(best) } else { best };
        let room = ((best * (base.as_secs_f64() + free)) as u64).max(floor);
        let turn = now - self.judged >= trip;
        if extra > free {
            self.cap = Some(room);
            // Ce qui est parti avant le plafond doit d'abord s'écouler.
            if turn && ahead <= room as f64 * 1.2 {
                self.judged = now;
                self.vain = self.vain.saturating_add(1);
                if self.vain >= 2 * ROUNDS {
                    // Le plafond n'y fait rien : cette attente vient d'ailleurs.
                    self.shake = extra.min(MAX_SLACK.as_secs_f64());
                    self.vain = 0;
                }
            }
        } else if turn {
            self.judged = now;
            self.vain = 0;
            // La liaison a pu s'améliorer : le plafond remonte peu à peu, tant qu'il sert.
            self.cap = self.cap.map(|c| if flight * 2 > c { c + c / 10 } else { c });
        }
    }
}

#[derive(Clone)]
struct Calm {
    gauge: Gauge,
    window: u64,
    mtu: u64,
    /// Départ : la fenêtre double tant qu'aucune limite n'est trouvée.
    start: bool,
    /// Plus court trajet de la période en cours et de la précédente.
    base: [Option<Duration>; 2],
    base_since: Instant,
    round_since: Instant,
    round: Round,
    recent: Watch,
    trial: Option<Trial>,
    /// Allongement reconnu comme étranger à notre envoi.
    slack: Duration,
    /// Octets reçus et perdus, avec oubli progressif.
    seen: (f64, f64),
}

impl Calm {
    fn allowed(&self, bulk: bool) -> u64 {
        self.gauge.cap.filter(|_| !bulk).map_or(self.window, |c| c.min(self.window))
    }

    fn new(now: Instant, mtu: u16) -> Self {
        Self {
            gauge: Gauge::new(now),
            window: INITIAL,
            mtu: mtu as u64,
            start: true,
            base: [None; 2],
            base_since: now,
            round_since: now,
            round: Round::default(),
            recent: Watch::new(now),
            trial: None,
            slack: Duration::ZERO,
            seen: (0.0, 0.0),
        }
    }

    fn floor(&self) -> u64 {
        10 * self.mtu
    }

    fn shortest(&self) -> Option<Duration> {
        self.base.into_iter().flatten().min()
    }

    /// Ajuste la fenêtre après un tour chargé, d'après son plus court trajet.
    fn judge(&mut self, now: Instant, trip: Duration, base: Duration) {
        let wanted = base + Duration::from_millis(12).max(base / 4).max(self.slack);
        if self.start && trip > wanted {
            self.start = false;
        }
        self.recent.shortest = self.recent.shortest.min(trip);
        self.recent.rounds += 1;
        let (best, rounds) = (self.recent.shortest, self.recent.rounds);
        let rate = self.recent.acked as f64 / (now - self.recent.since).as_secs_f64().max(1e-6);
        if let Some(t) = &self.trial {
            if rounds >= ROUNDS {
                // Une file d'attente à nous aurait raccourci d'autant que la fenêtre, sans perte de débit.
                let half = (1.0 + t.ratio) / 2.0;
                if best > t.trip.mul_f64(half) && rate < t.rate * (1.0 + half) / 2.0 {
                    self.window = t.window;
                    self.slack = best.saturating_sub(base).min(MAX_SLACK);
                }
                self.trial = None;
                self.recent = Watch::new(now);
            }
        } else if best <= wanted {
            self.window += if self.start { self.window } else { (self.window / 10).max(2 * self.mtu) };
            if rounds >= ROUNDS {
                self.recent = Watch::new(now);
            }
        } else if rounds >= ROUNDS {
            let ratio = (wanted.as_secs_f64() / best.as_secs_f64()).max(0.6);
            self.trial = Some(Trial { window: self.window, trip: best, rate, ratio });
            self.window = (self.window as f64 * ratio) as u64;
            self.recent = Watch::new(now);
        }
    }

    fn end_round(&mut self, now: Instant) {
        let r = std::mem::take(&mut self.round);
        self.round_since = now;
        if let Some(s) = r.shortest {
            self.base[0] = Some(self.base[0].map_or(s, |b| b.min(s)));
        }
        let refresh = now - self.base_since > MEMORY;
        self.seen = (self.seen.0 * 0.85 + r.acked as f64, self.seen.1 * 0.85 + r.lost as f64);
        let loss = self.seen.1 / (self.seen.0 + self.seen.1).max(1.0);
        self.recent.acked += r.acked;
        // La fenêtre ne se juge que si elle sert vraiment.
        let used = (r.acked + r.lost) * 2 >= self.window;
        if r.lost > 2 * self.mtu && loss > LOSS_LIMIT {
            // Une perte massive montre la capacité réelle : ce qui est arrivé.
            let floor = if loss > 0.25 { self.window / 2 } else { self.window * 85 / 100 };
            self.window = r.acked.clamp(floor, self.window * 85 / 100);
            self.seen = (0.0, 0.0);
            self.start = false;
            self.trial = None;
            self.recent = Watch::new(now);
        } else if let (Some(s), Some(base), true) = (r.shortest, self.shortest(), used && r.packets >= 8) {
            self.judge(now, s, base);
        }
        if refresh {
            // Une file d'attente permanente finirait par passer pour le trajet normal : on la vide un instant.
            if let (Some(s), Some(base)) = (r.shortest, self.shortest()) {
                if s > base + self.slack {
                    self.window = (self.window as f64 * (base + self.slack).as_secs_f64() / s.as_secs_f64() * 0.9) as u64;
                }
            }
            self.base = [None, self.base[0]];
            self.base_since = now;
            self.slack = self.slack * 3 / 4;
        }
        self.window = self.window.clamp(self.floor(), MAX);
        if self.gauge.cap.is_some_and(|c| c >= self.window) {
            self.gauge.cap = None;
        }
    }

    fn acked(&mut self, now: Instant, sent: Instant, bytes: u64) {
        let trip = now.saturating_duration_since(sent);
        self.gauge.arrived(sent, bytes);
        self.round.packets += 1;
        self.round.acked += bytes;
        self.round.shortest = Some(self.round.shortest.map_or(trip, |s| s.min(trip)));
        if sent >= self.round_since {
            self.end_round(now);
        }
    }
}

impl Controller for Calm {
    fn on_sent(&mut self, now: Instant, bytes: u64, _last: u64) {
        self.gauge.sent(now, bytes);
    }

    fn on_end_acks(&mut self, now: Instant, in_flight: u64, _app_limited: bool, _largest: Option<u64>) {
        if let Some(base) = self.shortest() {
            self.gauge.update(now, base, self.slack, in_flight, self.floor());
        }
    }

    fn on_ack(&mut self, now: Instant, sent: Instant, bytes: u64, _app_limited: bool, _rtt: &RttEstimator) {
        self.acked(now, sent, bytes);
    }

    fn on_congestion_event(&mut self, now: Instant, _sent: Instant, persistent: bool, lost: u64) {
        self.round.lost += lost;
        if persistent {
            // Plus rien ne passait : on repart prudemment.
            self.window = (self.window / 2).max(self.floor());
            self.start = false;
            self.trial = None;
            self.round = Round::default();
            self.round_since = now;
        }
    }

    fn on_mtu_update(&mut self, mtu: u16) {
        self.mtu = mtu as u64;
        self.window = self.window.max(self.floor());
    }

    fn window(&self) -> u64 {
        self.allowed(SENDING.load(Ordering::Relaxed) > 0)
    }

    fn clone_box(&self) -> Box<dyn Controller> {
        Box::new(self.clone())
    }

    fn initial_window(&self) -> u64 {
        INITIAL
    }

    fn into_any(self: Box<Self>) -> Box<dyn Any> {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Fait passer `rounds` tours sur une liaison de `mbps` et `base` ms, avec une part de pertes
    /// régulières et une gigue de 0 à `jitter` ms. La box garde `BUFFER` secondes d'attente et jette le reste.
    /// La file se remplit et se vide avec un tour de retard sur la fenêtre.
    const BUFFER: f64 = 0.1;

    fn run(c: &mut Calm, now: &mut Instant, rounds: usize, [mbps, base, loss, jitter]: [f64; 4]) {
        let rate = mbps * 1e6 / 8.0;
        let (mut debt, mut seed) = (0.0, 7u64);
        let mut before = c.window;
        for _ in 0..rounds {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            // Ce qui arrive pendant ce tour est parti pendant le précédent.
            let packets = (before / 1200).max(1);
            let queue = (before as f64 / rate - base / 1000.0).clamp(0.0, BUFFER);
            before = c.window;
            let shake = jitter / 1000.0 * (seed >> 40) as f64 / (1u64 << 24) as f64;
            let trip = Duration::from_secs_f64(base / 1000.0 + queue + shake);
            *now += trip;
            for _ in 0..packets {
                debt += loss;
                if debt >= 1.0 {
                    debt -= 1.0;
                    c.round.lost += 1200;
                } else {
                    c.round.acked += 1200;
                    c.round.packets += 1;
                    c.round.shortest = Some(trip);
                }
            }
            c.end_round(*now);
        }
    }

    fn start(base: u64) -> (Calm, Instant) {
        let now = Instant::now();
        let mut c = Calm::new(now, 1200);
        // L'ouverture de la connexion a déjà mesuré le trajet à vide.
        c.base[0] = Some(Duration::from_millis(base));
        (c, now)
    }

    #[test]
    fn quelques_pertes_ne_reduisent_pas() {
        let (mut c, mut now) = start(20);
        run(&mut c, &mut now, 60, [50.0, 20.0, 0.02, 0.0]);
        // 50 Mb/s pendant 20 ms font 125 Ko.
        assert!((100_000..320_000).contains(&c.window), "{}", c.window);
    }

    #[test]
    fn la_file_d_attente_reste_courte() {
        let (mut c, mut now) = start(40);
        run(&mut c, &mut now, 30, [8.0, 40.0, 0.0, 0.0]);
        // Une minute d'envoi continu.
        let mut worst = 0.0f64;
        for _ in 0..1000 {
            run(&mut c, &mut now, 1, [8.0, 40.0, 0.0, 0.0]);
            let trip = c.window as f64 / 1e6 * 1000.0;
            assert!(trip > 25.0, "{trip} ms");
            worst = worst.max(trip);
        }
        assert!(worst < 80.0, "{worst} ms");
    }

    /// Envoi d'un gros fichier : la fenêtre vient de doubler, et le premier trajet observé date d'avant que la file
    /// soit pleine. L'attente qui suit ne doit pas passer pour celle d'un autre.
    #[test]
    fn un_depart_trop_rapide_se_corrige() {
        const LINK: [f64; 4] = [100.0, 20.0, 0.003, 4.0];
        for window in [800_000, 1_050_000, 1_400_000] {
            let (mut c, mut now) = start(20);
            c.window = 450_000;
            run(&mut c, &mut now, 1, LINK);
            c.window = window;
            run(&mut c, &mut now, 20, LINK);
            // 100 Mb/s pendant 20 ms font 250 Ko.
            assert!((250_000..600_000).contains(&c.window), "{window} : {}, {:?}", c.window, c.slack);
        }
    }

    #[test]
    fn la_gigue_ne_reduit_pas() {
        let (mut c, mut now) = start(6);
        run(&mut c, &mut now, 40, [25.0, 10.0, 0.02, 50.0]);
        let mut sum = 0;
        for _ in 0..200 {
            run(&mut c, &mut now, 1, [25.0, 10.0, 0.02, 50.0]);
            sum += c.window / 200;
        }
        // 25 Mb/s pendant 35 ms, le trajet moyen, font 110 Ko.
        assert!((70_000..260_000).contains(&sum), "{sum}");
    }

    /// Liaison imaginaire, paquet par paquet : débit en Mb/s selon l'heure, aller-retour à vide et irrégularité en ms. `load` dit
    /// combien d'octets l'application a à envoyer à chaque milliseconde. Rend l'attente de chaque paquet dans la file de la box, en ms,
    /// et le débit obtenu en Mb/s, une fois passée la première seconde.
    fn live(secs: u64, mbps: impl Fn(f64) -> f64, base: f64, shake: f64, mut load: impl FnMut(u64) -> u64) -> (Vec<f64>, f64, Calm) {
        const PACKET: u64 = 1200;
        let zero = Instant::now();
        let at = |ms: f64| zero + Duration::from_secs_f64(ms / 1000.0);
        let mut c = Calm::new(zero, PACKET as u16);
        c.base[0] = Some(Duration::from_secs_f64(base / 1000.0));
        let (mut todo, mut flight, mut free, mut last, mut seed) = (0u64, VecDeque::new(), 0.0f64, 0.0f64, 7u64);
        let (mut waits, mut got) = (Vec::new(), 0u64);
        for ms in 0..secs * 1000 {
            let now = ms as f64;
            let mut acked = false;
            while let Some((sent, _)) = flight.front().copied().filter(|(_, back): &(f64, f64)| *back <= now) {
                flight.pop_front();
                c.acked(at(now), at(sent), PACKET);
                got += if ms > 1000 { PACKET } else { 0 };
                acked = true;
            }
            if acked {
                c.on_end_acks(at(now), flight.len() as u64 * PACKET, false, None);
            }
            todo = (todo + load(ms)).min(4 << 20);
            while todo >= PACKET && (flight.len() as u64 + 1) * PACKET <= c.window() {
                todo -= PACKET;
                c.on_sent(at(now), PACKET, 0);
                let start = free.max(now);
                if ms > 1000 {
                    waits.push(start - now);
                }
                free = start + PACKET as f64 * 8.0 / 1000.0 / mbps(now);
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                last = last.max(free + base + shake * (seed >> 40) as f64 / (1u64 << 24) as f64);
                flight.push_back((now, last));
            }
        }
        waits.sort_by(f64::total_cmp);
        (waits, got as f64 * 8e-6 / (secs - 1) as f64, c)
    }

    fn high(waits: &[f64]) -> f64 {
        waits[waits.len() * 95 / 100]
    }

    /// Défilement par à-coups sur un envoi lent : 0,4 s près de la limite, avec de grandes images de temps en temps, puis un calme et
    /// l'affinage. Aucun de ces moments ne dure assez pour que la fenêtre s'ajuste d'elle-même.
    #[test]
    fn une_file_ne_se_forme_pas_en_cours_de_route() {
        let scroll = |ms: u64| match ms % 1000 {
            t @ 0..400 if t % 16 == 0 => 14_000 + if ms % 3000 == 160 { 110_000 } else { 0 },
            t @ 600..900 if t % 16 == 0 => 14_000,
            _ => 0,
        };
        let (waits, got, c) = live(20, |_| 8.0, 45.0, 5.0, scroll);
        assert!(high(&waits) < 45.0, "{} ms d'attente, plafond {:?}", high(&waits), c.gauge.cap);
        assert!(c.allowed(false) < c.window && c.allowed(true) == c.window, "un fichier n'est pas retenu par le plafond");
        assert!(got > 4.5, "{got} Mb/s");
    }

    /// La liaison perd presque tout son débit pendant deux secondes, quand quelqu'un d'autre s'en sert. Dix-huit liaisons plutôt
    /// qu'une : à quelques paquets près, le même creux donne une attente du simple au double.
    #[test]
    fn un_creux_se_rattrape() {
        let mut found = Vec::new();
        for low in [3.0, 5.0, 8.0] {
            for base in [15.0, 23.0, 40.0] {
                for shake in [3.0, 15.0] {
                    let dip = move |ms: f64| if ms % 6000.0 > 4000.0 { low } else { 50.0 };
                    let (waits, got, _) = live(30, dip, base, shake, |ms| if ms.is_multiple_of(16) { 25_000 } else { 0 });
                    assert!(got > 8.0, "{low} {base} {shake} : {got} Mb/s");
                    found.push(high(&waits));
                }
            }
        }
        let mean = found.iter().sum::<f64>() / found.len() as f64;
        assert!(mean < 50.0 && high(&found) < 80.0, "{mean} ms d'attente en moyenne : {found:?}");
    }

    /// Une vidéo qui demande 60 % d'un Wi-Fi plus ou moins rapide et irrégulier.
    #[test]
    fn une_video_garde_son_debit_sur_un_wifi_irregulier() {
        let mut found = Vec::new();
        for mbps in [15.0, 25.0, 40.0, 60.0, 100.0] {
            for shake in [10.0, 20.0, 30.0, 45.0, 60.0] {
                for base in [6.0, 18.0] {
                    let load = (mbps * 1200.0) as u64;
                    let (_, got, _) = live(12, |_| mbps, base, shake, |ms| if ms.is_multiple_of(16) { load } else { 0 });
                    found.push(got / (mbps * 0.6));
                }
            }
        }
        found.sort_by(f64::total_cmp);
        let mean = found.iter().sum::<f64>() / found.len() as f64;
        assert!(mean > 0.96 && found[5] > 0.9, "{mean} en moyenne : {found:.2?}");
    }

    /// Une vidéo de 12 Mb/s sur un Wi-Fi irrégulier : rien ne doit la retenir.
    #[test]
    fn un_wifi_irregulier_ne_bride_pas_l_image() {
        for (mbps, shake) in [(25.0, 30.0), (60.0, 60.0), (40.0, 12.0)] {
            let (_, got, c) = live(20, |_| mbps, 8.0, shake, |ms| if ms.is_multiple_of(16) { 25_000 } else { 0 });
            assert!(got > 11.8, "{mbps} Mb/s, gigue {shake} ms : {got} Mb/s, plafond {:?}, {}", c.gauge.cap, c.gauge.shake);
        }
    }

    /// Un gros fichier prend toute la liaison, sans longue file.
    #[test]
    fn un_envoi_continu_remplit_la_liaison() {
        for (mbps, base) in [(8.0, 45.0), (50.0, 20.0), (300.0, 12.0)] {
            let (waits, got, c) = live(20, |_| mbps, base, 2.0, |_| 1 << 20);
            assert!(got > mbps * 0.88, "{mbps} Mb/s : {got}, plafond {:?}, fenêtre {}", c.gauge.cap, c.window);
            assert!(high(&waits) < 60.0, "{mbps} Mb/s : {} ms d'attente", high(&waits));
        }
    }

    #[test]
    fn beaucoup_de_pertes_reduisent() {
        let (mut c, mut now) = start(20);
        run(&mut c, &mut now, 40, [1000.0, 20.0, 0.2, 0.0]);
        assert!(c.window < 2 * c.floor(), "{}", c.window);
    }
}
