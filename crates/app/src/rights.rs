//! Boutons des autorisations, communs à l'accueil et aux réglages.

use crate::theme::{self, icon};
use vifdesk_engine::core::proto::Rights;

struct Right {
    icon: &'static str,
    name: &'static str,
    /// Suite de « L'autre poste ... ».
    does: &'static str,
    get: fn(&mut Rights) -> &mut bool,
    /// N'a de sens qu'avec l'écran.
    seen: bool,
}

const ALL: [Right; 7] = [
    Right { icon: icon::MONITOR, name: "Écran", does: "voit l'écran de ce PC", get: |r| &mut r.screen, seen: false },
    Right { icon: icon::MOUSE, name: "Souris", does: "déplace la souris et clique", get: |r| &mut r.mouse, seen: true },
    Right { icon: icon::KEYBOARD, name: "Clavier", does: "tape au clavier", get: |r| &mut r.keyboard, seen: true },
    Right { icon: icon::PENCIL, name: "Dessin", does: "dessine sur l'écran", get: |r| &mut r.drawing, seen: true },
    Right { icon: icon::CLIPBOARD, name: "Presse-papiers", does: "partage les textes copiés", get: |r| &mut r.clipboard, seen: false },
    Right { icon: icon::FILES, name: "Fichiers", does: "envoie des fichiers et récupère ceux copiés ici", get: |r| &mut r.files, seen: false },
    Right { icon: icon::SOUND, name: "Son", does: "entend le son de ce PC", get: |r| &mut r.sound, seen: false },
];

/// Un bouton par autorisation. `control` : faux pour une session de fichiers. Vrai si l'une vient de changer.
pub fn buttons(ui: &mut egui::Ui, rights: &mut Rights, control: bool) -> bool {
    let mut changed = false;
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = egui::vec2(6.0, 6.0);
        for r in ALL.iter().filter(|r| control || r.name == "Fichiers") {
            let idle = (r.seen && !rights.screen).then_some("Sans effet tant que l'écran n'est pas permis");
            let on = (r.get)(rights);
            let tip = if *on { format!("Permis : {}. Cliquer pour l'interdire", r.does) } else { format!("Interdit : {}. Cliquer pour le permettre", r.does) };
            if theme::permission(ui, r.icon, r.name, *on, &tip, idle) {
                *on = !*on;
                changed = true;
            }
        }
    });
    changed
}

/// Noms de ce qui est permis dans `a` et pas dans `b`.
pub fn missing(mut a: Rights, mut b: Rights) -> Vec<String> {
    ALL.iter().filter(|r| *(r.get)(&mut a) && !*(r.get)(&mut b)).map(|r| r.name.to_lowercase()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn differences() {
        let all = Rights::default();
        assert!(missing(all, all).is_empty());
        assert_eq!(missing(all, Rights { mouse: false, sound: false, ..all }), ["souris", "son"]);
        // Sans l'écran, ce qui agit dessus disparaît aussi.
        assert_eq!(missing(all, Rights { screen: false, ..all }.during(true)), ["écran", "souris", "clavier", "dessin"]);
        assert_eq!(missing(all.during(false), Rights { files: false, ..all }.during(false)), ["fichiers"]);
    }
}
