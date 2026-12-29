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

## Livraison

1. Tous les postes de `windows.yml` verts, prendre `vifdesk.exe` dans l'artefact `vifdesk-windows` : lui seul connaît sa révision.
2. L'ajouter dans `versions/0.N`, avec sa ligne et son empreinte dans `versions/LISEZMOI.md`.
3. Pousser sur `main` : `publication.yml` signe et publie, puis un ancien Vifdesk se met à jour depuis GitHub sur un vrai
   Windows (`scripts/verif-publication.ps1`). Vérifier que ce passage est vert en entier.

Clé de signature, à créer une seule fois, par le propriétaire du dépôt et sans jamais la montrer à personne. Dans PowerShell, cette ligne
la met dans le presse-papiers :

    $b = New-Object byte[] 32; [Security.Cryptography.RandomNumberGenerator]::Create().GetBytes($b); Set-Clipboard ([Convert]::ToBase64String($b))

Puis, sur GitHub : Settings, Environments, publication, « Add environment secret », nom `CLE_SIGNATURE`. Le passage suivant de
`publication.yml` affiche la clé publique, à inscrire dans `crates/engine/assets/cles-publiques.txt`. Dans le même environnement,
« Required reviewers » fait demander l'accord du propriétaire à chaque publication.

## Vérification

`.github/workflows/windows.yml` compile une fois sur Windows (poste `compile`), puis les autres travaillent en parallèle :
`tests`, `bureau`, `acces`, `maj`, `installation` et `son`. Une version se livre quand tous sont verts.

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

Poste `maj` : `scripts/verif-maj.ps1` publie sur un serveur local des versions signées par une clé d'essai, et vérifie que le programme
se remplace pendant qu'il tourne, attend le départ d'un invité, refuse une annonce mal signée, et que le service revient en arrière
devant une version qui ne démarre pas. Preuves dans `preuves-maj`.

Poste `installation` : `scripts/verif-installation.ps1` clique dans le menu d'installation, contrôle les raccourcis, le registre et le
service, essaie la barre de titre (agrandir, glisser, étirer, fermer), puis désinstalle et cherche ce qui resterait. Les clics visent
des positions fixes : à recaler quand la fenêtre change. Images dans `preuves-installation`.

Le poste `son` du même workflow installe une carte son virtuelle, puis `scripts/verif-son.ps1` joue un la et l'écoute. Il est à
part et sans accès au dépôt, car ce pilote vient d'un tiers. S'il échoue à l'installation, c'est souvent le site du pilote.

`vifdesk version`, les Réglages et « Copier le diagnostic » donnent la révision du code : la demander avant de
chercher une panne signalée par un utilisateur.

Les serveurs de GitHub n'ont pas de carte graphique : l'accueil et la visionneuse y sont essayés avec l'OpenGL
logiciel de Mesa. Regarder les captures `accueil.png`,
`boutons-invite.png`, `boutons-sur-place.png` et `visionneuse.png` : le script ne juge pas leur contenu.
