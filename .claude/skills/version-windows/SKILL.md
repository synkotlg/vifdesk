---
name: version-windows
description: Produire et vérifier la version Windows de Vifdesk (vifdesk.exe). À utiliser pour une nouvelle version Windows ou après un changement dans crates/platform/src/windows.
---

## Depuis Windows

Installer Rust (outils MSVC), CMake et NASM, puis `cargo build --release`. Sans NASM, la vidéo est encodée plus lentement.

## Depuis Linux

    apt install mingw-w64 cmake nasm
    rustup target add x86_64-pc-windows-gnu
    CARGO_TARGET_DIR=target/win cargo build --release --target x86_64-pc-windows-gnu --workspace --bins

Vérifier qu'aucune DLL étrangère à Windows n'est demandée ; cette commande ne doit rien afficher :

    x86_64-w64-mingw32-objdump -p target/win/x86_64-pc-windows-gnu/release/vifdesk.exe |
      grep -iE 'DLL Name: (lib|vcruntime|msvcp)'

## Vérification

`.github/workflows/windows.yml` compile une fois sur Windows (poste `compile`), puis quatre postes travaillent en parallèle :
`tests`, `bureau`, `acces` et `son`. Une version se livre quand tous sont verts.

Poste `bureau` : `scripts/verif-windows.ps1` fait cliquer et taper un
client dans une fenêtre témoin, en capture DXGI puis GDI, et compare l'image reçue à une capture
indépendante. Il vérifie aussi la priorité à la personne sur place, le dessin, et mesure la fluidité avec et
sans `platform::Boost`. Captures et journaux sont dans l'artefact `preuves`.

Poste `acces` : `scripts/verif-acces.ps1` installe le service, verrouille la session, la rouvre à distance, se retrouve devant un écran
de connexion sans personne, s'y connecte, puis retire tout. Il change le mot de passe Windows : jamais sur un vrai poste. Images et
journaux dans `preuves-acces`. L'UAC est désactivé sur ces machines : ses fenêtres passent par le même bureau sécurisé, mais n'y
sont pas essayées.

Pour rejouer un seul essai sans recompiler (3 minutes au lieu de 15) : un workflow temporaire qui prend l'artefact `essais` d'un
passage précédent (`actions/download-artifact` avec `run-id`, `github-token` et le droit `actions: read`), à retirer ensuite.

Le poste `son` du même workflow installe une carte son virtuelle, puis `scripts/verif-son.ps1` joue un la et l'écoute. Il est à
part et sans accès au dépôt, car ce pilote vient d'un tiers. S'il échoue à l'installation, c'est souvent le site du pilote.

`vifdesk version`, les Réglages et « Copier le diagnostic » donnent la révision du code : la demander avant de
chercher une panne signalée par un utilisateur.

Les serveurs de GitHub n'ont pas de carte graphique : l'accueil et la visionneuse y sont essayés avec l'OpenGL
logiciel de Mesa. Regarder les captures `accueil.png`,
`boutons-invite.png`, `boutons-sur-place.png` et `visionneuse.png` : le script ne juge pas leur contenu.
