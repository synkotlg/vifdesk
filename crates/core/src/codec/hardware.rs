//! Encodage de la vidéo par la carte graphique. L'accès aux cartes est fourni par l'appelant ([`Cards`]).
//!
//! Rien n'est cru sur parole : les pilotes gardent parfois des images d'avance, oublient les en-têtes ou se figent. Chaque
//! encodeur est donc essayé à part sur des images fabriquées, relues par notre décodeur, pendant que le processeur continue.

use super::h264::{VideoDecoder, VideoEncoder};
use super::Rect;
use anyhow::{ensure, Context, Result};
use std::sync::mpsc::{channel, Receiver, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Encodeur H.264 d'une bande.
pub trait Hardware: Send + Sync {
    /// Confie une image NV12, sans attendre. `key` : image complète, qui se décode seule.
    fn submit(&mut self, nv12: &[u8], key: bool) -> Result<()>;
    /// Flux de l'image confiée ; une erreur s'il n'est pas là au bout de `wait`.
    fn collect(&mut self, wait: Duration) -> Result<Vec<u8>>;
    fn set_bps(&mut self, bps: u32);
    fn name(&self) -> &str;
}

/// Encodeurs du poste : un portable a souvent deux cartes.
pub trait Cards: Send + Sync {
    /// Nombre d'encodeurs, ou pourquoi il ne faut pas s'en servir.
    fn count(&self) -> Result<usize>;
    /// Retard accepté sur le processeur, en ms : la réactivité passe avant la sobriété.
    fn slack(&self) -> f32 {
        3.0
    }
    /// Ouvre le n-ième encodeur, pour une largeur, une hauteur et un débit en bits par seconde.
    fn open(&self, n: usize, w: usize, h: usize, bps: u32) -> Result<Box<dyn Hardware>>;
}

/// Attente maximale d'une image en service. Au-delà, le processeur reprend la main.
pub(super) const LATE: Duration = Duration::from_millis(250);
/// La première image paie l'ouverture de l'encodeur.
const LATE_FIRST: Duration = Duration::from_secs(3);
/// Durée d'une vidéo avant d'ouvrir un encodeur : une vidéo courte n'en vaut pas la peine.
const SETTLED_MS: u64 = 1000;
/// Sous cette surface encodée, le processeur n'a presque rien à faire.
const WORTH: usize = 200_000;
const RETRY_MS: u64 = 5 * 60 * 1000;

/// Images de l'essai, à 60 par seconde : certaines cartes ralentissent entre deux images espacées.
const TRIAL: usize = 10;

/// Encodeur essayé, son numéro et son temps par image en ms.
type Tried = Result<(VideoEncoder, usize, f32)>;

/// Suit l'essai d'un encodeur pour la vidéo en cours.
pub(super) struct Bench {
    cards: Arc<dyn Cards>,
    /// Celle qui a gagné le dernier essai.
    best: Option<usize>,
    /// Verrou jamais disputé : il permet seulement à l'encodeur d'écran d'être lu par plusieurs threads.
    trial: Option<Mutex<Receiver<Tried>>>,
    not_before_ms: u64,
    /// Dernière décision, en clair, pour le diagnostic.
    pub verdict: Option<String>,
}

impl Bench {
    pub fn new(cards: Arc<dyn Cards>) -> Self {
        Self { cards, best: None, trial: None, not_before_ms: 0, verdict: None }
    }

    /// Rend un encodeur prêt à remplacer `now`, qui coûte `soft` ms par image au processeur. `free` : la liaison
    /// supporte l'image complète que coûte un changement.
    pub fn offer(&mut self, now: &VideoEncoder, soft: f32, age_ms: u64, now_ms: u64, free: bool) -> Option<VideoEncoder> {
        let Some(rx) = &mut self.trial else {
            if free && age_ms >= SETTLED_MS && now_ms >= self.not_before_ms && now.coded_area() >= WORTH {
                self.trial = Some(Mutex::new(start(self.cards.clone(), self.best, now.rect, now.kbps, now.half)));
            }
            return None;
        };
        let tried = match rx.get_mut().unwrap().try_recv() {
            Ok(t) => t,
            Err(TryRecvError::Empty) => return None,
            Err(TryRecvError::Disconnected) => Err(anyhow::anyhow!("essai interrompu")),
        };
        if !free && tried.is_ok() {
            // La place manque pour l'instant : on refera l'essai plus tard.
            self.trial = None;
            return None;
        }
        self.trial = None;
        match tried {
            // La zone a changé entre-temps : l'essai reprendra sur la nouvelle.
            Ok((enc, ..)) if enc.rect != now.rect || enc.half != now.half => None,
            Ok((enc, n, took)) if took <= soft + self.cards.slack() => {
                self.best = Some(n);
                self.say(format!("{} : {took:.1} ms par image à l'essai, processeur : {soft:.1} ms", enc.name()));
                Some(enc)
            }
            Ok((enc, _, took)) => {
                self.refuse(now_ms, format!("{} trop lent : {took:.1} ms par image, processeur : {soft:.1} ms", enc.name()));
                None
            }
            Err(e) => {
                self.refuse(now_ms, format!("inutilisable : {e:#}"));
                None
            }
        }
    }

    /// La vidéo est finie : l'encodeur à l'essai n'a plus à occuper la carte.
    pub fn cancel(&mut self) {
        self.trial = None;
    }

    /// Vrai si l'encodeur en service ralentit l'image par rapport au processeur, par exemple derrière un jeu.
    pub fn drags(&self, spent: f32, soft: f32) -> bool {
        spent > soft + 2.0 * self.cards.slack()
    }

    pub fn refuse(&mut self, now_ms: u64, why: String) {
        self.not_before_ms = now_ms + RETRY_MS;
        self.best = None;
        self.say(why);
    }

    fn say(&mut self, text: String) {
        log::info!("encodage par la carte graphique : {text}");
        self.verdict = Some(text);
    }
}

fn start(cards: Arc<dyn Cards>, best: Option<usize>, rect: Rect, kbps: u32, half: bool) -> Receiver<Tried> {
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        let _ = tx.send(contest(&*cards, best, rect, kbps, half));
    });
    rx
}

