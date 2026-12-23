//! Pare-feu Windows : dit si les règles en place refusent les connexions entrantes vers ce programme.
//! La lecture se fait dans `windows/mod.rs` ; la décision est ici, pour être testée partout.

/// Règle active pour les connexions entrantes.
#[derive(Clone, Debug, Default)]
pub struct Rule {
    /// Chemin du programme visé ; vide pour tous.
    pub app: String,
    /// Réservée à un service ou à une application du Store : ne concerne jamais Vifdesk.
    pub other: bool,
    /// Un bit par type de réseau.
    pub profiles: i32,
    /// 17 pour l'UDP, 256 pour tous.
    pub protocol: i32,
    /// « * », vide, ou une liste de ports et de plages.
    pub ports: String,
    pub allow: bool,
}

/// Type de réseau en service sur ce poste : domaine, privé ou public.
#[derive(Clone, Copy, Debug)]
pub struct Profile {
    pub bit: i32,
    pub enabled: bool,
    /// « Bloquer toutes les connexions entrantes », même autorisées.
    pub block_all: bool,
    /// Ce qui arrive sans aucune règle.
    pub allow_default: bool,
}

impl Rule {
    fn covers(&self, exe: &[String], port: u16, profile: i32) -> bool {
        let in_ports = || {
            let one = |p: &str| match p.trim().split_once('-') {
                Some((a, b)) => a.parse().is_ok_and(|a: u16| a <= port) && b.parse().is_ok_and(|b: u16| port <= b),
                None => p.trim() == "*" || p.trim().parse() == Ok(port),
            };
            self.ports.is_empty() || self.ports.split(',').any(one)
        };
        !self.other
            && self.profiles & profile != 0
            && matches!(self.protocol, 17 | 256)
            && (self.app.is_empty() || exe.iter().any(|e| e.to_lowercase() == self.app.to_lowercase()))
            && in_ports()
    }
}

/// Règle réservée à un service ou à une application du Store. Windows ne remplit pas toujours l'identifiant
/// `package` de ces dernières, qui semblent alors autoriser tout le monde ; leur nom les trahit.
pub fn is_other(name: &str, service: &str, package: &str) -> bool {
    !service.is_empty() || !package.is_empty() || name.starts_with("@{")
}

/// Vrai seulement si les connexions sont refusées sur tous les réseaux en service.
/// `exe` : les écritures possibles du chemin de ce programme.
pub fn blocks(profiles: &[Profile], rules: &[Rule], exe: &[String], port: u16) -> bool {
    let blocked = |p: &Profile| {
        let mut found = rules.iter().filter(|r| r.covers(exe, port, p.bit)).peekable();
        // Un refus l'emporte sur une autorisation.
        p.enabled && (p.block_all || if found.peek().is_some() { found.any(|r| !r.allow) } else { !p.allow_default })
    };
    !profiles.is_empty() && profiles.iter().all(blocked)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PRIVATE: i32 = 2;
    const PUBLIC: i32 = 4;

    #[test]
    fn regles_du_pare_feu() {
        let exe = [r"C:\Users\Zoé\Downloads\vifdesk.exe".to_owned()];
        let on = |bit| Profile { bit, enabled: true, block_all: false, allow_default: false };
        let rule = |profiles, allow| Rule { app: r"c:\users\zoé\downloads\VIFDESK.exe".into(), profiles, protocol: 17, ports: "*".into(), allow, ..Rule::default() };
        let blocked = |p: &[Profile], r: &[Rule]| blocks(p, r, &exe, 47110);
        // Aucune règle : Windows refuse par défaut, sauf pare-feu éteint ou réglé autrement.
        assert!(blocked(&[on(PRIVATE)], &[]));
        assert!(!blocked(&[Profile { enabled: false, ..on(PRIVATE) }], &[]));
        assert!(!blocked(&[Profile { allow_default: true, ..on(PRIVATE) }], &[]));
        assert!(!blocked(&[], &[]));
        // Autorisé en privé seulement, alors que le réseau est public : le cas le plus courant.
        assert!(!blocked(&[on(PRIVATE)], &[rule(PRIVATE, true)]));
        assert!(blocked(&[on(PUBLIC)], &[rule(PRIVATE, true)]));
        assert!(!blocked(&[on(PUBLIC), on(PRIVATE)], &[rule(PRIVATE, true)]));
        // Un refus l'emporte, comme « Bloquer toutes les connexions ».
        assert!(blocked(&[on(PRIVATE)], &[rule(PRIVATE, true), rule(PRIVATE, false)]));
        assert!(blocked(&[Profile { block_all: true, ..on(PRIVATE) }], &[rule(PRIVATE, true)]));
        // Règles qui ne nous concernent pas : autre programme, application du Store, TCP, autre port.
        let all = Rule { app: String::new(), ..rule(PRIVATE, true) };
        for r in [
            Rule { app: r"C:\Users\Zoé\Downloads\vifdesk (1).exe".into(), ..rule(PRIVATE, true) },
            Rule { other: true, ..all.clone() },
            Rule { protocol: 6, ..all.clone() },
            Rule { ports: "80,5000-5010".into(), ..all.clone() },
        ] {
            assert!(blocked(&[on(PRIVATE)], &[r]));
        }
        assert!(!blocked(&[on(PRIVATE)], &[Rule { ports: "80, 47000-48000".into(), ..all.clone() }]));
        assert!(!blocked(&[on(PRIVATE)], &[Rule { protocol: 256, ports: String::new(), ..all }]));
        // Noms relevés sous Windows Server 2025.
        assert!(is_other("@{Microsoft.AAD.BrokerPlugin_1000.19580.1000.2_neutral_neutral_cw5n1h2txyewy?ms-resource://Microsoft.AAD.BrokerPlugin/resources/PackageDisplayName}", "", ""));
        assert!(!is_other("HNS Container Networking - DNS (UDP-In)", "", "") && !is_other("vifdesk.exe", "", ""));
    }
}
