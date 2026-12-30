use super::*;
use rand::{rngs::StdRng, Rng, SeedableRng};

pub struct Img {
    pub w: usize,
    pub h: usize,
    pub px: Vec<u8>,
}

impl Img {
    pub fn new(w: usize, h: usize, c: [u8; 3]) -> Self {
        Self { w, h, px: [c[0], c[1], c[2], 255].repeat(w * h) }
    }
    pub fn rect(&mut self, r: Rect, c: [u8; 3]) {
        tile::fill(&mut self.px, self.w * 4, r.clip(self.w, self.h), [c[0], c[1], c[2], 255]);
    }
    /// Imite des lignes de texte lissé, reproductibles à partir de `line0`.
    pub fn text(&mut self, r: Rect, line0: usize, offset: usize) {
        for y in 0..r.h {
            let v = y + offset;
            let (line, sub) = (line0 + v / 18, v % 18);
            for x in 0..r.w {
                let ch = (line * 131 + x / 9 * 7919) % 97;
                let on = sub > 3 && sub < 15 && x % 9 < 7 && (ch * (sub / 2 + 1) + x % 9 * ch) % 5 < 2;
                let c = if on { 30 + (ch % 6) as u8 * 20 } else { 250 };
                let p = ((r.y + y) * self.w + r.x + x) * 4;
                self.px[p..p + 3].fill(c);
            }
        }
    }
    pub fn photo(&mut self, r: Rect, t: f32) {
        let mut rng = StdRng::seed_from_u64(7);
        for y in r.y..r.bottom() {
            for x in r.x..r.right() {
                let (fx, fy) = (x as f32 / 37.0 + t, y as f32 / 29.0 - t * 0.7);
                let n: f32 = rng.random_range(-6.0..6.0);
                let p = (y * self.w + x) * 4;
                self.px[p] = (128.0 + 90.0 * (fx + fy).sin() + n) as u8;
                self.px[p + 1] = (128.0 + 90.0 * (fx * 0.7 - fy).cos() + n) as u8;
                self.px[p + 2] = (128.0 + 90.0 * (fy * 1.3).sin() + n) as u8;
            }
        }
    }
    fn frame<'a>(&'a self, dirty: &'a [Rect]) -> FrameRef<'a> {
        FrameRef { data: &self.px, stride: self.w * 4, width: self.w, height: self.h, dirty }
    }
}

struct Link {
    enc: Encoder,
    dec: Decoder,
    now: u64,
    p: EncodeParams,
}

impl Link {
    fn new() -> Self {
        Self { enc: Encoder::new().unwrap(), dec: Decoder::new().unwrap(), now: 1000, p: EncodeParams::default() }
    }
    fn send(&mut self, img: &Img) -> usize {
        self.now += 16;
        let all = [Rect::new(0, 0, img.w, img.h)];
        self.deliver(Some(&img.frame(&all)))
    }
    fn deliver(&mut self, f: Option<&FrameRef>) -> usize {
        match self.enc.encode(f, &self.p, self.now).unwrap() {
            Some(pkt) => {
                let d = self.dec.decode(&pkt).unwrap();
                assert_eq!(d.seq, self.enc.seq());
                pkt.len()
            }
            None => 0,
        }
    }
    fn settle(&mut self) -> usize {
        let mut total = 0;
        self.now += 400;
        while let Some(d) = self.enc.refine_due_in(self.now) {
            self.now += d;
            total += self.deliver(None);
        }
        total
    }
    fn assert_exact(&self, img: &Img) {
        assert_eq!(self.dec.size(), (img.w, img.h));
        let bad = self.dec.pixels().chunks(4).zip(img.px.chunks(4)).position(|(a, b)| a[..3] != b[..3]);
        assert_eq!(bad.map(|i| (i % img.w, i / img.w)), None, "premier pixel différent");
    }
    fn psnr(&self, img: &Img) -> f64 {
        let se: f64 = self.dec.pixels().iter().zip(&img.px).map(|(a, b)| (*a as f64 - *b as f64).powi(2)).sum();
        10.0 * (255.0f64.powi(2) / (se / img.px.len() as f64).max(1e-9)).log10()
    }
}

