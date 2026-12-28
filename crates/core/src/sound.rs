//! Son du poste contrôlé : tranches de 20 ms compressées par Opus, une par datagramme.
//!
//! Un datagramme perdu n'est jamais renvoyé : il arriverait trop tard. S'il y a des pertes, chacun répète la tranche
//! précédente ; sinon Opus comble le trou. Rien ne part tant que le poste se tait.

use anyhow::{ensure, Result};
use opusic_sys::*;
use std::collections::{BTreeMap, VecDeque};
use std::ptr::NonNull;

pub const RATE: u32 = 48_000;
pub const CHANNELS: usize = 2;
/// Échantillons d'une tranche, par voie.
pub const FRAME: usize = 960;
const SAMPLES: usize = FRAME * CHANNELS;
const HEADER: usize = 7;
/// Bien assez pour 20 ms à 128 kb/s.
const MAX_FRAME: usize = 600;
/// En dessous, soit 80 dB sous le maximum, personne n'entend rien.
const QUIET: f32 = 1e-4;
/// Tranches muettes envoyées avant de s'arrêter.
const TAIL: u32 = 10;

/// Vrai si personne n'entendrait ce son.
pub fn silent(pcm: &[f32]) -> bool {
    pcm.iter().all(|s| s.abs() <= QUIET)
}

fn check(code: i32) -> Result<i32> {
    ensure!(code >= 0, "Opus : erreur {code}");
    Ok(code)
}

/// Découpe et compresse ce que joue le poste.
pub struct Encoder {
    raw: NonNull<OpusEncoder>,
    pending: Vec<f32>,
    seq: u32,
    /// Tranche précédente, répétée en cas de pertes.
    last: Vec<u8>,
    quiet: u32,
}

// SAFETY: l'état d'Opus n'est lié à aucun thread et n'est employé que par `&mut self`.
unsafe impl Send for Encoder {}

impl Encoder {
    pub fn new() -> Result<Self> {
        let mut err = 0;
        // SAFETY: paramètres constants valides ; un pointeur nul est refusé juste après.
        let raw = unsafe { opus_encoder_create(RATE as i32, CHANNELS as i32, OPUS_APPLICATION_RESTRICTED_LOWDELAY, &mut err) };
        check(err)?;
        let Some(raw) = NonNull::new(raw) else { anyhow::bail!("Opus : mémoire insuffisante") };
        // SAFETY: encodeur valide, réglage suivi d'un entier comme l'attend Opus.
        unsafe { check(opus_encoder_ctl(raw.as_ptr(), OPUS_SET_COMPLEXITY_REQUEST, 5i32))? };
        let mut e = Self { raw, pending: Vec::new(), seq: 0, last: Vec::new(), quiet: TAIL };
        e.set_kbps(96)?;
        Ok(e)
    }

    pub fn set_kbps(&mut self, kbps: u32) -> Result<()> {
        // SAFETY: encodeur valide, réglage suivi d'un entier comme l'attend Opus.
        check(unsafe { opus_encoder_ctl(self.raw.as_ptr(), OPUS_SET_BITRATE_REQUEST, (kbps * 1000) as i32) }).map(drop)
    }

    /// Ajoute du son, voies entrelacées, et donne chaque paquet prêt. `twice` : répéter la tranche précédente.
    pub fn push(&mut self, pcm: &[f32], twice: bool, mut out: impl FnMut(Vec<u8>)) -> Result<()> {
        self.pending.extend_from_slice(pcm);
        let mut at = 0;
        while let Some(frame) = self.pending.get(at..at + SAMPLES) {
            at += SAMPLES;
            self.quiet = if silent(frame) { self.quiet.saturating_add(1) } else { 0 };
            if self.quiet > TAIL {
                self.last.clear();
                continue;
            }
            let mut data = [0u8; MAX_FRAME];
            // SAFETY: `frame` contient FRAME échantillons par voie, et `data` la taille annoncée.
            let n = unsafe {
                opus_encode_float(self.raw.as_ptr(), frame.as_ptr(), FRAME as i32, data.as_mut_ptr(), MAX_FRAME as i32)
            };
            let data = &data[..check(n)? as usize];
            let mut p = Vec::with_capacity(HEADER + data.len() + self.last.len() + 1);
            p.extend_from_slice(&self.seq.to_le_bytes());
            p.push((self.quiet == TAIL) as u8);
            p.extend_from_slice(&(data.len() as u16).to_le_bytes());
            p.extend_from_slice(data);
            if twice {
                p.extend_from_slice(&self.last);
            }
            self.last = data.to_vec();
            self.seq = self.seq.wrapping_add(1);
            out(p);
        }
        self.pending.drain(..at);
        Ok(())
    }