/// Essaie `best`, ou toutes les cartes, et garde la plus rapide.
fn contest(cards: &dyn Cards, best: Option<usize>, rect: Rect, kbps: u32, half: bool) -> Tried {
    let all = 0..cards.count()?;
    ensure!(!all.is_empty(), "aucune carte de ce poste n'encode en H.264");
    let mut won: Option<(VideoEncoder, usize, f32)> = None;
    let mut faults = Vec::new();
    for n in all.filter(|n| best.is_none_or(|b| b == *n)) {
        match trial(cards, n, rect, kbps, half) {
            Ok((enc, ms)) if won.as_ref().is_none_or(|w| ms < w.2) => won = Some((enc, n, ms)),
            Ok(_) => {}
            Err(e) => faults.push(format!("{e:#}")),
        }
    }
    won.with_context(|| faults.join(" ; "))
}

/// Ouvre un encodeur et l'essaie ; rend son temps par image en ms. Sa première vraie image sera complète.
fn trial(cards: &dyn Cards, n: usize, rect: Rect, kbps: u32, half: bool) -> Result<(VideoEncoder, f32)> {
    let mut enc = VideoEncoder::hard(rect, kbps, half, &|w, h, bps| cards.open(n, w, h, bps))?;
    let sizes = enc.sizes();
    let mut decoders = sizes.iter().map(|_| VideoDecoder::new()).collect::<Result<Vec<_>>>()?;
    let mut took = Vec::new();
    for n in 0..TRIAL {
        let sources: Vec<Vec<u8>> = sizes.iter().map(|(w, h)| pattern(*w, *h, n)).collect();
        let t = Instant::now();
        let out = enc.encode_ready(&sources, n == 0, if n == 0 { LATE_FIRST } else { LATE })?;
        let spent = t.elapsed();
        for (((dec, data), source), size) in decoders.iter_mut().zip(&out).zip(&sources).zip(&sizes) {
            let gap = dec.compare(data, source, *size).with_context(|| format!("image {n} illisible"))?;
            ensure!(gap < 20.0, "image {n} infidèle, écart moyen {gap:.0}");
        }
        // Les premières images paient encore la mise en route.
        if n >= 3 {
            took.push(spent.as_secs_f32() * 1000.0);
        }
        std::thread::sleep(Duration::from_millis(16).saturating_sub(spent));
    }
    took.sort_by(f32::total_cmp);
    enc.restart();
    Ok((enc, took[took.len() / 2]))
}