#[test]
fn interface_sans_perte_et_economique() {
    let mut l = Link::new();
    // Taille non multiple de 64 : les tuiles de bord sont tronquées.
    let mut img = Img::new(1366, 768, [240, 240, 240]);
    img.text(Rect::new(200, 100, 900, 600), 0, 0);
    let first = l.send(&img);
    l.assert_exact(&img);
    assert!(first < 120_000, "première image : {first} octets");
    assert_eq!(l.send(&img), 0, "un écran immobile ne doit rien envoyer");
    // Un caractère tapé au clavier.
    img.rect(Rect::new(703, 333, 7, 12), [10, 10, 10]);
    let typed = l.send(&img);
    l.assert_exact(&img);
    assert!(typed < 80, "un caractère : {typed} octets");
}

#[test]
fn defilement_transmis_comme_une_copie() {
    for step in [-90isize, -7, 3, 54, 120] {
        let mut l = Link::new();
        let area = Rect::new(150, 80, 1000, 600);
        let mut img = Img::new(1280, 720, [230, 230, 235]);
        img.text(area, 100, 200);
        l.send(&img);
        img.text(area, 100, (200 + step) as usize);
        // Barre de défilement qui bouge à côté.
        img.rect(Rect::new(1140, 200, 10, 60), [90, 90, 90]);
        let n = l.send(&img);
        l.assert_exact(&img);
        assert!(l.enc.stats().scroll_copies > 0, "défilement de {step} non détecté");
        assert!(n < 25_000, "défilement de {step} : {n} octets");
    }
}

#[test]
fn photo_compressee_puis_nette() {
    let mut l = Link::new();
    let mut img = Img::new(1000, 700, [255, 255, 255]);
    l.send(&img);
    img.photo(Rect::new(70, 50, 800, 600), 0.0);
    let n = l.send(&img);
    assert!(n < 800 * 600 * 3 / 5, "photo : {n} octets");
    assert!(l.psnr(&img) > 30.0, "qualité initiale {}", l.psnr(&img));
    assert!(l.settle() > 0);
    l.assert_exact(&img);
}

#[test]
fn affinage_leger_sur_liaison_lente() {
    let mut l = Link::new();
    l.p.jpeg_quality = 30;
    l.p.refine = Refine::High;
    let mut img = Img::new(640, 480, [255, 255, 255]);
    img.photo(Rect::new(0, 0, 640, 480), 0.0);
    l.send(&img);
    let before = l.psnr(&img);
    l.settle();
    assert!(l.psnr(&img) > before + 2.0);
}

#[test]
fn video_en_h264_puis_nette() {
    let mut l = Link::new();
    l.p.video_kbps = 6000;
    let mut img = Img::new(1280, 720, [255, 255, 255]);
    let area = Rect::new(100, 60, 854, 481);
    let mut bytes = 0;
    for i in 0..40 {
        img.photo(area, i as f32 * 0.05);
        // De l'activité hors de la vidéo doit rester exacte.
        img.rect(Rect::new(1200, i * 10, 20, 20), [i as u8 * 5, 0, 0]);
        let n = l.send(&img);
        if i >= 20 {
            assert!(l.enc.stats().video, "image {i} hors du mode vidéo");
            bytes += n;
        }
    }
    let kbps = bytes * 8 * 60 / 20 / 1000;
    assert!(kbps < 12_000, "débit vidéo {kbps} kb/s");
    assert!(l.psnr(&img) > 28.0, "qualité vidéo {}", l.psnr(&img));
    l.settle();
    l.assert_exact(&img);
}

/// Quand la liaison ne laisse passer qu'une image de temps en temps, la vidéo doit quand même être
/// reconnue : c'est là que le H.264 fait gagner le plus.
#[test]
fn video_reconnue_sur_liaison_lente() {
    let mut l = Link::new();
    l.p.video_kbps = 1000;
    let mut img = Img::new(1280, 720, [255, 255, 255]);
    let (mut jpeg, mut video) = (0, 0);
    for i in 0..8 {
        img.photo(Rect::new(100, 60, 854, 480), i as f32 * 0.3);
        l.now += 400;
        l.p.waited_ms = 380;
        let n = l.send(&img);
        if i == 1 {
            jpeg = n;
        }
        if i == 7 {
            assert!(l.enc.stats().video, "vidéo non reconnue");
            video = n;
        }
    }
    assert!(video * 3 < jpeg, "gain insuffisant : {video} contre {jpeg} octets");
    // Sans attente réseau, un diaporama lent reste en images nettes.
    let mut l = Link::new();
    for i in 0..8 {
        img.photo(Rect::new(100, 60, 854, 480), i as f32 * 0.3);
        l.now += 400;
        l.send(&img);
        assert!(!l.enc.stats().video);
    }
}

