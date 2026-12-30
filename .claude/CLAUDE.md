# Vifdesk

Contrôle à distance (écran, son, souris, clavier, presse-papiers, fichiers) en Rust, pour Windows et Linux X11.
Produit original : ne reprendre ni code, ni nom, ni identité visuelle d'AnyDesk.

## Règles du projet

- Interface, documentation et commentaires en français ; identifiants du code en anglais.
- Aucun emoji, nulle part.
- Dépôt destiné à être public, journaux et pièces jointes de GitHub compris : jamais de nom, d'e-mail, d'adresse IP réelle, de capture
  d'un vrai poste ni de clé. Actions GitHub épinglées par leur empreinte.
- Priorités, dans l'ordre : réactivité, sobriété (0 % de processeur quand rien ne bouge), qualité d'image.
- Ne pas annoncer de gain sans mesure. Aucune comparaison directe avec AnyDesk n'a été faite.

## Organisation

- `crates/core` : codec d'écran, protocole, authentification, QUIC. Aucun appel système.
  `congestion.rs` : contrôle de congestion, fondé sur l'allongement du trajet et non sur les pertes. `Gauge` y plafonne
  ce qui est en route dès qu'une file se forme.
  `rescue.rs` : morceaux de secours (Reed-Solomon) envoyés en datagrammes, pour les images et les commandes du client.
  `sound.rs` : tranches Opus, reprise de l'ordre et réserve contre la gigue. Pur, essayé sur un réseau imaginaire.
  `picture.rs` : image du presse-papiers, compressée sans perte.
  `codec/hardware.rs` : essai d'une carte graphique avant de lui confier la vidéo, et retour au processeur.
- `crates/platform` : capture, injection, curseur, presse-papiers, interception clavier.
  `firewall.rs` : dit si le pare-feu Windows bloque ce programme. `presence.rs` : détecte la personne sur place. `board.rs` : fenêtre de dessin superposée.
  `sound.rs` : écoute de ce que joue le poste et lecture (WASAPI, PulseAudio). `guard.rs` : fenêtre qui ignore l'invité.
  `windows/wifi.rs` : Wi-Fi maintenu sur sa liaison pendant une session (par `Boost`).
  `windows/http.rs` : téléchargement par WinHTTP, pour les mises à jour.
  `windows/setup.rs` : installation ordinaire (dossier de la personne, raccourcis, démarrage, fiche des applications installées).
  `agent.rs` et `windows/service.rs` : accès complet (écran de connexion, UAC, Ctrl+Alt+Suppr), service et agent.
  `files.rs` : dossier de réception, choix de fichiers, espace libre. `clipboard.rs` : texte, fichiers ou image copiés.
  `together.rs` : tous les écrans en une seule image, un thread de capture par écran.
  `windows/encoder.rs` : encodeurs H.264 des cartes graphiques (Media Foundation), chacun sur son thread.
