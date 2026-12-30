//! Sonde sans interface, pour les tests et les mesures.
//!
//!   sonde hote <mot de passe> [port] [serveur] [clé]
//!   sonde client <cible> <mot de passe> [secondes] [serveur] [clé] < actions
//!   sonde fichiers <cible> <mot de passe> < actions      sans voir ni contrôler l'écran
//!   sonde adresse                dit si un serveur STUN public donne l'adresse Internet, sans l'afficher
//!   sonde joue [secondes]        joue un la sur ce poste
//!   sonde ecoute [secondes]      analyse ce que joue ce poste
//!   sonde copie LARGEUR HAUTEUR  copie une image d'essai et la garde dans le presse-papiers jusqu'à la fin de l'entrée
//!   sonde colle                  décrit ce que contient le presse-papiers
//!   sonde ensemble               capture tous les écrans en une image, deux fois de suite
//!   sonde carte [L H]            essai de chaque carte graphique pour la vidéo, comparée au processeur
//!   sonde cartes                 cartes réseau de ce poste, sans leurs adresses
//!   sonde parefeu                dit si le pare-feu Windows refuse les connexions vers ce programme
//!
//! L'hôte lit sur son entrée standard un code à laisser entrer, ou « droits SESSION ecran souris clavier... », seuls permis.
//!
//! Actions lues sur l'entrée standard, une par ligne :
//!   move X Y (0..65535) | down | up | wheel DY | key CODE_HEXA | wait MS | shot FICHIER.ppm
//!   envoie FICHIER|FICHIER... | recupere NUMERO (avec « + » à la suite du verbe : sans attendre la fin)
//!   controle (demande l'écran après « fichiers ») | listen MS | ecran N ou « tous » (ECRAN donne celui du début)
//!   clip TEXTE | latency N | pen X Y X Y ... | erase X Y X Y ... | clear
//!
//! `CADENCE=144` demande autant d'images par seconde, comme un écran rapide.