/// Une fenêtre déplacée sur une liaison saturée passe en vidéo si son contenu exact est lourd, et
/// redevient exacte à l'arrêt.
#[test]
fn fenetre_deplacee_sur_liaison_saturee() {
    for heavy in [false, true] {
        let mut l = Link::new();
        l.p.video_kbps = 2000;
        let mut img = Img::new(1280, 720, [40, 60, 80]);
        let mut sizes = Vec::new();
        for i in 0..30usize {
            img.rect(Rect::new(0, 0, 1280, 720), [40, 60, 80]);
            let (x, y) = (60 + i * 7, 40 + i * 4);
            if heavy {
                // Petits pavés de gris tirés au sort, impossibles à compresser sans perte.
                let mut rng = StdRng::seed_from_u64(1);
                for cy in 0..210 {
                    for cx in 0..350 {
                        img.rect(Rect::new(x + cx * 2, y + cy * 2, 2, 2), [rng.random_range(0..16u8) * 16; 3]);
                    }
                }
            } else {
                img.text(Rect::new(x, y, 700, 420), 0, 3);
            }
            // Une image sur trois passe sans attendre : la saturation ne doit pas être oubliée pour autant.
            l.p.waited_ms = if i % 3 == 0 { 0 } else { 120 };
            l.now += 100;
            sizes.push(l.send(&img));
            assert!(i < 10 || l.enc.stats().video == heavy, "image {i}, contenu lourd : {heavy}");
        }
        if heavy {
            let mean = |s: &[usize]| s.iter().sum::<usize>() / s.len();
            assert!(mean(&sizes[10..]) * 2 < mean(&sizes[1..4]), "{sizes:?}");
        }
        l.p.waited_ms = 0;
        l.now += 2000;
        l.settle();
        l.assert_exact(&img);
    }
}

/// En demi-définition, l'image reste ressemblante, le reste de l'écran exact, et tout redevient net à l'arrêt.
#[test]
fn video_en_demi_definition() {
    // Largeurs et hauteurs qui ne tombent pas juste une fois divisées par deux.
    for (w, h) in [(854, 482), (1022, 638)] {
        let mut l = Link::new();
        l.p.video_kbps = 3000;
        l.p.half = Half::Always;
        let mut img = Img::new(w, h + 80, [255, 255, 255]);
        for i in 0..30 {
            img.photo(Rect::new(0, 0, w, h), i as f32 * 0.03);
            img.rect(Rect::new(i * 10, h + 70, 9, 9), [i as u8 * 5, 0, 0]);
            l.send(&img);
        }
        assert!(l.enc.stats().video && l.enc.stats().half);
        assert!(l.psnr(&img) > 27.0, "{w}x{h} : {}", l.psnr(&img));
        l.settle();
        l.assert_exact(&img);
    }
}

/// Le débit change sans recommencer le flux, et la définition ne change qu'une fois autour du seuil.
#[test]
fn debit_change_en_cours_de_video() {
    let mut l = Link::new();
    l.p.video_kbps = 4000;
    let mut img = Img::new(1280, 720, [255, 255, 255]);
    let (mut biggest, mut changes, mut half) = (0, 0, false);
    for i in 0..90 {
        img.photo(Rect::new(0, 0, 1280, 720), i as f32 * 0.03);
        l.p.video_kbps = match i {
            0..30 => 4000,
            30..60 => 2600,
            _ => [1700, 1900][i % 2],
        };
        let n = l.send(&img);
        if (30..60).contains(&i) {
            biggest = biggest.max(n);
        }
        if i > 20 && l.enc.stats().half != half {
            half = !half;
            changes += 1;
        }
    }
    assert!(biggest < 40_000, "flux recommencé : {biggest} octets");
    assert_eq!((changes, half), (1, true));
}

