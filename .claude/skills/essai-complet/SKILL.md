---
name: essai-complet
description: Essayer Vifdesk de bout en bout sous Linux sans écran (hôte et client réels sur des écrans virtuels, latence, vidéo, presse-papiers). À utiliser après tout changement du codec, du débit, de la capture ou de l'interface.
---

Outils : `xvfb openbox xterm xdotool xclip imagemagick`.

1. Compiler : `cargo build --profile fast --workspace --bins --examples`. Binaires dans `target/fast`.
2. Poste contrôlé sur `:11` (attendre une seconde après le lancement de Xvfb, sinon les frappes sont perdues) :

       Xvfb :11 -screen 0 1920x1080x24 &
       DISPLAY=:11 openbox & DISPLAY=:11 xterm &
       DISPLAY=:11 VIFDESK_DIR=/tmp/hote target/fast/examples/sonde hote motdepasse-essai 47110 &

3. Client sans interface, avec les actions sur l'entrée standard :

       printf 'latency 30\nshot /tmp/vue.ppm\n' |
         VIFDESK_DIR=/tmp/client target/fast/examples/sonde client 127.0.0.1 motdepasse-essai 5

   `latency` mesure de la touche envoyée à l'image décodée. L'écran doit être calme et une fenêtre de
   saisie active. Référence sur la même machine : environ 2 ms.