use anyhow::{Context, Result};
use std::io::BufRead;
use std::sync::mpsc::{channel, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use vifdesk_engine::client::{Me, dial, Event, RelayConfig, Session, Step, Target};
use vifdesk_engine::core::{auth::{Credential, Secret}, proto::*};
use vifdesk_engine::core::{picture::Picture, quic};
use vifdesk_engine::platform::clipboard::{Clipboard, Item};
use vifdesk_engine::platform::sound::{Recorder, Speaker};
use vifdesk_engine::{config::Config, host};

fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info,quinn=warn")).format_timestamp_millis().init();
    vifdesk_engine::platform::init();
    let a: Vec<String> = std::env::args().skip(1).collect();
    let arg = |i: usize| a.get(i).cloned().unwrap_or_default();
    let rt = vifdesk_engine::runtime()?;
    match arg(0).as_str() {
        "hote" => rt.block_on(async {
            let c = Config::load()?;
            let h = host::Host::start(
                host::HostOptions {
                    name: vifdesk_engine::platform::hostname(),
                    id: c.id,
                    identity: c.identity(),
                    port: arg(2).parse().unwrap_or(c.port),
                    secrets: vec![Secret::new(&arg(1))],
                    relay: arg(3),
                    relay_key: arg(4),
                    internet: c.internet,
                    peers: Some(c.peers()),
                    guests: c.guests.clone(),
                    rights: c.rights,
                },
                |e| {
                    if let host::HostEvent::Guest(at) = &e {
                        let _ = Config::update(|c| c.remember_guest(*at));
                    }
                    println!("evenement {e:?}");
                },
            )?;
            println!("id {} port {}", c.id, h.port());
            // Chaque ligne reçue est un code à laisser entrer.
            let h = Arc::new(h);
            let door = h.clone();
            std::thread::spawn(move || {
                for l in std::io::stdin().lock().lines().map_while(Result::ok) {
                    if let Some((session, may)) = l.strip_prefix("droits ").and_then(|l| Some((l.split(' ').next()?.parse().ok()?, l))) {
                        let on = |w: &str| may.split(' ').any(|m| m == w);
                        let r = Rights {
                            screen: on("ecran"),
                            mouse: on("souris"),
                            keyboard: on("clavier"),
                            drawing: on("dessin"),
                            clipboard: on("presse-papiers"),
                            files: on("fichiers"),
                            sound: on("son"),
                        };
                        door.set_rights(session, r);
                        println!("droits de {session} : {r:?}");
                        continue;
                    }
                    println!("laisser entrer {l} : {:?}", door.let_in(&l).map_err(|e| e.to_string()));
                }
            });
            std::future::pending::<()>().await;
            Ok(())
        }),
        "copie" => {
            let (width, height): (u32, u32) = (arg(1).parse()?, arg(2).parse()?);
            // Un dégradé, du bruit, et une moitié transparente.
            let pixel = |i: u32| {
                let (x, y) = (i % width, i / width);
                [(x * 255 / width) as u8, (y * 255 / height) as u8, (i.wrapping_mul(2_654_435_761) >> 28) as u8, if x < width / 2 { 255 } else { 128 }]
            };
            let p = Picture { width, height, rgba: (0..width * height).flat_map(pixel).collect() };
            println!("copié : {}", describe(&Item::Image(Arc::new(p.clone()))));
            // Sous X11, le contenu disparaît avec cette valeur.
            let mut clip = Clipboard::new()?;
            clip.set(&Item::Image(Arc::new(p)))?;
            let _ = std::io::stdin().lock().lines().count();
            Ok(())
        }
        "colle" => {
            let t = Instant::now();
            let i = Clipboard::new()?.read();
            println!("collé : {} en {:.0?}", describe(&i), t.elapsed());
            Ok(())
        }
        "ensemble" => {
            use vifdesk_engine::platform::{capture_all, displays, whole};
            let list = displays()?;
            let all = whole(&list).context("aucun écran")?;
            println!("{} écrans, image de {}x{}", list.len(), all.width, all.height);
            // La seconde ne marche que si la première a tout rendu.
            for n in 1..=2 {
                let mut cap = capture_all(&list)?;
                let (mut frames, mut lit, t) = (0, 0, Instant::now());
                while t.elapsed() < Duration::from_secs(2) {
                    let seen = cap.next(Duration::from_millis(250), &mut |f| {
                        lit = f.data.chunks_exact(4).step_by(97).filter(|p| p[..3] != [0; 3]).count() * 9700 / (f.width * f.height).max(1);
                    })?;
                    frames += seen as u32;
                }
                println!("capture {n} : {}, {frames} images en 2 s, {lit} % de points non noirs", cap.method());
            }
            Ok(())
        }
        "carte" => {
            let (w, h) = match &a[1..] {
                [w, h] => (w.parse()?, h.parse()?),
                _ => (1920, 1080),
            };
            if let Err(e) = vifdesk_engine::card::trial(w, h) {
                println!("{e:#}");
                std::process::exit(vifdesk_engine::card::NOTHING);
            }
            Ok(())
        }
        "cartes" => {
            let c = vifdesk_engine::platform::network_cards();
            println!("{} cartes réseau, fabricants {:02x?}", c.len(), c.iter().map(|c| &c[..3]).collect::<Vec<_>>());
            Ok(())
        }
        "parefeu" => {
            println!("bloqué : {}", vifdesk_engine::platform::firewall_blocks(47110));
            Ok(())
        }
        "adresse" => {
            let at = rt.block_on(async { vifdesk_engine::stun::mapped(&quic::bind(0, None)?).await })?;
            println!("adresse Internet trouvée, publique : {}", vifdesk_engine::stun::is_public(*at.ip()));
            Ok(())
        }
        "joue" => {
            let mut out = Speaker::open()?;
            let (end, mut n) = (Instant::now() + Duration::from_secs_f64(arg(1).parse().unwrap_or(3.0)), 0u32);
            while Instant::now() < end {
                out.play(|b| {
                    for f in b.chunks_mut(2) {
                        f.fill((n as f32 * 440.0 / 48_000.0 * std::f32::consts::TAU).sin() * 0.3);
                        n = (n + 1) % 48_000;
                    }
                })?;
            }
            Ok(())
        }
        "ecoute" => {
            let mut rec = Recorder::open()?;
            let end = Instant::now() + Duration::from_secs_f64(arg(1).parse().unwrap_or(3.0));
            let mut left = Vec::new();
            while Instant::now() < end {
                left.extend(rec.read(Duration::from_millis(200))?.iter().step_by(2));
            }
            let loud = |c: &[f32]| c.iter().any(|s| s.abs() > 0.05);
            let parts: Vec<bool> = left.chunks(480).map(loud).collect();
            let (first, last) = (parts.iter().position(|l| *l), parts.iter().rposition(|l| *l));
            let Some((first, last)) = first.zip(last) else {
                println!("écoute : silence, {} ms reçues", parts.len() * 10);
                return Ok(());
            };
            let heard = &left[first * 480..(last * 480).max(first * 480 + 480).min(left.len())];
            let ups = heard.windows(2).filter(|w| w[0] <= 0.0 && w[1] > 0.0).count();
            println!(
                "écoute : {} ms de son, {:.0} Hz, {} trous, {} ms reçues",
                (last - first + 1) * 10,
                ups as f64 * 48_000.0 / heard.len() as f64,
                parts[first..=last].iter().filter(|l| !**l).count(),
                parts.len() * 10
            );
            Ok(())
        }
        "client" | "fichiers" => {
            let purpose = if arg(0) == "client" { Purpose::Control { display: screen(&std::env::var("ECRAN").unwrap_or_default())? } } else { Purpose::Files };
            let target: Target = arg(1).parse()?;
            let relay = RelayConfig { host: arg(4), key: arg(5) };
            let (tx, rx) = channel();
            let t = Instant::now();
            let c = Config::load()?;
            let me = Me { peers: Some(c.peers()), way: Arc::new(c.way_to(&arg(1)).into()), ..Default::default() };
            let way = me.way.clone();
            let s = rt.block_on(async {
                let link = dial(&target, &relay, me, |h| println!("indication : {h:?}")).await?;
                println!("liaison {:?} vers {} en {:?}", link.via, link.addr, t.elapsed());
                let tx = Mutex::new(tx);
                link.login("sonde", Credential::Password(arg(2)), purpose, move |e| drop(tx.lock().unwrap().send(e)))
                    .await
                    .map_err(|e| anyhow::anyhow!("{e:?}"))
            })?;
            // Comme l'application : la prochaine fois, le même port évite de redonner un code.
            let _ = Config::update(|c| {
                c.remember(&arg(1), &s.host_name, None);
                c.remember_way(&arg(1), *way.lock().unwrap());
            });
            let s = Arc::new(s);
            if purpose != Purpose::Files {
                wait_frame(&rx, Duration::from_secs(5))?;
                println!("première image {:?} en {:?} chez {}", s.screen().size(), t.elapsed(), s.host_name);
            }
            if let Some(max_fps) = std::env::var("CADENCE").ok().and_then(|v| v.parse().ok()) {
                s.send(ClientMsg::Settings(Settings { max_fps, ..Default::default() }));
            }
            for line in std::io::stdin().lock().lines() {
                act(&s, &rx, &line?)?;
            }
            let secs: f64 = arg(3).parse().unwrap_or(0.0);
            if secs > 0.0 {
                let before = s.screen().stats;
                let t = Instant::now();
                // L'image déjà là au départ n'apprend rien.
                let (mut ages, mut last, mut fresh) = (Vec::new(), Some(stamp(&s, (0, 0)).0), Vec::new());
                let mut shown: Vec<Instant> = Vec::new();
                let (mut whole, mut low) = (Vec::new(), Some(stamp(&s, LOW).0));
                while t.elapsed().as_secs_f64() < secs {
                    match rx.recv_timeout(Duration::from_millis(50)) {
                        Ok(Event::Closed { why: w, .. }) => anyhow::bail!("fermé : {w}"),
                        Ok(Event::Frame) => {
                            let (end, age) = stamp(&s, LOW);
                            if low.replace(end) != Some(end) && age < 60_000 {
                                whole.push(age);
                            }
                            let (stamp, age) = stamp(&s, (0, 0));
                            if last.replace(stamp) != Some(stamp) && age < 60_000 {
                                ages.push(age);
                                if shown.last().is_some_and(|t| t.elapsed() > Duration::from_millis(250)) {
                                    fresh.push(age);
                                }
                                shown.push(Instant::now());
                            }
                        }
                        _ => {}
                    }
                }
                ages.sort_unstable();
                if !ages.is_empty() {
                    println!(
                        "mire : {:.0} images différentes/s, âge médian {} ms, 95e centile {} ms",
                        ages.len() as f64 / secs,
                        ages[ages.len() / 2],
                        ages[ages.len() * 95 / 100]
                    );
                    // Ce que l'oeil remarque : des images espacées irrégulièrement, et les arrêts.
                    let mut gaps: Vec<f64> = shown.windows(2).map(|w| (w[1] - w[0]).as_secs_f64() * 1000.0).collect();
                    gaps.sort_by(f64::total_cmp);
                    if let Some(max) = gaps.last() {
                        println!(
                            "régularité : 95e centile {:.0} ms entre deux images, plus long arrêt {max:.0} ms, {} arrêts de plus de 50 ms",
                            gaps[gaps.len() * 95 / 100],
                            gaps.iter().filter(|g| **g > 50.0).count()
                        );
                    }
                }
                whole.sort_unstable();
                if !whole.is_empty() {
                    println!("bas de l'image : âge médian {} ms, 95e centile {} ms", whole[whole.len() / 2], whole[whole.len() * 95 / 100]);
                }
                fresh.sort_unstable();
                if fresh.len() > 2 {
                    let (mid, max) = (fresh[fresh.len() / 2], fresh[fresh.len() - 1]);
                    println!("après un calme : première image en {mid} ms (médiane), au pire {max} ms ({} mesures)", fresh.len());
                }
                let a = s.screen().stats;
                let n = a.frames - before.frames;
                println!(
                    "{:.1} images/s, {:.0} kb/s, décodage {:.2} ms/image, rtt {:?}",
                    n as f64 / secs,
                    (a.bytes - before.bytes) as f64 * 8.0 / 1000.0 / secs,
                    (a.decode - before.decode).as_secs_f64() * 1000.0 / n.max(1) as f64,
                    s.rtt(),
                );
            }
            let (packets, wait) = s.sound();
            if packets > 0 {
                println!("son : {packets} paquets, réserve {wait} ms");
            }
            drop(s);
            std::thread::sleep(Duration::from_millis(100));
            Ok(())
        }
        _ => anyhow::bail!("usage : voir l'en-tête du fichier"),
    }
}