#[test]
fn changement_de_resolution() {
    let mut l = Link::new();
    for (w, h) in [(800, 600), (1921, 1081), (33, 17), (1024, 768)] {
        let mut img = Img::new(w, h, [12, 200, 90]);
        img.rect(Rect::new(w / 3, h / 3, w / 4, h / 4), [1, 2, 3]);
        l.send(&img);
        l.assert_exact(&img);
    }
}

/// Suite aléatoire d'opérations : après stabilisation, l'image doit être identique au pixel près.
#[test]
fn sequence_aleatoire_toujours_exacte() {
    use rayon::prelude::*;
    (0..6u64).into_par_iter().for_each(|seed| {
        let mut rng = StdRng::seed_from_u64(seed);
        let mut l = Link::new();
        let (w, h) = (rng.random_range(200..1100), rng.random_range(150..800));
        let mut img = Img::new(w, h, [200, 210, 220]);
        for _ in 0..60 {
            l.p.budget = [usize::MAX, 4000, 30_000][rng.random_range(0..3)];
            l.p.focus = (rng.random_range(0..w), rng.random_range(0..h));
            let (x, y) = (rng.random_range(0..w - 1), rng.random_range(0..h - 1));
            let r = Rect::new(x, y, rng.random_range(1..=w - x), rng.random_range(1..=h - y));
            match rng.random_range(0..5) {
                0 => img.rect(r, rng.random()),
                1 => img.photo(r, rng.random_range(0.0..9.0)),
                2 | 3 => img.text(r, rng.random_range(0..50), rng.random_range(0..200)),
                _ => {
                    let (sx, sy) = (rng.random_range(0..=w - r.w), rng.random_range(0..=h - r.h));
                    copy_rect(&mut img.px, w, r, sx, sy);
                }
            }
            l.send(&img);
            if rng.random_bool(0.15) {
                l.settle();
                l.assert_exact(&img);
            }
        }
        l.settle();
        l.assert_exact(&img);
    });
}

/// Un changement de fenêtre sur une liaison lente : la zone du pointeur d'abord, le reste par morceaux, sans rien envoyer deux fois.
#[test]
fn grande_image_en_plusieurs_fois() {
    let mut img = Img::new(1280, 720, [250, 250, 250]);
    let mut whole = Link::new();
    whole.send(&img);
    let mut l = Link::new();
    l.send(&img);
    img.text(Rect::new(0, 0, 1280, 720), 40, 0);
    let total = whole.send(&img);
    (l.p.budget, l.p.focus) = (total / 5, (300, 400));
    let first = l.send(&img);
    assert!(first < total / 3, "{first} octets sur {total}");
    // Les abords du point visé sont arrivés, exacts ; les bords attendent.
    let here = |x: usize, y: usize| (0..200).all(|i| l.dec.pixels()[(y * 1280 + x + i) * 4..][..3] == img.px[(y * 1280 + x + i) * 4..][..3]);
    let near = [here(200, 400), here(200, 360), here(200, 24), here(1080, 690)];
    assert_eq!(near, [true, true, false, false], "{first} octets sur {total}");
    let (mut sent, mut images) = (first, 1);
    while l.enc.stats().late_tiles > 0 {
        assert_eq!(l.enc.refine_due_in(l.now), Some(0));
        l.now += 16;
        sent += l.deliver(None);
        images += 1;
    }
    l.assert_exact(&img);
    assert!((4..=8).contains(&images), "{images} images");
    assert!(sent < total * 11 / 10, "{sent} octets au lieu de {total}");
    assert_eq!(l.deliver(None), 0);
}

/// Ce qui a changé avant de partir n'est jamais envoyé dans son ancien état.
#[test]
fn reste_remplace_avant_de_partir() {
    let mut l = Link::new();
    let mut img = Img::new(1280, 720, [250, 250, 250]);
    l.send(&img);
    l.p.budget = 8000;
    img.text(Rect::new(0, 0, 1280, 720), 40, 0);
    l.send(&img);
    assert!(l.enc.stats().late_tiles > 0);
    img.rect(Rect::new(0, 0, 1280, 720), [20, 30, 40]);
    let n = l.send(&img);
    l.assert_exact(&img);
    assert!(n < 3000 && l.enc.stats().late_tiles == 0, "{n} octets");
}