- `crates/engine` : hôte, client, contrôle de débit, découverte, mise en relation, réglages.
  `six.rs` : second chemin par Internet, en IPv6, essayé en même temps que celui de `door.rs`.
  `stun.rs` : adresse sous laquelle la box montre une prise. Le port 0 veut dire « change à chaque correspondant » (4G).
  `door.rs` : connexion directe sans rien ouvrir sur la box (les deux postes s'écrivent en même temps), portes de côté, codes d'invitation.
  `fan.rs` : trouver le port de celui qui en change (256 prises d'un côté, des ports essayés de l'autre).
  `directory.rs` : annuaire public (DHT de BitTorrent), pour entrer par Internet avec le seul identifiant.
  `files.rs` : envoi et réception de fichiers, reprise après coupure. `clip.rs` : surveillance du presse-papiers.
  `discovery.rs` : recherche d'un identifiant sur le réseau local, et rallumage d'un poste (`wake`).
  `sound.rs` : threads du son, d'un côté et de l'autre.
  `card.rs` : vidéo par la carte graphique, dont le premier essai se fait dans un programme à part (`vifdesk carte`).
  `update.rs` : annonce signée, téléchargement vérifié et remplacement du programme.
  `agent.rs` : partage l'écran de connexion quand personne n'a ouvert de session Windows, puis passe la main.
- `crates/relay` : serveur `vifdesk-relay`.
- `crates/app` : application `vifdesk` (accueil et visionneuse, egui sur OpenGL).
  `transfers.rs` : cartes des échanges de fichiers dans la visionneuse. `rights.rs` : boutons d'autorisation. `full.rs` : accès complet.
  `setup.rs` : menu d'installation et désinstallation. `shell.rs` : fenêtre, barre de titre et bords, communs à toutes.
  `update.rs` : quand chercher et installer une nouvelle version, et passage de l'ancienne à la nouvelle.
  `theme.rs` : couleurs, polices, icônes et composants. `home.rs` et `viewer.rs` n'utilisent que ces composants,
  sans couleur ni taille de bouton en dur.
- `scripts/polices.sh` : refait les polices réduites de `crates/app/assets/polices` (voir son `LISEZMOI.md`).

## Commandes

- Essais rapides : `cargo build --profile fast --workspace --bins --examples`
- Tests : `cargo test --profile fast --workspace`
- Contrôle : `cargo clippy --workspace --all-targets`
- Mesure du codec seul : `cargo run --profile fast -p vifdesk-core --example banc`
- Production : `cargo build --release --workspace`
- Versions : à chaque version livrée, ajouter `versions/0.N/vifdesk.exe`, sa ligne et son empreinte dans `versions/LISEZMOI.md`. Sur
  `main`, `publication.yml` la signe et la publie : tous les Vifdesk installés l'installent dans la journée. Ne rien y pousser
  d'inachevé.
- Essai réel sans interface et Windows : voir `.claude/skills/`.

`VIFDESK_DIR` change le dossier de réglages (indispensable pour lancer deux postes sur une machine).
`VIFDESK_RECUS` change le dossier où arrivent les fichiers.
`VIFDESK_GDI=1` force la capture GDI sous Windows. `VIFDESK_SANS_PRIORITE=1` y désactive `platform::Boost`,
pour mesurer ce qu'il apporte.

## Pièges connus

- Boucles sur les pixels : lire avec `as_chunks` ou des tableaux de taille fixe. `chunks_exact` puis
  `from_le_bytes([c[0], c[1], ...])` est jusqu'à dix fois plus lent. Toujours vérifier avec `banc`.
  Une boucle qui y gagne se compile en deux versions, dont une pour AVX2 : macro `two_speeds` de `codec/h264.rs`.
- OpenH264 : ses routines AVX2 sont demandées par `.cargo/config.toml` (`NASMENV`, `CXXFLAGS_…`), car son paquet Rust ne le fait pas.
  Vérifier après une mise à jour : `nm target/release/examples/banc | grep -c _avx2` ne doit pas être nul.
- Le nombre de fils d'OpenH264 est sans effet : la vidéo est découpée en bandes encodées en parallèle.
- L'encodeur doit connaître le temps d'attente du réseau (`EncodeParams::waited_ms`), sinon une
  liaison lente fait passer une vidéo pour des images isolées et le H.264 ne démarre jamais.
- Débit : essayer tout changement avec `lien` (pertes, gigue, débit), pas seulement en local. Une réduction de la
  fenêtre qui ne raccourcit pas le trajet doit être annulée, sinon la gigue du Wi-Fi étouffe l'image.
- Carte graphique : ne jamais la croire sur parole. Elle ne sert qu'après un essai relu par notre décodeur (image rendue aussitôt,
  fidèle, pas plus de 3 ms de retard sur le processeur) ; un défaut en service rend la main au processeur pour 5 minutes. Garder une
  session par bande : un seul flux ferait passer le décodage de 4 à 12 ms en 1920x1080. Profil de base seulement : pour les autres,
  OpenH264 peut retenir une image au décodage. `mfplat.dll` se charge à la demande, car Windows « N » ne l'a pas.
  Un pilote qui plante emporterait le partage : le premier essai se fait dans un second Vifdesk, et un plantage ou un blocage
  écarte la carte jusqu'au redémarrage. Ce second programme appelle `crash_quietly`, sinon le rapport d'erreurs de Windows peut retarder
  sa fin de plusieurs secondes. `VIFDESK_ENCODEUR=logiciel` et `sonde carte` l'essaient sans carte, `=panne` simule un plantage. Aucune vraie carte n'a été essayée : GitHub n'en a pas.