4. Fluidité : `DISPLAY=:11 target/fast/examples/mire 1280 720 60 30 video` (ou `page`, `fenetre`), puis client avec
   une durée en dernier argument. Il affiche les images différentes par seconde, l'âge de l'image reçue et la régularité
   (plus long arrêt, nombre d'arrêts de plus de 50 ms) : c'est elle que l'oeil remarque, plus que la moyenne.
   Passer par une liaison simulée, `lien PORT 127.0.0.1:47110 DELAI GIGUE PERTES DEBIT TAMPON` :
   Wi-Fi `2 8 0.5 60 100`, Wi-Fi faible `3 30 2 25 100`, fibre `10 3 0.3 50 100`, envoi lent `20 5 0.3 8 150`,
   très lent `20 5 0.3 1 150`. Refaire aussi `latency` sur le Wi-Fi faible : les touches se perdent comme les images.
   Modes `reprise` (défilement avec des pauses) et `bascule` (page entière qui change) : `sonde` donne alors l'image qui suit un calme,
   et l'âge du bas de l'image, qui part en dernier si la souris est en haut (`move X Y` sur l'entrée la place). `CADENCE=144` sur
   `sonde client` demande plus de 60 images par seconde. `LIEN_ARRETS="2000 80"` et `LIEN_CREUX="4000 1000 4"` sur `lien` : Wi-Fi qui
   s'arrête, débit qui tombe.
   Les résultats varient d'un essai à l'autre : en faire deux avant de conclure, et au moins vingt pour un débit de fichier sur un
   Wi-Fi irrégulier (du simple au triple d'une fois sur l'autre). `RUST_LOG=vifdesk_engine=debug`
   sur l'hôte détaille chaque image.
5. Interface réelle : `vifdesk` sur `:11`, `vifdesk view 127.0.0.1` sur un second écran virtuel, piloté par
   `xdotool`, contrôlé par `import -window root vue.png`. À regarder après un changement visuel : accueil vide, avec
   postes récents, inscription en cours, prêt pour Internet, code d'invitation affiché, session en cours, réglages ; visionneuse à 1280 et 620 points de
   large, mot de passe refusé, crayon, gomme, message de priorité avec et sans les mesures. `WINIT_X11_SCALE_FACTOR=2`
   simule un écran à 200 %. Barre de titre et bords, sous openbox : glisser, double clic, étirer par un côté et un coin, agrandir,
   fermer avec les réglages ouverts. Image distante : comparer `xdotool getmouselocation` des deux côtés, coins compris. Le menu
   d'installation n'existe que sous Windows : pour le voir ici, compiler une copie dont `setup::place` répond `Nowhere` ou `Mine`.
6. Priorité à la personne sur place : `xdotool` passe par XTEST, comme l'hôte, et ne compte donc pas comme une
   personne. Lancer l'hôte dans `Xephyr :12` affiché sur `:11` ; `DISPLAY=:11 xdotool` y agit alors comme une vraie
   souris. Dessin : actions `pen X Y X Y`, `erase X Y X Y` et `clear` de `sonde`, puis `shot`.
7. Fichiers : actions `envoie A|B`, `recupere 1`, et `envoie+` ou `recupere+` sans attendre la fin, avec `VIFDESK_RECUS` des
   deux côtés ; comparer par `cmp`. Copie chez l'hôte : `xclip -selection clipboard -t text/uri-list -i`. Mesurer le débit
   dans `/dev/shm`, sur `10 3 0.3 500 100 500` et `3 30 2 25 100 25` (le dernier nombre est le débit d'envoi du client).
   Dans les vraies fenêtres : Ctrl+V, « Récupérer », annulation (plus rien chez l'hôte), `lien` arrêté puis relancé en plein envoi
   (reconnexion seule, reprise au même point), et une vidéo (`mire`) pendant un envoi et une récupération.
8. Autorisations : `sonde hote` lit `droits SESSION ecran souris clavier dessin presse-papiers fichiers son` (seuls permis), `sonde
   fichiers` ouvre une session sans écran, `controle` le demande. Fenêtre réservée à la personne sur place : `sonde client` clique
   sur un bouton de l'accueil de l'hôte (`move`, `down`, `up`), rien ne doit changer ; `xdotool` au même endroit doit agir.
9. Son : PulseAudio à part (`PULSE_RUNTIME_PATH`) avec deux `module-null-sink`, `hote` par défaut et `client`. Hôte avec
   `VIFDESK_SON_LOCAL=1`, client avec `PULSE_SINK=client`, `paplay -d hote`, puis comparer `hote.monitor` et `client.monitor`
   par `parec`. Garder un `parec` ouvert sur `client.monitor` dès le début : une fausse carte endormie met jusqu'à 2 s à
   réagir. Aucun sur `hote.monitor` en mesurant le silence, il ferait travailler l'hôte. Attendu : aucun trou, moins de 100 ms.
10. Arrêter chaque processus lancé par son numéro, jamais par son nom.

Changement de version : ouvrir deux accueils avec le même `VIFDESK_DIR`, fermer le premier, puis vérifier par une vraie
connexion que le second répond.

Comparer toujours au résultat obtenu avant le changement, sur la même machine.
Entrée par Internet : `.claude/skills/essai-complet/deux-box.sh code|id BOX_A BOX_B` monte deux box et fait entrer chacun chez l'autre, à
tour de rôle, par codes ou par identifiant. Après tout changement de `door.rs`, `fan.rs`, `directory.rs` ou `stun.rs`, essayer au moins
`simple simple`, `repond repond`, `dmz plage+repond`, `plage double`, `double double`, `4g repond` et `simple 4g`, dans les deux modes, puis
`SUITE="xBA BA BA"` avec `court-repond court-repond`, `PAUSE=24 SUITE="BA BA"` avec `plage court-repond`, `SUITE="BA RA RB AB ++"` et
`SUITE="BA cBA AB"` avec `repond repond`, un côté dans la version d'avant (`BINA`), `LOIN=1` avec `plage+repond plage+repond` et
`simple plage+repond`, `ESSAI=16` avec `sourd-simple sourd-simple`, `sourd-plage sourd-plage` et `repond sourd-simple` (8 s la première fois). Deux opérateurs : `plage+repond` avec `op-mini`, `op-4g` (7 s) et `op-plage+repond`, chacun avec `SAUTS=3`, 6 et 9 (`op-4g` ne passe pas à 9). IPv6, par `ipv6.sh`, qui
lance `deux-box.sh` dans une machine virtuelle : `SIX=1 COUPE=4 ESSAI=40 ipv6.sh id repond repond`, puis `SIX=1` avec `id 4g op-4g`, et `COUPE=6`. Attendu : moins d'une seconde après le code retour
(jusqu'à 15 s si l'hôte est en 4G), aucun code à redonner au retour sauf en 4G, 3 à 7 s par identifiant (9 s en 4G) ; `4g 4g` donne un
message clair. Une box `simple` ou une première connexion ne prouvent rien : chacune a caché un défaut qui bloquait de vraies personnes.

Internet simulé : deux espaces réseau derrière deux NAT (`iptables MASQUERADE`), `vifdesk-relay` au milieu ;
`--random-fully` empêche la liaison directe et force le relais.

Identifiant par Internet (`directory.rs`) : mêmes deux NAT, avec en plus `annuaire 203.0.113.10 100` (exemple de
`vifdesk-engine`) à une adresse publique, déclarée sous le nom `router.bittorrent.com` dans `/etc/netns/NOM/hosts`. Attendu : hôte
inscrit en 2 s, première entrée en moins de 5 s, seconde plus rapide, message clair avec `--random-fully` des deux côtés, processeur de
l'hôte à 0 % entre deux entrées.

Invitation (`door.rs`) : mêmes deux NAT, avec un faux STUN sur les ports 3478 et 19302 d'une
adresse publique, déclaré dans `/etc/netns/NOM/hosts` des deux côtés. `sonde hote` lit sur son entrée les codes à laisser
entrer, `sonde client CODE` affiche celui à donner. Vérifier : première fois avec les deux codes, deuxième fois et hôte
relancé sans le second code, vieille règle `dnat` vers un poste disparu, et message clair avec `--random-fully` des deux côtés.
Après tout ajout sur l'accueil, mesurer le processeur au repos, fenêtre trop petite et souris posée sur chaque colonne comprises : il
doit rester à 0 %.

Connexion qui change de port à chaque correspondant (4G) : `iptables MASQUERADE --random-fully` d'un seul côté, le faux STUN répondant
sur deux adresses, sinon le changement ne se voit pas. Essayer l'hôte puis l'invité dans ce cas, plusieurs fois (le temps dépend du
hasard), par identifiant et par code. Attendu : 5 à 8 s la première fois sur un réseau simulé sans perte ; avec les deux dans ce cas,
un message clair en quelques secondes.

Plusieurs écrans : `Xvfb :62 -noreset -screen 0 1600x600x24` (sans `-noreset`, le réglage s'oublie entre deux commandes), puis
`xrandr --setmonitor gauche 800/210x600/160+0+0 screen` et `xrandr --setmonitor droite 800/210x600/160+800+0 none`. Attendu :
« Écran 1 », « Écran 2 » et « Tous » dans la barre d'outils, et la souris de l'hôte sur l'écran choisi. Sans interface : `ECRAN=tous`
et l'action `ecran N|tous` de `sonde client`. Arrêter puis relancer l'hôte : la visionneuse doit revenir sur le même choix.

Images du presse-papiers : `sonde copie L H` d'un côté (à garder ouvert, le contenu disparaît avec lui sous X11), `sonde colle` de
l'autre, comparer les sommes. Dans les deux sens, en 3840x2160, suivie d'un texte, avec l'autorisation retirée, et avec l'hôte et le
client sur le même écran virtuel (au moins une image reçue, jamais deux dans le même sens).

Rallumage : écouter le port UDP 9 pendant le clic sur le bouton d'un poste récent ; 102 octets, dont seize fois l'adresse.
