//! Vidéo encodée par la carte graphique : permission, premier essai dans un programme à part, et bilan.
//!
//! Un pilote graphique défaillant emporte avec lui le programme qui l'emploie, donc l'accès à distance. Le premier essai se
//! fait pour cela dans un second Vifdesk (`vifdesk carte`) : s'il plante ou se fige, le processeur garde la vidéo.

use anyhow::{anyhow, bail, ensure, Context, Result};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use vifdesk_core::codec::hardware::{survey, Cards, Hardware};
use vifdesk_platform as platform;

/// Durée laissée au programme d'essai.
const PATIENCE: Duration = Duration::from_secs(20);

pub struct CardUse {
    allowed: AtomicBool,
    verdict: Mutex<String>,
}

pub static CARD: CardUse = CardUse { allowed: AtomicBool::new(true), verdict: Mutex::new(String::new()) };

impl CardUse {
    pub fn allow(&self, on: bool) {
        self.allowed.store(on, Ordering::Relaxed);
    }

    pub fn allowed(&self) -> bool {
        self.allowed.load(Ordering::Relaxed)
    }

    /// Ce qu'a donné le dernier essai. Vide tant qu'aucune vidéo n'a duré assez longtemps.
    pub fn verdict(&self) -> String {
        self.verdict.lock().unwrap().clone()
    }

    pub(crate) fn report(&self, verdict: String) {
        *self.verdict.lock().unwrap() = verdict;
    }
}

/// Cartes de ce poste, si elles sont permises.
pub(crate) fn cards() -> Option<Arc<dyn Cards>> {
    Some(Arc::new(Checked(platform::video_cards().filter(|_| CARD.allowed())?)))
}

/// Cartes employées seulement si le programme d'essai en est revenu.
struct Checked(Arc<dyn Cards>);

impl Cards for Checked {
    fn count(&self) -> Result<usize> {
        static SAFE: OnceLock<Result<(), String>> = OnceLock::new();
        let run = || {
            let mut c = Command::new(std::env::current_exe()?);
            c.arg("carte");
            log::info!("essai du pilote vidéo dans un programme à part");
            let start = Instant::now();
            let r = rehearse(c, PATIENCE);
            log::info!("programme d'essai terminé en {:.1} s", start.elapsed().as_secs_f32());
            r
        };
        SAFE.get_or_init(|| run().map_err(|e| format!("{e:#}"))).clone().map_err(|e| anyhow!(e))?;
        self.0.count()
    }

    fn slack(&self) -> f32 {
        self.0.slack()
    }

    fn open(&self, n: usize, w: usize, h: usize, bps: u32) -> Result<Box<dyn Hardware>> {
        self.0.open(n, w, h, bps)
    }
}

/// Lance l'essai dans un programme à part et attend sa fin. Une carte lente ou occupée n'est pas un danger : la suite, faite
/// ici sur la vraie vidéo, dira pourquoi elle ne convient pas, et pourra recommencer plus tard.
fn rehearse(mut c: Command, patience: Duration) -> Result<()> {
    c.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    platform::no_window(&mut c);
    let mut child = c.spawn().context("programme d'essai")?;
    let start = Instant::now();
    loop {
        match child.try_wait()? {
            Some(s) if s.success() || s.code() == Some(NOTHING) => return Ok(()),
            Some(s) => bail!("le pilote a fait planter le programme d'essai ({s})"),
            None if start.elapsed() > patience => {
                let _ = child.kill();
                let _ = child.wait();
                bail!("le pilote n'a pas répondu au programme d'essai");
            }
            None => std::thread::sleep(Duration::from_millis(50)),
        }
    }
}

/// Code de sortie de `vifdesk carte` quand aucune carte ne convient. À distinguer d'un plantage : sous Windows, un programme C++
/// qui abandonne sort avec le code 3, et une erreur de Vifdesk donne 1.
pub const NOTHING: i32 = 40;

/// Essaie chaque carte, sans passer par un programme à part, et écrit les résultats. `VIFDESK_ENCODEUR=panne` simule un pilote
/// qui plante.
pub fn trial(w: usize, h: usize) -> Result<()> {
    platform::crash_quietly();
    if std::env::var("VIFDESK_ENCODEUR").is_ok_and(|v| v == "panne") {
        std::process::abort();
    }
    let cards = platform::video_cards().context("Vifdesk ne sait pas employer la carte graphique sur ce système")?;
    println!("{} encodeur(s) de carte graphique", cards.count()?);
    let mut fit = false;
    for r in survey(&*cards, w, h, 8000)? {
        match r {
            Ok((name, ms)) => {
                fit = true;
                println!("{name} : {ms:.1} ms par image de {w}x{h}");
            }
            Err(e) => println!("refusé : {e:#}"),
        }
    }
    ensure!(fit, "aucune carte de ce poste ne convient");
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn plantage_et_blocage_ecartent_la_carte() {
        let run = |script: &str| {
            let mut c = Command::new("sh");
            c.args(["-c", script]);
            rehearse(c, Duration::from_millis(400)).map_err(|e| e.to_string())
        };
        assert!(run("exit 0").is_ok());
        assert!(run(&format!("exit {NOTHING}")).is_ok());
        assert!(run("exit 3").unwrap_err().contains("planter"));
        assert!(run("kill -SEGV $$").unwrap_err().contains("planter"));
        let start = Instant::now();
        assert!(run("exec sleep 30").unwrap_err().contains("pas répondu"));
        assert!(start.elapsed() < Duration::from_secs(5));
    }
}