/// Essai de chaque encodeur sur une image de `w` x `h` : son temps par image en ms, ou ce qui ne va pas.
pub fn survey(cards: &dyn Cards, w: usize, h: usize, kbps: u32) -> Result<Vec<Result<(String, f32)>>> {
    let run = |n| trial(cards, n, Rect::new(0, 0, w, h), kbps, false).map(|(enc, ms)| (enc.name().to_owned(), ms));
    Ok((0..cards.count()?).map(run).collect())
}

/// Image d'essai NV12 : un dégradé qui se déplace, facile à coder et facile à reconnaître.
fn pattern(w: usize, h: usize, n: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(w * h * 3 / 2);
    for y in 0..h {
        out.extend((0..w).map(|x| {
            let v = (x + y + n * 4) % 512;
            (if v < 256 { v } else { 511 - v }) as u8
        }));
    }
    out.resize(w * h * 3 / 2, 128);
    out
}

/// Vrai si le flux commence une vidéo : réglages (SPS) et image complète (IDR).
pub fn stands_alone(data: &[u8]) -> bool {
    let has = |kind| data.windows(4).any(|w| w[..3] == [0, 0, 1] && w[3] & 0x1F == kind);
    has(7) && has(5)
}

#[cfg(test)]
mod tests {
    use super::super::h264::{software, I420};
    use super::super::{Decoder, EncodeParams, Encoder, FrameRef, Half};
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Clone, Copy, PartialEq)]
    enum Flaw {
        None,
        /// Rend chaque image avec une image de retard.
        Behind,
        /// Ne répond pas.
        Silent,
        Slow,
        /// Oublie que l'image devait être complète.
        NoKey,
        /// Montre autre chose que ce qu'on lui a confié.
        Wrong,
        /// S'arrête après ce nombre d'images.
        Breaks(usize),
    }

    /// Fausse carte : notre propre encodeur, avec un défaut.
    struct Fake {
        enc: openh264::encoder::Encoder,
        size: (usize, usize),
        flaw: Flaw,
        out: std::collections::VecDeque<Vec<u8>>,
        count: usize,
    }

    impl Hardware for Fake {
        fn submit(&mut self, nv12: &[u8], key: bool) -> Result<()> {
            let (w, h) = self.size;
            assert_eq!(nv12.len(), w * h * 3 / 2);
            self.count += 1;
            if key && self.flaw != Flaw::NoKey {
                self.enc.force_intra_frame();
            }
            let img = if self.flaw == Flaw::Wrong { vec![0; nv12.len()] } else { nv12.to_vec() };
            self.out.push_back(self.enc.encode(&I420::from_nv12(w, h, &img))?.to_vec());
            Ok(())
        }
        fn collect(&mut self, _: Duration) -> Result<Vec<u8>> {
            match self.flaw {
                Flaw::Behind if self.count == 1 => return Ok(Vec::new()),
                Flaw::Silent => anyhow::bail!("ne répond pas"),
                Flaw::Slow => std::thread::sleep(Duration::from_millis(60)),
                Flaw::Breaks(n) if self.count > n => anyhow::bail!("carte retirée"),
                _ => {}
            }
            self.out.pop_front().context("rien")
        }
        fn set_bps(&mut self, _: u32) {}
        fn name(&self) -> &str {
            "fausse carte"
        }
    }

    /// Une carte par défaut donné, et le nombre d'encodeurs ouverts.
    #[derive(Default)]
    struct Shelf(Vec<Flaw>, AtomicUsize);

    impl Cards for Shelf {
        fn count(&self) -> Result<usize> {
            Ok(self.0.len())
        }
        fn open(&self, n: usize, w: usize, h: usize, bps: u32) -> Result<Box<dyn Hardware>> {
            self.1.fetch_add(1, Ordering::Relaxed);
            Ok(Box::new(Fake { enc: software(bps)?, size: (w, h), flaw: self.0[n], out: Default::default(), count: 0 }))
        }
    }

    #[test]
    fn essai_severe() {
        let r = Rect::new(0, 0, 640, 400);
        let contest = |flaws: &[Flaw]| contest(&Shelf(flaws.to_vec(), Default::default()), None, r, 4000, false).map(|(_, n, ms)| (n, ms));
        let run = |flaw| contest(&[flaw]);
        assert!(run(Flaw::None).is_ok());
        assert!(run(Flaw::Slow).unwrap().1 > 50.0);
        assert!(contest(&[]).is_err());
        // Entre plusieurs cartes, la plus rapide de celles qui marchent.
        assert_eq!(contest(&[Flaw::Wrong, Flaw::Slow, Flaw::None, Flaw::Silent]).unwrap().0, 2);
        for (flaw, why) in [(Flaw::Behind, "image"), (Flaw::Silent, "répond"), (Flaw::Wrong, "infidèle"), (Flaw::Breaks(4), "retirée")] {
            let e = format!("{:#}", run(flaw).unwrap_err());
            assert!(e.contains(why), "{e}");
        }
    }

    /// Une vidéo de quelques secondes, au rythme réel, vue par le client. Rend `(images par la carte, verdict, ouvertures)`.
    fn film(flaw: Flaw) -> (usize, String, usize) {
        const W: usize = 768;
        const H: usize = 448;
        let cards = Arc::new(Shelf(vec![flaw], Default::default()));
        let (mut enc, mut dec) = (Encoder::new().unwrap(), Decoder::new().unwrap());
        enc.use_hardware(Some(cards.clone()));
        let p = EncodeParams { video_kbps: 8000, half: Half::Never, refine_budget: 0, ..Default::default() };
        let (mut px, mut hard, mut verdict) = (vec![255u8; W * H * 4], 0, String::new());
        for n in 0..170 {
            for (i, p) in px.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                let (x, y) = ((i % W) as f32, (i / W) as f32);
                let wave = |a: f32, b: f32| (128.0 + 90.0 * ((x + n as f32 * 3.0) / a + y / b).sin()) as u8;
                p[..3].copy_from_slice(&[wave(37.0, 29.0), wave(53.0, 41.0), wave(71.0, 31.0)]);
            }
            let f = FrameRef { data: &px, stride: W * 4, width: W, height: H, dirty: &[Rect::new(0, 0, W, H)] };
            if let Some(k) = enc.encode(Some(&f), &p, 1000 + n * 16).unwrap() {
                dec.decode(&k).unwrap();
            }
            hard += enc.stats().hard as usize;
            verdict = enc.verdict().unwrap_or(verdict);
            // Quel que soit l'encodeur, le client voit toujours la bonne image.
            let gap: u64 = dec.pixels().iter().zip(&px).step_by(61).map(|(a, b)| a.abs_diff(*b) as u64).sum();
            let gap = gap as f32 / (px.len() / 61) as f32;
            assert!(gap < 14.0, "image {n} : écart {gap}");
            std::thread::sleep(Duration::from_millis(8));
        }
        (hard, verdict, cards.1.load(Ordering::Relaxed))
    }

    #[test]
    fn prend_le_relais_du_processeur() {
        let (hard, verdict, _) = film(Flaw::None);
        assert!(hard > 20, "{hard} images, {verdict}");
        assert!(verdict.contains("fausse carte"), "{verdict}");
    }

    #[test]
    fn rend_la_main_au_processeur() {
        // Une seule ouverture : un encodeur refusé ne doit pas être essayé sans cesse.
        let (hard, verdict, opened) = film(Flaw::Wrong);
        assert!((hard, opened) == (0, 1) && verdict.contains("infidèle"), "{hard} {opened} {verdict}");
        let (hard, verdict, opened) = film(Flaw::Breaks(TRIAL + 12));
        assert!((hard, opened) == (12, 1) && verdict.contains("arrêté"), "{hard} {opened} {verdict}");
    }
}
