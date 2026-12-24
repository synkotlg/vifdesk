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

use quinn::congestion::{Controller, ControllerFactory};
use quinn_proto::RttEstimator;
use std::any::Any;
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

#[derive(Clone)]
struct Calm {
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
    fn new(now: Instant, mtu: u16) -> Self {
        Self {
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
    }
}

impl Controller for Calm {
    fn on_ack(&mut self, now: Instant, sent: Instant, bytes: u64, _app_limited: bool, _rtt: &RttEstimator) {
        let trip = now.saturating_duration_since(sent);
        self.round.packets += 1;
        self.round.acked += bytes;
        self.round.shortest = Some(self.round.shortest.map_or(trip, |s| s.min(trip)));
        if sent >= self.round_since {
            self.end_round(now);
        }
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
        self.window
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

    #[test]
    fn beaucoup_de_pertes_reduisent() {
        let (mut c, mut now) = start(20);
        run(&mut c, &mut now, 40, [1000.0, 20.0, 0.2, 0.0]);
        assert!(c.window < 2 * c.floor(), "{}", c.window);
    }
}
