//! Transmission du son : l'hôte écoute ce que joue le poste, le client le restitue.
//!
//! Aucun thread ne tourne quand rien ne joue : celui de l'hôte attend le système, celui du client attend un paquet.

use crate::flow::Flow;
use std::net::{IpAddr, UdpSocket};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use vifdesk_core::proto::Quality;
use vifdesk_core::quinn::Connection;
use vifdesk_core::rescue::{self, Loss};
use vifdesk_core::sound::{Encoder, Listener};
use vifdesk_platform::sound::{Recorder, Speaker};

/// Un appareil refusé ou débranché est redemandé à ce rythme.
const RETRY: Duration = Duration::from_secs(3);
/// L'appareil du client est rendu après ce silence.
const REST: Duration = Duration::from_secs(2);

/// Vrai si l'adresse est l'une des nôtres : écouter ce qu'on joue soi-même tournerait en rond.
fn ourselves(ip: IpAddr) -> bool {
    std::env::var_os("VIFDESK_SON_LOCAL").is_none() && (ip.is_loopback() || UdpSocket::bind((ip, 0)).is_ok())
}

/// Côté hôte : envoie le son du poste tant que le client peut et veut l'entendre.
pub(crate) fn send(conn: Connection, flow: Arc<Flow>) {
    if ourselves(conn.remote_address().ip().to_canonical()) {
        log::info!("son : client sur ce même poste, rien à transmettre");
        return;
    }
    let run = move || {
        let mut told = String::new();
        while flow.heard() {
            if let Err(e) = listen(&conn, &flow) {
                let e = format!("{e:#}");
                if e != told {
                    log::warn!("son : {e}");
                    told = e;
                }
                flow.pause(RETRY);
            }
        }
    };
    std::thread::Builder::new().name("vifdesk-sound".into()).spawn(run).expect("création de thread");
}

fn listen(conn: &Connection, flow: &Flow) -> anyhow::Result<()> {
    let (mut rec, mut enc, mut loss) = (Recorder::open()?, Encoder::new()?, Loss::default());
    log::info!("son : écoute de ce poste");
    let (mut playing, mut quality) = (false, Quality::Auto);
    while flow.hears() {
        let q = flow.view().1.quality;
        if q != quality {
            enc.set_kbps(if q == Quality::Speed { 48 } else { 96 })?;
            quality = q;
        }
        // Assez court pour finir proprement un son qui s'arrête, assez long pour ne rien coûter en silence.
        let pcm = rec.read(if playing { Duration::from_millis(60) } else { Duration::from_secs(1) })?;
        let twice = loss.of(conn) > 0.002;
        let out = |p| rescue::aside(conn, p);
        if pcm.is_empty() && playing {
            enc.finish(twice, out)?;
        } else {
            enc.push(pcm, twice, out)?;
        }
        playing = !pcm.is_empty();
    }
    Ok(())
}

#[derive(Default)]
struct State {
    listener: Option<Listener>,
    stop: bool,
    /// Paquets reçus, pour les mesures.
    packets: u64,
}

/// Côté client : joue ce qui arrive. Rien n'est ouvert avant le premier paquet.
#[derive(Clone, Default)]
pub(crate) struct Ear(Arc<(Mutex<State>, Condvar)>);

impl Ear {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.0 .0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn packet(&self, p: &[u8]) {
        let mut s = self.lock();
        if s.stop {
            return;
        }
        if s.listener.is_none() {
            match Listener::new() {
                Ok(l) => s.listener = Some(l),
                Err(e) => {
                    log::warn!("son : {e:#}");
                    s.stop = true;
                    return;
                }
            }
            let ear = self.clone();
            std::thread::Builder::new().name("vifdesk-speaker".into()).spawn(move || ear.run()).expect("création de thread");
        }
        s.packets += 1;
        if let Some(l) = &mut s.listener {
            l.packet(p);
            if l.starting() {
                self.0 .1.notify_all();
            }
        }
    }

    pub fn stop(&self) {
        self.lock().stop = true;
        self.0 .1.notify_all();
    }

    /// Paquets reçus depuis le début, et retard ajouté par la réserve en ms.
    pub fn stats(&self) -> (u64, usize) {
        let s = self.lock();
        (s.packets, s.listener.as_ref().map_or(0, Listener::delay_ms))
    }

    fn run(self) {
        let mut told = String::new();
        loop {
            let quiet = |s: &mut State| !s.stop && s.listener.as_ref().is_none_or(|l| l.idle() && !l.starting());
            let Ok(s) = self.0 .1.wait_while(self.lock(), quiet) else { return };
            if s.stop {
                return;
            }
            drop(s);
            if let Err(e) = self.play() {
                let e = format!("{e:#}");
                if e != told {
                    log::warn!("son : {e}");
                    told = e;
                }
                let mut s = self.0 .1.wait_timeout_while(self.lock(), RETRY, |s| !s.stop).unwrap_or_else(|e| e.into_inner()).0;
                // Ce qui est arrivé entre-temps est trop vieux.
                if !s.stop {
                    s.listener = Listener::new().ok();
                }
            }
        }
    }

    /// Joue jusqu'à un silence de quelques secondes.
    fn play(&self) -> anyhow::Result<()> {
        let mut speaker = Speaker::open()?;
        log::info!("son : lecture sur ce poste");
        let (mut heard, mut waiting) = (Instant::now(), None);
        loop {
            let mut stop = false;
            speaker.play(|out| {
                let mut s = self.lock();
                stop = s.stop;
                let Some(l) = &mut s.listener else { return };
                if l.starting() {
                    // Un son très court ne remplira jamais la réserve.
                    if waiting.get_or_insert_with(Instant::now).elapsed() > Duration::from_millis(120) {
                        l.start();
                    }
                } else {
                    waiting = None;
                }
                l.fill(out);
                if !l.idle() {
                    heard = Instant::now();
                }
            })?;
            if stop || heard.elapsed() > REST {
                return Ok(());
            }
        }
    }
}