/// Contenu, avec de quoi comparer deux images.
fn describe(i: &Item) -> String {
    match i {
        Item::Image(p) => {
            let sum = p.rgba.iter().fold(0u32, |a, b| a.rotate_left(5).wrapping_add(*b as u32));
            format!("image {}x{}, somme {sum:08x}", p.width, p.height)
        }
        i => format!("{i:?}"),
    }
}

/// Second repère de `mire`, dans la partie de l'image qui part en dernier.
const LOW: (usize, usize) = (1200, 832);

/// Heure affichée par `mire` dans l'image reçue, et temps écoulé depuis, en millisecondes.
fn stamp(s: &Session, (x, y): (usize, usize)) -> (u64, u64) {
    let g = s.screen();
    let (w, h) = g.size();
    if w < x + 24 * 16 || h < y + 16 {
        return (0, u64::MAX);
    }
    let px = g.pixels();
    let shown = (0..24).filter(|b| px[((y + 8) * w + x + b * 16 + 8) * 4 + 1] > 127).fold(0u64, |v, b| v | 1 << b);
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64);
    (shown, now.wrapping_sub(shown) & 0xFF_FFFF)
}

fn wait_frame(rx: &std::sync::mpsc::Receiver<Event>, max: Duration) -> Result<bool> {
    let end = Instant::now() + max;
    loop {
        match rx.recv_timeout(end.saturating_duration_since(Instant::now())) {
            Ok(Event::Frame) => return Ok(true),
            Ok(Event::Closed { why: w, .. }) => anyhow::bail!("fermé : {w}"),
            Ok(Event::Notice(n)) => println!("avis : {n}"),
            Ok(Event::Rights(r)) => println!("permis : {r:?}"),
            Ok(Event::Displays { list, current, all }) => {
                let list: Vec<_> = list.iter().map(|d| format!("{} {}x{}", d.name, d.width, d.height)).collect();
                println!("écrans : {}, montre {current}, ensemble {all:?}", list.join(", "));
            }
            Ok(Event::Cards(c)) => println!("cartes réseau : {}", c.len()),
            Ok(Event::Secure(on)) => println!("accès complet : {on}"),
            Ok(Event::Offer(o)) => println!("copiés sur l'hôte : {o:?}"),
            Ok(Event::LocalControl(on)) => println!("main {}", if on { "prise sur place" } else { "rendue" }),
            Ok(_) => {}
            Err(RecvTimeoutError::Timeout) => return Ok(false),
            Err(e) => return Err(e.into()),
        }
    }
}