    /// Plus rien ne joue : termine la tranche en cours et laisse le son s'éteindre.
    pub fn finish(&mut self, twice: bool, mut out: impl FnMut(Vec<u8>)) -> Result<()> {
        while self.quiet < TAIL {
            let missing = SAMPLES - self.pending.len() % SAMPLES;
            self.push(&vec![0.0; missing], twice, &mut out)?;
        }
        self.pending.clear();
        Ok(())
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        // SAFETY: créé par `opus_encoder_create` et détruit une seule fois.
        unsafe { opus_encoder_destroy(self.raw.as_ptr()) }
    }
}

struct Decoder(NonNull<OpusDecoder>);

// SAFETY: l'état d'Opus n'est lié à aucun thread et n'est employé que par `&mut self`.
unsafe impl Send for Decoder {}

impl Decoder {
    fn new() -> Result<Self> {
        let mut err = 0;
        // SAFETY: paramètres constants valides ; un pointeur nul est refusé juste après.
        let raw = unsafe { opus_decoder_create(RATE as i32, CHANNELS as i32, &mut err) };
        check(err)?;
        NonNull::new(raw).map(Self).ok_or_else(|| anyhow::anyhow!("Opus : mémoire insuffisante"))
    }

    /// `None` : tranche perdue, prolongée d'après les précédentes. Une tranche illisible est traitée de même.
    fn frame(&mut self, data: Option<&[u8]>) -> [f32; SAMPLES] {
        let mut pcm = [0.0; SAMPLES];
        for data in [data, None] {
            let (p, n) = data.map_or((std::ptr::null(), 0), |d| (d.as_ptr(), d.len() as i32));
            // SAFETY: `p` désigne `n` octets, ou rien, et `pcm` a la place de FRAME échantillons par voie.
            let got = unsafe { opus_decode_float(self.0.as_ptr(), p, n, pcm.as_mut_ptr(), FRAME as i32, 0) };
            if got == FRAME as i32 {
                break;
            }
            pcm = [0.0; SAMPLES];
        }
        pcm
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        // SAFETY: créé par `opus_decoder_create` et détruit une seule fois.
        unsafe { opus_decoder_destroy(self.0.as_ptr()) }
    }
}

/// Tranches gardées en attente au plus : au-delà, le retard s'entendrait.
const MAX_WAITING: u32 = 25;
/// Tranches comblées de suite avant de se taire.
const MAX_HOLES: u32 = 3;
/// Tranches entre deux examens de la réserve, puis entre deux réductions.
const WINDOW: u32 = 150;
const PACE: u32 = 25;

/// Remet les tranches en ordre et absorbe l'irrégularité du réseau, avec le moins de retard possible.
///
/// Une tranche en retard est comblée sans être sautée : la réserve grandit d'autant. Une réserve qui ne sert jamais, ou
/// qui vient d'une horloge plus rapide chez l'hôte, est réduite en fondant deux tranches en une.
pub struct Listener {
    dec: Decoder,
    waiting: BTreeMap<u32, (Vec<u8>, bool)>,
    /// Tranche attendue. `None` : silence.
    next: Option<u32>,
    /// Réserve voulue avant de commencer.
    target: usize,
    holes: u32,
    /// Plus petite réserve observée, et depuis combien de tranches.
    low: usize,
    seen: u32,
    /// Tranches dont la réserve n'a pas eu besoin pendant tout l'examen précédent.
    excess: usize,
    out: VecDeque<f32>,
}