- H.264 : ne pas réactiver `skip_frames`. OpenH264 tiendrait mieux le débit, mais figerait des bandes entières (37 % de
  l'image à 2,5 Mb/s). C'est la demi-définition (`Half`) qui fait baisser le débit. Changer le débit par `set_kbps`,
  jamais par un nouvel encodeur : chaque nouveau flux coûte une image complète.
- Secours : un seul flux protégé par sens (`rescue::Tx` et `Rx`), car les datagrammes ne disent pas le leur. Un petit message
  part 4 ms avant son secours, sinon les deux sont dans le même paquet et se perdent ensemble.
- Contrôle de congestion : ne juger une réduction inutile que si le débit a baissé avec elle. Sur le seul trajet, un départ
  trop rapide passait pour un allongement étranger, et l'image prenait 50 ms de retard pendant une récupération.
- Plafond (`Gauge`) : suspendu pendant l'envoi d'un fichier (`congestion::Bulk`). Quand c'est lui qui limite le débit, toute attente
  semble venir de nous : sur un Wi-Fi irrégulier il se resserrait pour rien (20 % plus lent). Ses essais sont chaotiques : juger sur
  de nombreuses liaisons imaginaires, et sur vingt envois réels au moins, versions lancées en même temps.
- Grandes images : au-delà de `EncodeParams::budget`, `choose` garde les blocs les plus proches de `focus` et remet le reste
  (`Late`). Une zone remise n'est pas une zone calme : ne pas la compter comme telle ni l'affiner, et ne pas la prendre pour de la vidéo.
- Visée (`Aim`, host.rs) : le déplacement annoncé tient compte du freinage et ne dépasse pas ce qui vient d'être parcouru, sinon elle
  dépasse la cible. Elle ne peut avancer que ce qui est déjà affiché chez l'hôte.
- Cadence : `Settings.max_fps` suit l'écran de la visionneuse, mais une vidéo reste à 60, sinon elle perdrait la pleine définition.
- `mire` dessine à part puis copie d'un coup : dessinée par morceaux, un défilement n'était pas reconnu et faussait les mesures.
- Fichiers : un flux QUIC par échange, moins prioritaire que l'image, et un seul à la fois, sinon leurs fenêtres prennent
  toute la mémoire de la connexion et l'image attend. Mesurer l'image pendant un transfert dans les deux sens.
- Fichiers reçus : écrits dans « Vifdesk en cours », rangés à la fin, sans jamais écraser. Une coupure garde le dossier
  sous un nom tiré de la liste ; une annulation l'efface. `Turn` donne la main au même envoi relancé, car l'hôte peut
  s'apercevoir de la coupure après le client.
- Débit de fichiers : mesurer dans `/dev/shm`. Un disque lent fait croire à une régression du réseau.
- Sous Windows, un seul programme à la fois ouvre le presse-papiers, et `arboard` n'attend que 25 ms. `Clipboard::poll` et `set`
  réessaient, sinon une copie se perd quand un autre programme la lit au même moment.
- `arboard` ne vide pas le presse-papiers de Windows avant d'y mettre des fichiers : garder `set_files`.
- `Rate::ceiling` retient le débit qui a saturé la liaison. Sans lui, le débit remonte jusqu'à la saturer de nouveau
  toutes les quelques secondes, avec un arrêt visible à chaque fois.
- Liaison saturée : l'encodeur garde une seconde le souvenir de l'attente (`Encoder::wait`). Sans lui,
  l'affinage reprend entre deux images et la vidéo redémarre sans cesse, donc une image complète à chaque fois.
- Minuteries de tokio sous Windows : pas de 15,6 ms sans `platform::Boost`, alors que QUIC espace ses envois de 2 ms.
- Priorité locale : nos entrées simulées se reconnaissent à `INJECTED_TAG` (Windows) ou à l'appareil XTEST (X11).
  Ne jamais lire ni transmettre quelle touche a été frappée, seulement qu'il y a eu une action.
- Dessin : GDI ne voit la fenêtre superposée qu'avec `CAPTUREBLT`, demandé seulement quand elle existe.
- Desktop Duplication : la première image peut être noire, voir `first` dans `windows/dxgi.rs`.
- MinGW : `.cargo/config.toml` lie libstdc++ en statique. Vérifier les DLL après un changement de
  dépendance C++ (commande dans la compétence `version-windows`).
- Fin de session : une touche tenue doit toujours être relâchée. `Input::release_all` attend la prise en
  compte par le système, et `Host` attend ses threads d'injection avant de disparaître.
- egui suit le thème du système : garder `set_theme(Dark)`, sinon le texte devient illisible sur un
  Windows en thème clair (invisible sous Linux).
- Icônes : seulement celles du module `icon` de `theme.rs`. Un caractère absent des polices réduites s'affiche en carré
  vide ; le test `caracteres_presents` les vérifie. Toute icône sans nom à côté doit avoir une bulle d'aide.
- Barre de titre et bords dessinés par nous (`shell.rs`) : `WindowSpec` donne la taille du contenu, sans la barre. Une image se place
  avec `shell::room`, une zone ancrée en haut se décale de `shell::top`, un panneau modal passe par `theme::modal`. Une fenêtre sans
  cadre n'a pas de zone d'étirement : `edge` s'en charge, et l'image laisse ce bord libre. Garder les styles de winit : ce sont eux
  qui donnent le rangement contre les bords, les animations et l'ombre sous Windows.
- L'invité peut utiliser la barre de titre d'une fenêtre protégée (`guard::set_bar`, `guard::protect`), pour qu'elle ne le gêne pas :
  ne jamais y mettre un réglage ou un bouton qui engage l'hôte.
- Pas d'animation continue dans l'interface : elle redessinerait la fenêtre au repos (0 % de processeur attendu).
- Internet : une seule voie, sans rien régler sur la box. L'ancienne option qui ouvrait un port (UPnP) a été retirée à la demande de
  l'utilisateur : ne pas la remettre. « Prêt » engage : seulement sur preuve (`Listing`), jamais « fermé » sur un simple silence.
- Pare-feu : `platform::firewall_blocks` lit les règles de Windows, attachées au chemin du programme et au type de réseau ; dans le
  doute, aucune alerte. `IsPortAllowed` est à éviter : il dit « autorisé » pour un programme sans règle.
- `listen` (host.rs) attend que le partage précédent rende le port 47110 avant d'en prendre un autre.
- Porte : sa propre prise et son propre port. Sur le port 47110, une vieille règle de la box détournerait les paquets. Le STUN passe
  par la prise QUIC (`Bound::stun`), sinon l'adresse obtenue serait celle d'un autre port. Port de l'hôte fixe d'une fois sur l'autre.
  Celui de l'invité est neuf à chaque demande (`door::fresh`), puis retenu une fois entré (`Recent::door`), ce qui évite de redonner un code.
- Port 0 dans une adresse, une fiche ou un code : « change à chaque correspondant ». Les versions d'avant la 0.17 l'ignorent ou le
  refusent. Celui qui en change ouvre l'éventail, l'autre essaie des ports ; si les deux en changent, le dire tout de suite.
- Recherche de port : elle envoie des paquets vers une adresse lue dans l'annuaire, où n'importe qui écrit. D'où une recherche à la
  fois et le compte de `Door::search`, rendu seulement quand un invité entre avec le mot de passe. Ne pas le relâcher : Vifdesk
  servirait à inonder un tiers.
- Box qui notent tout paquet inconnu (elles y répondent, ou l'envoient à une « DMZ ») : un paquet venu avant qu'elle ne l'attende y prend
  la place du correspondant. Ce que le poste lui envoie ensuite sort par un autre port, et rien ne débloque la liaison. Aucun paquet ne
  doit donc atteindre une box qui ne l'attend pas, dans les deux sens et à tout moment, y compris entre deux connexions :
  le nouvel invité n'envoie que des `Bound::whisper`, arrêtés avant la box d'en face, jusqu'à ce que l'hôte lui parle (`Manner::New`) ;
  l'hôte garde sa box ouverte aux anciens invités de la même façon ; un port neuf à chaque demande laisse derrière lui ce qu'un essai
  abandonné a bloqué.
- Aucune façon de frapper ne convient à toutes les box, donc ne jamais en remplacer une par une autre : la 0.19 n'envoyait plus que des
  paquets de courte portée, et bloquait chez les box qui les jettent et entre deux box voisines, où ils ne s'arrêtent pas en chemin. L'invité
  les essaie toutes ensemble, chacune sur ses propres ports : `SIDES` (portes de côté de l'hôte, code + 1 à 11) et `BESIDE` (prises de l'invité,
  code + 1 et 2). Ces ports se devinent seulement si la box garde le nôtre (`kept`). Une box qui n'a qu'une partie des ports (adresse partagée
  entre abonnés) garde ceux de cette partie : `settle` y place la porte et l'invité. L'ordre de `SIDES` fait partie du protocole.
- Deux opérateurs différents : le cas courant est Free (`plage`) contre un routeur de l'opérateur derrière la box (`op-…`). Le rejouer
  avec `SAUTS=3`, 6 et 9 : la 0.19 passait à 3 sauts et bloquait à 5, dans un seul sens. D'où plusieurs portées dans `SIDES` et `fan::REACH`.
- IPv6 : son adresse suit les deux adresses IPv4 dans la fiche de l'annuaire, où les versions d'avant la 0.20 ne la lisent pas. Prise
  ouverte à cette seule adresse, relue régulièrement car Windows en change. Essais de mot de passe comptés par bloc `/48` (`Throttle`),
  un abonné ayant des milliards d'adresses. Le conteneur est sans IPv6 : `ipv6.sh` rejoue `deux-box.sh` dans une machine virtuelle.
- Retour chez un poste connu : `directory::again` reprend le chemin noté dans les récents (`Way`), sans annuaire ni code, pendant que la
  recherche ordinaire continue. L'hôte garde ce chemin ouvert (`Door::entered`, `entered_six`). Un chemin périmé ne doit jamais faire
  échouer ni attendre la recherche. Mesurer par `deux-box.sh id` avec `SUITE="BA BA AB AB"` : le second essai de chaque sens est un retour.
- Un verrou pris dans `format!` ou un `match` y reste jusqu'au bout : le prendre une seconde fois fige la fenêtre (« Copier le diagnostic »,
  0.18 et 0.19). Lire d'abord, écrire le texte ensuite ; `Shared::door()` rend une copie.
- Ne jamais essayer une seule connexion : la première passait, et les suivantes non (0.18). `deux-box.sh` rejoue les deux sens, les
  retours, les essais abandonnés et les relances.
- `Bound::whisper` change la portée (TTL) de toute la prise le temps d'un envoi, sous un verrou. Sous Windows, le routeur qui arrête le
  paquet provoque l'erreur de lecture 10052, que quinn prend pour une panne : `Tap` la change en 10054, qu'il ignore.
- « Code accepté » n'est pas « entré » : l'accueil ne dit « entré » qu'après `Door::entered`, « arrivé » quand il ne manque que le mot de
  passe, et avoue l'échec après 30 s (`Entry`).
- Annuaire : ne jamais y mettre quoi que ce soit tiré du mot de passe, qui pourrait alors être essayé hors ligne. N'importe qui
  connaissant l'identifiant peut y écrire : un invité annoncé (`Door::call`) a peu de place et de temps, et ne chasse personne.
  Plus de la moitié des machines annoncées sont muettes : ne jamais attendre l'une d'elles pour en essayer une autre, sinon hôte
  et invité n'aboutissent pas au même endroit. L'hôte guette là où mènent ses deux chemins (`lookout`) : avec un seul, 1 à 2 % des
  appels se perdaient sur le réseau simulé, parfois tous ceux d'un même invité. « Prêt » seulement après relecture par le chemin
  d'un invité (`Net::post`).
  Les machines retenues et l'entrée du réseau mènent parfois à deux endroits : `Net::post` dépose par les deux, sinon l'ancienne
  adresse restait là où arrive un invité. Une recherche va jusqu'aux 16 plus proches (`COPIES`) : à 8, elle s'arrêtait au mauvais
  endroit 22 fois sur 520, contre aucune à 16 ; poser 16 questions à la fois (`PARALLEL`) garde la même durée (2,6 s). Mesurer ces défauts sur un cœur surchargé, ils sont rares ailleurs.
  Une ancienne fiche survit chez certaines machines après un changement d'adresse : `look` repart donc d'un autre chemin à chaque
  recherche et ne garde que la plus récente.
  Le vrai réseau est injoignable depuis un conteneur : l'essayer par le workflow `annuaire.yml` (deux machines).
- Noms Internet : les résoudre sur un thread à part, pas par tokio. Un nom introuvable retarderait la fermeture de 8 secondes.
- Zones défilantes : `theme::scroll(NOM)`, un nom différent pour chacune. Deux zones de même place dans deux colonnes ont sinon le même
  état, et la fenêtre se redessine sans fin (mesuré sans carte graphique : 2,7 cœurs, souris posée dessus). Même effet avec la barre
  d'egui 0.38 quand le contenu dépasse. Mesurer le repos avec la souris posée sur la fenêtre, pas seulement dehors.
- Installation : un seul programme, qui se copie lui-même. `setup::moved` cède la place au programme installé, sauf si celui-ci est plus
  ancien. Le menu ne s'ouvre qu'au lancement sans argument : ni après une mise à jour (`suite`), ni au démarrage (`reduit`). Un
  programme qui tourne ne se supprime pas : il est déplacé dans le dossier temporaire. `Config::erase` ne retire que nos fichiers.
  Lancer le programme qui prend la suite par `platform::setup::launch` : sinon sa fenêtre s'ouvre derrière les autres. `elevate` doit
  garder `SEE_MASK_NOZONECHECKS`, sans quoi Windows bloque un `vifdesk.exe` téléchargé sur une question de plus.
- Deux Vifdesk ouverts (changement de version) : un seul partage. L'autre attend le verrou `host.lock` et prend le
  relais (`Home::wait_turn`), sinon il montrerait une adresse où plus personne ne répond.
- Autorisations (`Rights`) : appliquées par l'hôte seul, par `Permit::now()`. Le client ne fait que griser ses outils. Toute
  nouvelle action du client doit y passer. Session de fichiers (`Purpose::Files`) : `Control::start` n'est pas appelé, donc ni
  capture, ni injection, ni son.
- L'invité tient la souris du poste : sans `guard.rs`, il cliquait lui-même sur les boutons d'autorisation. Toute fenêtre qui
  engage l'hôte s'ouvre avec `local_only`. Sous Windows, le tri se fait à la réception du message (`GetMessageExtraInfo`) et non
  avant l'envoi : la fenêtre pourrait passer au premier plan entre les deux.
- Entrées simultanées : un client essaie plusieurs chemins à la fois (porte, portes de côté, voisins, retour, IPv6) et n'en
  garde qu'un. La limite par adresse (`MAX_LOGINS_PER_IP`) ne compte donc que les flux ouverts ; les liaisons muettes en trop
  sont fermées, la plus ancienne d'abord (`MAX_SILENT_PER_IP`). Ce qui dépasse est fermé aussitôt : répondre « occupé » en
  attendant le client gardait la place qu'on voulait libérer, et refusait un client légitime (0.23).
- Datagrammes : le dernier octet dit s'il s'agit d'un secours ou du son.
- Son : jamais renvoyé, jamais mis en file. Sur un même poste, il tournerait en rond : `ourselves` le coupe, sauf avec
  `VIFDESK_SON_LOCAL=1` pour les essais. PulseAudio envoie sans cesse, même en silence : d'où les morceaux de 200 ms.
- Accès complet : un service (SYSTEM, session 0) lance un agent (SYSTEM, session affichée), qui prête capture et gestes au Vifdesk de la
  session par le tube `Vifdesk-agent`. L'agent n'accepte que le programme de `Program Files`, dans la même session ; l'hôte n'accepte
  qu'un tube appartenant au système. Ne jamais ouvrir de fichier désigné par l'hôte depuis l'agent, ni l'installer ailleurs que là où
  seul un administrateur écrit : ce serait donner les droits du système à n'importe quel programme.
- L'agent et l'hôte ne partagent jamais en même temps : `announce` avant tout `Host::start`, et l'agent ne répond qu'une fois le port
  rendu (`Keeper`). `HANDED_OVER` dit aux invités de revenir aussitôt. Si une autre session Windows s'affiche, l'hôte de la nôtre
  cède la place (`agent::displaced`), sinon il garderait le port devant un écran que personne ne voit.
- Bureau sécurisé : pour l'hôte, `OpenInputDesktop` y est refusé (`input_desktop`), ce qui bascule la capture sur l'agent, et la
  ramène ensuite. Un thread ne suit pas le bureau de lui-même : `follow_input_desktop` avant chaque geste, une capture rouverte sinon.
- Tout paquet venu du réseau est hostile : le décodeur et le protocole bornent chaque taille.
- Format des messages (`proto.rs`) : un message ajouté à la fin d'une énumération demande d'augmenter `VERSION` seulement. Modifier
  un message existant change aussi `OLDEST`, donc le groupe : les deux postes sont alors à mettre à jour ensemble. À éviter.
- Images du presse-papiers : une image en chemin ne doit pas remplacer ce qui a été copié depuis (`Copy::replaced`). Entre deux
  Vifdesk d'un même poste, elle tournerait en rond sans l'empreinte gardée par `clip.rs`. Ne pas l'essayer avec `xclip`, qui donne
  du PNG pour tout format demandé : `sonde copie L H` et `sonde colle`.
- Mises à jour : un programme qui tourne se renomme mais ne se supprime pas sous Windows ; il reste donc au même endroit, avec sa règle
  de pare-feu, et l'ancien (`.ancien`) est supprimé au lancement suivant. `current_exe` garde le chemin d'origine, alors que l'agent voit
  le nouveau nom et refuse l'ancien Vifdesk : il doit se relancer (`full::renewed`). Seul celui qui tient `host.lock` s'en occupe.
- Mises à jour du service : ne jamais lui désigner un fichier depuis la session. Le nouveau programme s'installe lui-même
  (`service update`), donc l'ancien peut être en panne, pas le nouveau : un essai (`vifdesk version`) a lieu avant, et `install` revient
  à la version d'avant si le service ne démarre pas : programme, numéro et commande de lancement, sinon l'ancien ne redémarre pas.
- Clé de signature : seule sa partie publique est dans le dépôt. La perdre obligerait chacun à remplacer son programme à la main ; pour
  en changer, publier d'abord une version qui connaît les deux. `VIFDESK_MAJ="ADRESSE CLÉ"` remplace la source et la clé pour les essais.
- Rallumage : aucun accusé de réception. Ne dire « allumé » qu'après une réponse du poste à `discovery::find`.

## Limites assumées

Un programme du poste contrôlé qui simule des clics (AutoHotkey) compte comme la personne sur place.
UDP seulement, IPv6 par Internet et avec l'identifiant seulement, pas de Wayland ni de macOS, pas de micro, pas de rallumage par Internet. Sous
Windows, l'écran UAC et l'écran de connexion demandent « Accès complet ». Devant eux, la priorité à la personne sur place n'est pas garantie.