/// Numéro d'écran à partir de 1, ou « tous ».
fn screen(s: &str) -> Result<u8> {
    Ok(match s {
        "" => 0,
        "tous" => ALL_DISPLAYS,
        n => n.parse::<u8>()?.saturating_sub(1),
    })
}

fn act(s: &Session, rx: &std::sync::mpsc::Receiver<Event>, line: &str) -> Result<()> {
    let (cmd, rest) = line.split_once(' ').unwrap_or((line, ""));
    match cmd {
        "" => {}
        "controle" => s.take_control(),
        "move" => {
            let (x, y) = rest.split_once(' ').context("move X Y")?;
            s.send(ClientMsg::MouseMove { x: x.parse()?, y: y.parse()? });
        }
        "down" | "up" => s.send(ClientMsg::MouseButton { button: MouseButton::Left, down: cmd == "down" }),
        "wheel" => s.send(ClientMsg::Wheel { dx: 0, dy: rest.parse()? }),
        "key" => {
            let scancode = u16::from_str_radix(rest, 16)?;
            s.send(ClientMsg::Key { scancode, down: true });
            s.send(ClientMsg::Key { scancode, down: false });
        }
        "attention" => s.send(ClientMsg::SecureAttention),
        "ecran" => s.send(ClientMsg::SelectDisplay(screen(rest)?)),
        // Lettres et chiffres, sur un clavier américain.
        "type" => {
            const ROWS: [(&str, u16); 4] = [("1234567890", 0x02), ("qwertyuiop", 0x10), ("asdfghjkl", 0x1E), ("zxcvbnm", 0x2C)];
            for c in rest.chars() {
                let at = |(row, first): &(&str, u16)| Some(first + row.find(c.to_ascii_lowercase())? as u16);
                let scancode = ROWS.iter().find_map(at).context("caractère non prévu")?;
                let shift = |down| c.is_uppercase().then(|| s.send(ClientMsg::Key { scancode: 0x2A, down }));
                shift(true);
                s.send(ClientMsg::Key { scancode, down: true });
                s.send(ClientMsg::Key { scancode, down: false });
                shift(false);
                std::thread::sleep(Duration::from_millis(40));
            }
        }
        // Envoie des fichiers, séparés par « | », ou récupère ceux qui sont copiés sur l'hôte. Durée et débit affichés.
        "envoie" | "recupere" => {
            let id = match cmd {
                "envoie" => s.push(rest.split('|').map(Into::into).collect()),
                _ => s.pull(rest.parse()?),
            };
            let (t, mut shown, mut from) = (Instant::now(), Instant::now(), None);
            loop {
                match rx.recv()? {
                    Event::Transfer { id: i, step } if i == id => match step {
                        Step::Running(p) => {
                            let from = *from.get_or_insert(p.done);
                            if shown.elapsed() > Duration::from_secs(1) || p.done == from {
                                shown = Instant::now();
                                println!("  {} {}/{} : {} sur {}, {} Mo/s", p.name, p.index, p.count, p.done, p.total, p.speed / 1_000_000);
                            }
                        }
                        Step::Done(d) => {
                            let sent = d.bytes - from.unwrap_or(0);
                            let secs = t.elapsed().as_secs_f64();
                            println!("{cmd} : {} fichiers, {sent} octets en {secs:.2} s, {:.1} Mo/s {:?}", d.count, sent as f64 / secs / 1e6, d.paths);
                            break;
                        }
                        Step::Waiting => println!("  en attente"),
                        end => {
                            println!("{cmd} : {end:?}");
                            break;
                        }
                    },
                    Event::Closed { why, .. } => println!("fermé : {why}"),
                    _ => {}
                }
            }
        }
        // Même chose sans attendre la fin, pour mesurer le reste pendant ce temps.
        "envoie+" => drop(s.push(rest.split('|').map(Into::into).collect())),
        "recupere+" => drop(s.pull(rest.parse()?)),
        "clip" => s.send(ClientMsg::Clipboard(rest.into())),
        "pen" | "erase" => {
            let v = rest.split(' ').map(|v| v.parse()).collect::<Result<Vec<u16>, _>>()?;
            let points = v.chunks_exact(2).map(|p| (p[0], p[1])).collect();
            let tool = if cmd == "pen" { Tool::Pen } else { Tool::Eraser };
            s.send(ClientMsg::Draw { tool, start: true, points });
        }
        "clear" => s.send(ClientMsg::ClearDrawing),
        // Affiche ce qui arrive pendant ce temps.
        "listen" => {
            let end = Instant::now() + Duration::from_millis(rest.parse()?);
            while Instant::now() < end {
                wait_frame(rx, end.saturating_duration_since(Instant::now()))?;
            }
        }
        "wait" => std::thread::sleep(Duration::from_millis(rest.parse()?)),
        "shot" => {
            let g = s.screen();
            let (w, h) = g.size();
            let mut out = format!("P6 {w} {h} 255\n").into_bytes();
            g.pixels().chunks_exact(4).for_each(|p| out.extend([p[2], p[1], p[0]]));
            std::fs::write(rest, out)?;
        }
        // Temps entre l'envoi d'une touche et l'arrivée, décodée, de l'image qui en résulte.
        "latency" => {
            let mut v = Vec::new();
            for i in 0..rest.parse::<usize>()? {
                while wait_frame(rx, Duration::from_millis(120))? {}
                let t = Instant::now();
                let scancode = [0x1E, 0x30][i % 2];
                s.send(ClientMsg::Key { scancode, down: true });
                if wait_frame(rx, Duration::from_millis(500))? {
                    v.push(t.elapsed().as_secs_f64() * 1000.0);
                }
                s.send(ClientMsg::Key { scancode, down: false });
            }
            v.sort_by(f64::total_cmp);
            anyhow::ensure!(!v.is_empty(), "aucune réaction de l'hôte");
            println!(
                "latence touche -> image décodée : médiane {:.1} ms, 95e centile {:.1} ms ({} mesures)",
                v[v.len() / 2],
                v[v.len() * 95 / 100],
                v.len()
            );
        }
        _ => anyhow::bail!("action inconnue : {cmd}"),
    }
    Ok(())
}