impl Listener {
    pub fn new() -> Result<Self> {
        Ok(Self {
            dec: Decoder::new()?,
            waiting: BTreeMap::new(),
            next: None,
            target: 2,
            holes: 0,
            low: usize::MAX,
            seen: 0,
            excess: 0,
            out: VecDeque::new(),
        })
    }

    /// Paquet venu du réseau. Un paquet absurde est ignoré.
    pub fn packet(&mut self, p: &[u8]) {
        let Some((head, data)) = p.split_first_chunk::<HEADER>() else { return };
        let seq = u32::from_le_bytes([head[0], head[1], head[2], head[3]]);
        let len = u16::from_le_bytes([head[5], head[6]]) as usize;
        let Some((data, before)) = data.split_at_checked(len) else { return };
        if len == 0 || len > MAX_FRAME || before.len() > MAX_FRAME {
            return;
        }
        // Loin de ce qui est attendu : l'hôte a repris ailleurs.
        let from = self.next.or_else(|| self.waiting.keys().next().copied()).unwrap_or(seq);
        let ahead = seq.wrapping_sub(from) as i32;
        if !(-(MAX_WAITING as i32)..MAX_WAITING as i32).contains(&ahead) {
            self.waiting.clear();
            self.next = None;
        }
        if self.next.is_some() && ahead < 0 {
            return;
        }
        self.waiting.insert(seq, (data.to_vec(), head[4] != 0));
        let prior = seq.wrapping_sub(1);
        if !before.is_empty() && self.next.is_none_or(|n| prior.wrapping_sub(n) as i32 >= 0) {
            self.waiting.entry(prior).or_insert_with(|| (before.to_vec(), false));
        }
    }

    /// Rien à jouer pour l'instant.
    pub fn idle(&self) -> bool {
        self.next.is_none() && self.out.is_empty()
    }

    /// Des tranches attendent que la réserve soit suffisante.
    pub fn starting(&self) -> bool {
        self.next.is_none() && !self.waiting.is_empty()
    }

    /// Commence sans attendre une réserve qui ne viendra plus : le son était très court.
    pub fn start(&mut self) {
        self.next = self.next.or_else(|| self.waiting.keys().next().copied());
        self.holes = 0;
        (self.low, self.seen, self.excess) = (usize::MAX, 0, 0);
    }

    /// Remplit `out` de la suite du son, ou de silence.
    pub fn fill(&mut self, out: &mut [f32]) {
        if self.next.is_none() && self.waiting.len() >= self.target {
            self.start();
        }
        while self.out.len() < out.len() {
            let Some(next) = self.next else { break };
            let pcm = self.step(next);
            self.out.extend(pcm);
        }
        for s in out {
            *s = self.out.pop_front().unwrap_or(0.0);
        }
    }

    fn step(&mut self, next: u32) -> [f32; SAMPLES] {
        let Some((data, last)) = self.waiting.remove(&next) else {
            if !self.waiting.is_empty() {
                // Vraiment perdue : la suite est là.
                self.next = Some(next.wrapping_add(1));
            } else {
                self.holes += 1;
                self.excess = 0;
                if self.holes >= MAX_HOLES {
                    self.next = None;
                    self.target = (self.target + 1).min(8);
                }
            }
            return self.dec.frame(None);
        };
        self.holes = 0;
        self.next = (!last).then_some(next.wrapping_add(1));
        let mut pcm = self.dec.frame(Some(&data));
        if last {
            return pcm;
        }
        self.low = self.low.min(self.waiting.len());
        self.seen += 1;
        if self.excess > 0 && self.seen.is_multiple_of(PACE) && self.waiting.len() >= 2 {
            if let Some((data, last)) = self.waiting.remove(&next.wrapping_add(1)) {
                let after = self.dec.frame(Some(&data));
                for (i, (a, b)) in pcm.iter_mut().zip(after).enumerate() {
                    let k = (i / CHANNELS) as f32 / FRAME as f32;
                    *a = *a * (1.0 - k) + b * k;
                }
                self.next = (!last).then_some(next.wrapping_add(2));
                self.excess -= 1;
            }
        }
        if self.seen >= WINDOW {
            // Une tranche de réserve suffit : le reste n'est que du retard.
            self.excess = self.low.saturating_sub(1);
            if self.low >= 1 {
                self.target = (self.target - 1).max(2);
            }
            (self.low, self.seen) = (usize::MAX, 0);
        }
        pcm
    }