/// Une photo immobile qui arrive en plusieurs fois n'est pas une vidéo, même si autre chose bouge ; une vraie vidéo est
/// reconnue bien que chaque image ne parte qu'en partie.
#[test]
fn video_reconnue_malgre_les_morceaux() {
    for moves in [false, true] {
        let mut l = Link::new();
        let mut img = Img::new(1280, 720, [250, 250, 250]);
        l.send(&img);
        l.p.budget = 20_000;
        let area = Rect::new(64, 64, 1024, 576);
        img.photo(area, 0.0);
        let mut seen = None;
        for i in 0..20 {
            if moves {
                img.photo(area, i as f32 * 0.3);
            }
            img.rect(Rect::new(1200, 700, 6, 12), [i as u8 * 9; 3]);
            l.send(&img);
            l.now += 14;
            if l.enc.stats().video {
                seen.get_or_insert(i);
            }
        }
        assert_eq!(seen.is_some_and(|i| i < 9), moves, "{seen:?}");
        l.now += 2000;
        l.settle();
        l.assert_exact(&img);
    }
}

/// Du texte qui défile plus vite que la liaison ne le transmet reste en copies et en texte exact, jamais en vidéo.
#[test]
fn defilement_sur_liaison_saturee() {
    let mut l = Link::new();
    let mut img = Img::new(1280, 720, [250, 250, 250]);
    (l.p.budget, l.p.video_kbps, l.p.waited_ms) = (4000, 2000, 60);
    let mut late = 0;
    for i in 0..40 {
        img.text(Rect::new(0, 0, 1280, 720), 40, i * 36);
        l.send(&img);
        late += l.enc.stats().late_tiles;
        assert!(!l.enc.stats().video, "image {i}");
    }
    assert!(late > 0, "liaison jamais dépassée");
    l.p.waited_ms = 0;
    l.now += 2000;
    l.settle();
    l.assert_exact(&img);
}

/// Un hôte malveillant ne doit pouvoir provoquer qu'une erreur, jamais une panique.
#[test]
fn paquets_corrompus_refuses_proprement() {
    let mut img = Img::new(500, 400, [255, 255, 255]);
    img.photo(Rect::new(0, 0, 200, 200), 0.0);
    img.text(Rect::new(200, 0, 300, 400), 0, 0);
    let all = [Rect::new(0, 0, 500, 400)];
    let pkt = Encoder::new().unwrap().encode(Some(&img.frame(&all)), &EncodeParams::default(), 0).unwrap().unwrap();
    let mut rng = StdRng::seed_from_u64(1);
    for i in 0..3000 {
        let mut bad = pkt.clone();
        for _ in 0..rng.random_range(1..6) {
            // Une fois sur deux on vise l'en-tête et le début des opérations.
            let end = if i % 2 == 0 { 64 } else { bad.len() };
            let at = rng.random_range(0..end);
            bad[at] = rng.random();
        }
        if i % 7 == 0 {
            bad.truncate(rng.random_range(0..bad.len()));
        }
        let _ = Decoder::new().unwrap().decode(&bad);
    }
    // Opérations arbitraires dans un flux zstd valide.
    for _ in 0..3000 {
        let mut raw = vec![op::RESIZE, 100, 0, 100, 0];
        for _ in 0..rng.random_range(1..8) {
            raw.push(rng.random_range(0..8));
            for _ in 0..4 {
                raw.extend_from_slice(&rng.random_range(0..120u16).to_le_bytes());
            }
            raw.extend((0..rng.random_range(0..60)).map(|_| rng.random::<u8>()));
        }
        let z = zstd::bulk::compress(&raw, 1).unwrap();
        let mut pkt = vec![0u8; 12];
        pkt.extend_from_slice(&(raw.len() as u32).to_le_bytes());
        pkt.extend_from_slice(&(z.len() as u32).to_le_bytes());
        pkt.extend_from_slice(&z);
        pkt.extend((0..200).map(|_| rng.random::<u8>()));
        let _ = Decoder::new().unwrap().decode(&pkt);
    }
}
