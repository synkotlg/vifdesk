//! Quantité de données que la connexion laisse en route.
//!
//! Les algorithmes usuels ne conviennent pas à l'image d'un écran. Cubic divise l'envoi à chaque paquet
//! perdu : sur un Wi-Fi ordinaire, quelques pertes par seconde suffisent à étouffer l'image. BBR se met
//! en pause périodiquement pour mesurer le délai, ce qui se voit. Ici, le signal de saturation est
//! l'allongement du trajet, c'est-à-dire une file d'attente qui se forme ; les pertes ne comptent que si
//! elles sont nombreuses.

use quinn::congestion::{Controller, ControllerFactory};
use quinn_proto::RttEstimator;
use std::any::Any;
use std::sync::Arc;
use std::time::{Duration, Instant};

const INITIAL: u64 = 128 * 1024;
const MAX: u64 = 16 << 20;
/// Au-delà de cette part de paquets perdus, la liaison est saturée ou mauvaise : on réduit.
const LOSS_LIMIT: f64 = 0.05;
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
            seen: (0.0, 0.0),
        }
    }

    fn floor(&self) -> u64 {
        10 * self.mtu
    }

    fn end_round(&mut self, now: Instant) {
        let r = std::mem::take(&mut self.round);
        self.round_since = now;
        if let Some(s) = r.shortest {
            self.base[0] = Some(self.base[0].map_or(s, |b| b.min(s)));
        }
        let refresh = now - self.base_since > MEMORY;
        self.seen = (self.seen.0 * 0.7 + r.acked as f64, self.seen.1 * 0.7 + r.lost as f64);
        let loss = self.seen.1 / (self.seen.0 + self.seen.1).max(1.0);
        if r.lost > 2 * self.mtu && loss > LOSS_LIMIT {
            // Ce qui est arrivé donne la capacité ; on ne descend pas de plus de moitié par tour.
            self.window = r.acked.clamp(self.window / 2, self.window * 85 / 100);
            self.seen = (0.0, 0.0);
            self.start = false;
        } else if let (Some(s), Some(base), true) = (r.shortest, self.base.into_iter().flatten().min(), r.packets >= 8) {
            let wanted = base + Duration::from_millis(12).max(base / 4);
            if s > wanted {
                let ratio = (wanted.as_secs_f64() / s.as_secs_f64()).max(0.7);
                self.window = (self.window as f64 * ratio) as u64;
                self.start = false;
            } else if (r.acked + r.lost) * 2 >= self.window {
                // On n'élargit que si la fenêtre sert vraiment.
                self.window += if self.start { self.window } else { (self.window / 10).max(2 * self.mtu) };
            }
        }
        if refresh {
            // Une file d'attente permanente finirait par passer pour le trajet normal : on la vide un instant.
            if let (Some(s), Some(base)) = (r.shortest, self.base.into_iter().flatten().min()) {
                if s > base {
                    self.window = (self.window as f64 * base.as_secs_f64() / s.as_secs_f64() * 0.9) as u64;
                }
            }
            self.base = [None, self.base[0]];
            self.base_since = now;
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

    /// Fait passer `rounds` tours sur une liaison de `mbps` et `base` ms, avec une part de pertes régulières.
    fn run(c: &mut Calm, now: &mut Instant, rounds: usize, mbps: f64, base: f64, loss: f64) {
        let rate = mbps * 1e6 / 8.0;
        let mut debt = 0.0;
        for _ in 0..rounds {
            let packets = (c.window / 1200).max(1);
            let queue = (c.window as f64 / rate - base / 1000.0).max(0.0);
            let trip = Duration::from_secs_f64(base / 1000.0 + queue);
            let sent = *now;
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
            assert!(sent <= *now);
            c.end_round(*now);
        }
    }

    #[test]
    fn quelques_pertes_ne_reduisent_pas() {
        let mut now = Instant::now();
        let mut c = Calm::new(now, 1200);
        run(&mut c, &mut now, 60, 50.0, 20.0, 0.02);
        // 50 Mb/s pendant 20 ms font 125 Ko.
        assert!((100_000..260_000).contains(&c.window), "{}", c.window);
    }

    #[test]
    fn la_file_d_attente_reste_courte() {
        let mut now = Instant::now();
        let mut c = Calm::new(now, 1200);
        c.base[0] = Some(Duration::from_millis(40));
        // Une minute d'envoi continu.
        for i in 0..150 {
            run(&mut c, &mut now, 10, 8.0, 40.0, 0.0);
            let trip = c.window as f64 / 1e6 * 1000.0;
            assert!(i == 0 || (30.0..65.0).contains(&trip), "{trip} ms au tour {i}");
        }
    }

    #[test]
    fn beaucoup_de_pertes_reduisent() {
        let mut now = Instant::now();
        let mut c = Calm::new(now, 1200);
        run(&mut c, &mut now, 20, 1000.0, 20.0, 0.2);
        assert!(c.window < 2 * c.floor(), "{}", c.window);
    }
}