    /// Retard ajouté par la réserve, en millisecondes.
    pub fn delay_ms(&self) -> usize {
        (self.waiting.len() * FRAME + self.out.len() / CHANNELS) * 1000 / RATE as usize
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn random(seed: u64) -> impl FnMut() -> usize {
        let mut r = seed;
        move || {
            r = r.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (r >> 33) as usize
        }
    }

    /// `n` échantillons par voie d'un accord, à partir du temps `at`.
    fn tone(at: usize, n: usize) -> Vec<f32> {
        let s = |i: usize, f: f32| ((i as f32 / RATE as f32 * f).fract() * std::f32::consts::TAU).sin() * 0.3;
        (at..at + n).flat_map(|i| [s(i, 440.0), s(i, 660.0)]).collect()
    }

    /// Force du signal, par morceaux de 10 ms.
    fn power(pcm: &[f32]) -> Vec<f32> {
        pcm.chunks(SAMPLES / 2).map(|c| (c.iter().map(|s| s * s).sum::<f32>() / c.len() as f32).sqrt()).collect()
    }

    struct Run {
        pcm: Vec<f32>,
        delay: Vec<usize>,
        packets: usize,
    }

    /// Joue `secs` secondes à travers un réseau imaginaire. `net` donne le retard d'un paquet en ms, ou sa perte.
    /// `drift` : avance de l'horloge de l'hôte, en millionièmes.
    fn play(secs: usize, twice: bool, drift: usize, mut net: impl FnMut(usize) -> Option<usize>) -> Run {
        let (mut enc, mut lis) = (Encoder::new().unwrap(), Listener::new().unwrap());
        let mut road: Vec<(usize, Vec<u8>)> = Vec::new();
        let (mut made, mut run) = (0, Run { pcm: Vec::new(), delay: Vec::new(), packets: 0 });
        for ms in (0..secs * 1000).step_by(10) {
            let due = (ms + 10) * 48 + ms * 48 * drift / 1_000_000;
            enc.push(&tone(made, due - made), twice, |p| {
                if let Some(d) = net(run.packets) {
                    road.push((ms + d, p));
                }
                run.packets += 1;
            })
            .unwrap();
            made = due;
            let (now, later) = road.drain(..).partition(|(t, _)| *t <= ms);
            road = later;
            now.iter().for_each(|(_, p)| lis.packet(p));
            let mut out = vec![0.0; SAMPLES / 2];
            lis.fill(&mut out);
            run.pcm.extend(out);
            run.delay.push(lis.delay_ms());
        }
        run
    }

    #[test]
    fn son_fidele_et_continu() {
        let r = play(4, false, 0, |_| Some(5));
        // Un son pur doit ressortir pur : tout le reste est du bruit de compression.
        let tail = &r.pcm[r.pcm.len() / 2..];
        let (mut a, mut b, mut all) = (0f64, 0f64, 0f64);
        for (i, s) in tail.chunks(2).enumerate() {
            let w = i as f64 / RATE as f64 * 440.0 * std::f64::consts::TAU;
            (a, b, all) = (a + s[0] as f64 * w.sin(), b + s[0] as f64 * w.cos(), all + (s[0] as f64).powi(2));
        }
        let n = (tail.len() / 2) as f64;
        let pure = 2.0 * (a * a + b * b) / n / n;
        let noise = all / n - pure;
        assert!(((2.0 * pure).sqrt() - 0.3).abs() < 0.02, "amplitude {}", (2.0 * pure).sqrt());
        assert!(10.0 * (pure / noise).log10() > 20.0, "bruit à {:.1} dB", 10.0 * (pure / noise).log10());
        assert!(r.delay.iter().skip(20).all(|d| *d <= 40), "retard {:?}", r.delay.iter().max());
    }

    #[test]
    fn pertes_sans_trou() {
        for twice in [false, true] {
            let mut rnd = random(9);
            let r = play(10, twice, 0, |_| (rnd() % 100 >= 5).then_some(10));
            let p = power(&r.pcm);
            let holes = p[20..].iter().filter(|p| **p < 0.1).count();
            assert_eq!(holes, 0, "répétition {twice}");
        }
    }

    #[test]
    fn reseau_irregulier() {
        let mut rnd = random(4);
        let r = play(30, false, 0, |_| Some(5 + if rnd().is_multiple_of(10) { rnd() % 60 } else { rnd() % 15 }));
        let p = power(&r.pcm);
        let holes = p[500..].iter().filter(|p| **p < 0.1).count();
        assert!(holes < 15, "{holes} trous de 10 ms en 25 s");
        let late = r.delay[500..].iter().sum::<usize>() / (r.delay.len() - 500);
        assert!(late <= 90, "retard moyen {late} ms");
    }

    #[test]
    fn horloges_differentes() {
        // 2 % : bien plus que deux cartes son réelles, pour que l'écart se voie en 30 secondes.
        let r = play(30, false, 20_000, |_| Some(5));
        assert!(r.delay[100..].iter().all(|d| *d <= 160), "retard {:?}", r.delay.iter().max());
        assert!(power(&r.pcm)[20..].iter().all(|p| *p > 0.1));
    }

    #[test]
    fn silence_sans_envoi() {
        let (mut enc, mut n) = (Encoder::new().unwrap(), 0);
        enc.push(&vec![0.0; SAMPLES * 500], false, |_| n += 1).unwrap();
        assert_eq!(n, 0);
        let mut lis = Listener::new().unwrap();
        enc.push(&tone(0, FRAME * 5 + 100), false, |p| lis.packet(&p)).unwrap();
        enc.finish(false, |p| lis.packet(&p)).unwrap();
        enc.finish(false, |_| panic!("déjà fini")).unwrap();
        assert!(lis.starting() && lis.waiting.len() <= 16);
        // La fin annoncée arrête le lecteur sans tranche comblée.
        let mut out = vec![0.0; SAMPLES];
        for _ in 0..20 {
            lis.fill(&mut out);
        }
        assert!(lis.idle() && lis.target == 2);
        // Un son repris après une pause s'entend à nouveau.
        enc.push(&tone(0, FRAME * 5), false, |p| lis.packet(&p)).unwrap();
        lis.fill(&mut out);
        lis.fill(&mut out);
        assert!(power(&out)[0] > 0.1);
    }

    #[test]
    fn paquets_hostiles() {
        let (mut rnd, mut lis) = (random(2), Listener::new().unwrap());
        let mut out = vec![0.0; SAMPLES / 3];
        for i in 0..20_000u32 {
            let mut p: Vec<u8> = (0..rnd() % 40).map(|_| rnd() as u8).collect();
            if p.len() > HEADER && i % 3 > 0 {
                // En-têtes proches du vrai, pour aller jusqu'au décodeur.
                p[..4].copy_from_slice(&(i / 3).to_le_bytes());
                p[5] %= 12;
                p[6] = 0;
            }
            lis.packet(&p);
            assert!(lis.waiting.len() <= 2 * MAX_WAITING as usize + 2, "{}", lis.waiting.len());
            if i % 4 == 0 {
                lis.fill(&mut out);
                assert!(out.iter().all(|s| s.is_finite()));
            }
        }
        // Le compteur repasse par zéro.
        let mut lis = Listener::new().unwrap();
        let mut enc = Encoder::new().unwrap();
        enc.seq = u32::MAX - 3;
        enc.push(&tone(0, FRAME * 10), false, |p| lis.packet(&p)).unwrap();
        let mut out = vec![0.0; SAMPLES];
        let heard = (0..9).filter(|_| {
            lis.fill(&mut out);
            power(&out)[1] > 0.1
        });
        assert!(heard.count() >= 8);
    }
}
