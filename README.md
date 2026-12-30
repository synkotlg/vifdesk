# Vifdesk

Voir, entendre et contrôler un autre ordinateur : écran, son, souris, clavier, presse-papiers et fichiers. Écrit en Rust, pour
Windows et Linux (X11). Un seul exécutable, sans compte.

Vifdesk vise le même usage qu'AnyDesk, avec son propre code, son propre protocole et sa propre interface.
Les deux ne sont pas compatibles entre eux.

## Prise en main

1. Lancer `vifdesk` sur les deux ordinateurs. Sous Windows, il propose de s'installer (voir [Installation](#installation-sous-windows)) :
   « Utiliser sans installer » marche aussi.
2. Sur celui à contrôler, lire l'identifiant à 9 chiffres et le mot de passe.
3. Sur l'autre, saisir l'identifiant puis le mot de passe.

Sur un même réseau local, rien d'autre n'est nécessaire. Windows demande une fois l'autorisation du
pare-feu : l'accepter en Privé et en Public, car Windows classe souvent une box parmi les réseaux publics.

Pendant le contrôle, amener la souris en haut de la fenêtre affiche la barre d'outils. `Ctrl+Alt+Entrée`
bascule en plein écran ; sous Windows, `Alt+Tab` et la touche Windows partent alors vers le poste distant.

**Plusieurs écrans** : si le poste contrôlé en a plusieurs, la barre d'outils montre « Écran 1 », « Écran 2 », etc. Un clic change
celui qu'on voit et contrôle ; « Tous » les montre ensemble, à leur place. Le choix est gardé après une coupure.

**Vidéo par la carte graphique**, sous Windows : quand l'autre poste regarde une vidéo depuis plus d'une seconde, Vifdesk essaie la
carte graphique du poste contrôlé et lui confie l'encodage si elle suit. Les Réglages et « Copier le diagnostic » donnent les temps
mesurés sur ce poste, et permettent de s'en passer. Le premier essai se fait dans un programme à part : un pilote défaillant ne coupe
pas la session.

**Copier et coller** passe d'un poste à l'autre dans les deux sens : textes, images et captures d'écran.

**Postes récents** : le crayon leur donne un nom ou les oublie. Le bouton d'allumage rallume un poste éteint ou en veille, s'il est
sur le même réseau local que celui qui le demande et si sa carte réseau l'accepte (« Wake-on-LAN », à activer dans son BIOS et dans
les propriétés de la carte ; sur un portable, souvent par câble seulement). Le bouton apparaît après une première connexion.

**La personne sur place passe en premier.** Dès qu'elle bouge sa souris ou touche son clavier, l'autre perd
la main, et la retrouve 3 secondes après son dernier geste. Un message le lui indique.

**Choisir ce que l'autre peut faire** : pendant une connexion, l'accueil du poste contrôlé montre un bouton par
autorisation : Écran, Souris, Clavier, Dessin, Presse-papiers, Fichiers, Son. Un clic la retire ou la rend, tout de suite, même en
plein envoi. « Réglages » dit lesquelles donner au début de chaque connexion. Seule la personne devant ce poste peut
s'en servir : la fenêtre d'accueil ignore les clics et les touches de celui qui contrôle, sauf sur sa barre de titre.

**Le son** du poste contrôlé s'entend sur l'autre. Le haut-parleur de la barre d'outils le coupe chez soi.

Dans une petite fenêtre, la barre ne garde que ses icônes ; laisser la souris dessus affiche leur nom.

**Dessiner sur l'écran distant** : « Crayon », « Gomme » et « Tout effacer » dans la barre d'outils. Le dessin
se voit des deux côtés et ne gêne pas les clics. Recliquer sur l'outil rend la souris. Le dessin disparaît
aussi à la fin de la session.

**Échanger des fichiers sans voir ni contrôler l'écran** : saisir l'identifiant puis cliquer sur « Fichiers seulement », ou
sur l'icône de fichiers d'un poste récent. Glisser les fichiers dans la fenêtre, les coller avec `Ctrl+V` ou cliquer sur
« Choisir des fichiers ». « Voir son écran » passe au contrôle, si l'autre poste le permet.

**Envoyer des fichiers ou des dossiers pendant le contrôle**, sans limite de taille :

- les copier (`Ctrl+C`) sur son poste, puis `Ctrl+V` dans le dossier voulu de l'écran distant ;
- ou les faire glisser dans la fenêtre de contrôle ;
- ou cliquer sur « Fichiers » dans la barre d'outils.

Dans l'autre sens, copier les fichiers sur l'écran distant : « Récupérer sur ce poste » apparaît en bas à droite.

Les fichiers arrivent dans Téléchargements et sont prêts à être collés. Rien n'est jamais écrasé : un nom déjà pris
devient « nom (2) ». Si la liaison coupe, Vifdesk se reconnecte seul et l'envoi reprend où il en était. Fermé
entre-temps, il reprend aussi quand on renvoie les mêmes fichiers dans les 7 jours. L'écran reste fluide pendant l'envoi.

**Fenêtre déjà ouverte** : relancer Vifdesk la ramène devant, même réduite.

**Changer de version** : si l'ancienne est encore ouverte, la nouvelle attend et prend le relais dès qu'on la ferme.
Un fichier placé ailleurs ou renommé est un nouveau programme pour le pare-feu Windows, qui redemande l'autorisation.

Les deux postes doivent avoir des versions du même groupe (voir [versions](versions/LISEZMOI.md)) ; sinon, un message le signale.

## Installation, sous Windows

Il n'y a qu'un fichier, `vifdesk.exe` : c'est aussi son installeur. Ouvert pour la première fois, il propose :

- **Icône sur le bureau** ; il est de toute façon dans le menu Démarrer ;
- **Ouvrir au démarrage de Windows**, réduit dans la barre des tâches ;
- **Mises à jour automatiques** ;
- **Accès par Internet** ;
- **Accès complet** : installe Vifdesk dans les dossiers du système, avec un service (voir [plus bas](#accès-complet-sous-windows)).

Sans « Accès complet », il s'installe dans `%LOCALAPPDATA%\Programs\Vifdesk`, pour la personne qui l'installe, et Windows ne demande
aucun droit d'administrateur. Le fichier téléchargé peut ensuite être supprimé.

« Utiliser sans installer » ouvre Vifdesk tel quel et ne repose plus la question ; les Réglages permettent de l'installer plus tard,
et de changer l'icône et le démarrage une fois installé.

Pour le retirer : « Désinstaller » dans ses Réglages, ou « Applications installées » dans ceux de Windows. Les réglages de Vifdesk sont
gardés, sauf si on demande de les effacer. En ligne de commande :

    vifdesk installer oui bureau demarrage     au choix : bureau, demarrage, sans-maj, sans-internet, complet
    vifdesk desinstaller oui                   ajouter « tout » pour effacer aussi les réglages

## Mises à jour

Sous Windows, à partir de la version 0.17, Vifdesk se met à jour seul. Deux fois par jour, il demande à GitHub s'il existe une version
plus récente dans ce dépôt, la télécharge, vérifie qu'elle est signée et l'essaie. Il se ferme et se rouvre alors aussitôt, au même
endroit et avec le même mot de passe, mais jamais sous les yeux de quelqu'un : il attend que personne ne soit connecté à ce poste, et
que sa fenêtre soit réduite ou que personne n'ait touché le PC depuis 5 minutes. « Relancer », dans l'accueil, le fait tout de suite.

Quand un poste plus récent essaie d'entrer et que les deux versions ne se comprennent plus, celui qui est en retard cherche sa mise à
jour sans attendre : la connexion marche une ou deux minutes plus tard, sans personne devant lui.

Les Réglages permettent de vérifier à la demande, ou de tout arrêter : Vifdesk ne contacte alors plus GitHub. Les versions plus
anciennes que la 0.17 se remplacent une dernière fois à la main.

## Accès par Internet

Rien à régler : l'identifiant à 9 chiffres et le mot de passe suffisent, comme sur un réseau local. Aucun serveur à louer, aucun
compte, rien à changer sur la box. L'accueil du poste à contrôler affiche « Prêt pour Internet » quand il est joignable. La
connexion prend quelques secondes (6,1 s puis 3,1 s entre deux machines de GitHub, à travers le vrai annuaire).
Les suivantes reprennent le même chemin sans repasser par l'annuaire : 0,4 s au lieu de 4 à 5 sur un Internet simulé, tant que les deux
box gardent leur adresse. Cela ne vaut pas quand l'un des deux est en 4G.

« Accès par Internet » est activé sur une nouvelle installation. Le bouton de l'accueil, ou `vifdesk internet off`, le coupe : le
poste ne répond alors plus que sur son réseau local, et ne s'inscrit nulle part. Une installation plus ancienne garde son réglage.

**Comment les deux postes se trouvent** : le poste à contrôler inscrit son adresse Internet, chiffrée, dans un annuaire public,
le réseau DHT de BitTorrent. L'autre l'y lit grâce à l'identifiant, puis chacun ouvre sa propre box vers l'autre. L'image et
les fichiers passent directement d'un poste à l'autre. Vifdesk n'échange aucun fichier par BitTorrent ; un réseau
d'entreprise ou d'école peut toutefois bloquer cet annuaire. Pour connaître sa propre adresse Internet, Vifdesk interroge deux
serveurs publics (STUN de Cloudflare et de Google), qui ne voient que cette adresse.

**Connexions qui changent de port à chaque correspondant** (4G, 5G, certaines entreprises) : Vifdesk cherche le bon port, sans
serveur. Cela marche quand un seul des deux postes est dans ce cas, avec la version 0.17 ou plus récente sur les deux, et demande
quelques secondes de plus, parfois davantage. Essayé sur un Internet simulé, pas encore avec un vrai opérateur. Quand les deux y sont,
seul l'IPv6 les relie. Sans lui, Vifdesk le dit, et il faut alors un des moyens de la fin de cette partie.

**IPv6** : quand les deux postes en ont une adresse, comme chez la plupart des opérateurs fixes, Vifdesk essaie aussi ce chemin en
même temps que l'autre, et garde le premier qui aboutit. Aucune adresse n'y est partagée entre abonnés. Il faut la version 0.20 sur
les deux, et entrer par l'identifiant : un code d'invitation ne porte qu'une adresse IPv4. Essayé sur un Internet simulé.

**Box qui répondent aux paquets inconnus**, ou qui les confient à un appareil (« DMZ ») : jusqu'à la 0.17, la connexion pouvait ne
jamais aboutir. En 0.18, la première passait, mais un essai abandonné pouvait bloquer les suivants. En 0.19, d'autres box bloquaient :
celles qui jettent les paquets de courte portée, ou qui partagent une adresse entre abonnés. La version 0.20 essaie plusieurs chemins à
la fois, si les deux postes l'ont. Essayé sur des box simulées. En cas d'échec, « Copier le diagnostic » existe sur les deux postes.

**Code d'invitation**, si l'annuaire est bloqué : le bouton « Code d'invitation » de l'accueil en donne un.

1. Saisir ce code sur l'autre poste, à la place de l'identifiant, puis cliquer sur « Contrôler ».
2. La première fois, l'autre poste affiche un code à son tour : le coller dans « Code de l'autre poste » du poste à contrôler,
   puis cliquer sur « Laisser entrer ». La connexion se fait alors toute seule. Si l'autre poste n'arrive pas, l'accueil le dit au
   bout de 30 secondes.

Les fois suivantes, le premier code suffit, même après un redémarrage de Vifdesk. Il en faut de nouveaux si une des box change
d'adresse ou de port, par exemple après une coupure. Les codes ne remplacent pas le mot de passe : ils disent seulement où se trouve
chaque poste. « Copier le diagnostic », au même endroit, donne de quoi se faire aider, sans aucun mot de passe.

**Quand rien de cela ne convient** : un VPN de type WireGuard ou Tailscale, ou le serveur `vifdesk-relay`, qui permet aussi de se
connecter par identifiant.

    vifdesk-relay --key UNE_LONGUE_CLE --data /var/lib/vifdesk

Ouvrir les ports UDP 47120 et 47200 à 47299, puis indiquer l'adresse et la clé dans Réglages, sur les deux postes. Le serveur aide
à établir une liaison directe ; si les box s'y opposent, il transmet les données sans pouvoir les lire.

## Accès sans personne devant le poste

    vifdesk password            définit un mot de passe permanent (ou : Réglages)
    vifdesk autostart on        partage le poste à chaque ouverture de session

`vifdesk --help` donne toutes les commandes.

### Accès complet, sous Windows

Windows cache aux programmes ordinaires l'écran de connexion, les demandes d'autorisation (UAC), et ignore leurs clics dans les
fenêtres d'administrateur. « Accès complet », à l'installation ou dans les Réglages du poste à contrôler, lève ces trois limites
et ajoute un bouton `Ctrl+Alt+Suppr` à la barre d'outils de l'autre poste. Windows demande une confirmation, puis Vifdesk :

- se copie dans `C:\Program Files\Vifdesk`, avec un raccourci dans le menu Démarrer et une règle dans le pare-feu ;
- installe un service, qui démarre avec Windows ;
- s'ouvre, réduit dans la barre des tâches, à chaque ouverture de session.

Avec un mot de passe permanent, le poste peut alors être rejoint dès son démarrage, avant que quelqu'un y ouvre sa session : l'autre
voit l'écran de connexion et peut s'y connecter. Les fichiers, le presse-papiers, le dessin et le son n'y sont pas disponibles ; ils
le deviennent quand le Vifdesk de la session prend la suite, ce que l'autre poste suit de lui-même.

« Retirer », au même endroit, enlève le service et ce qui est dans `Program Files` ; Vifdesk reste installé pour la personne. Le
service se met lui aussi à jour seul, même devant un écran de connexion où personne n'a ouvert de session, et revient à la version
d'avant si la nouvelle ne démarre pas.

## Pourquoi c'est rapide

- Seules les zones modifiées sont envoyées, sans perte pour le texte. Un défilement est transmis comme un
  déplacement. Photos en JPEG, vidéos en H.264, puis retour à l'image exacte dès que l'écran se calme.
- Rien n'est encodé tant que le réseau n'a pas absorbé ce qui précède : on voit toujours l'état le plus
  récent, jamais une file d'images en retard.
- Quelques paquets perdus, courants en Wi-Fi, ne ralentissent pas l'envoi. Seule une file d'attente qui se
  forme le fait, car c'est elle qui crée du retard. Elle est repérée en cours de route, sans attendre un aller-retour.
- Une grande image (page changée, fenêtre ouverte) part en morceaux quand la liaison est lente, en commençant par l'endroit où
  va la souris, d'après sa vitesse et sa direction. Un morceau qui change avant d'être parti est remplacé.
- La cadence suit l'écran de celui qui regarde, jusqu'à 240 images par seconde ; les vidéos restent à 60.
- Sous Windows, le Wi-Fi est prié de rester sur sa liaison pendant une session, au lieu de chercher d'autres réseaux.
- Chaque image, touche ou geste part avec un petit secours calculé, qui remplace un paquet perdu sans attendre son
  renvoi. C'est ce renvoi qui figeait l'image par à-coups.
- Quand le débit ou le processeur ne suit pas, la vidéo passe en demi-définition au lieu de sauter des images. Le
  texte et l'image à l'arrêt restent exacts.
- Le son part par tranches de 20 ms compressées par Opus, sans jamais attendre un paquet perdu.
- Aucune activité quand rien ne bouge ni ne joue.

Mesures, hôte et client sur la même machine virtuelle Linux (4 coeurs à 2,1 GHz, sans carte graphique) :

| Situation | Résultat | Processeur de l'hôte (% d'un coeur) |
|---|---|---|
| Écran immobile, session ouverte | aucun envoi | 0,1 % |
| Frappe au clavier jusqu'à l'image décodée | 2 ms (médiane) | |
| Terminal qui défile en continu | 55 images/s, 1,1 Mb/s | 20 à 26 % |
| Vidéo 1700x900 à 60 images/s | 60 images/s, 12 Mb/s | 100 % (115 % avec la 0.20) |
| Même frappe, réseau simulé à 40 ms aller-retour | 43 ms | |

Celui qui regarde cette vidéo y passe 41 % d'un coeur, contre 47 % avec la 0.20 (moyennes de six essais alternés, sur un
processeur avec AVX2).

À travers une liaison simulée, images différentes reçues par seconde pour une source à 60 images/s, et âge
médian de l'image à l'arrivée. Trois contenus : vidéo, page qui défile, fenêtre déplacée.

| Liaison (aller simple, gigue, pertes, débit) | Vidéo | Page | Fenêtre |
|---|---|---|---|
| Réseau local | 60, 18 ms | 60, 15 ms | 60, 20 ms |
| Wi-Fi (2 ms, 8 ms, 0,5 %, 60 Mb/s) | 60, 31 ms | 60, 24 ms | 60, 30 ms |
| Wi-Fi faible (3 ms, 30 ms, 2 %, 25 Mb/s) | 60, 51 ms | 58, 45 ms | 59, 48 ms |
| Fibre (10 ms, 3 ms, 0,3 %, 50 Mb/s) | 60, 34 ms | 60, 29 ms | 60, 31 ms |
| Envoi lent (20 ms, 5 ms, 0,3 %, 8 Mb/s) | 60, 55 ms | 59, 45 ms | 55, 51 ms |

Source en 1280x720. Sur le Wi-Fi faible, l'image se figeait plus de 50 ms cinq à sept fois par seconde avant les
secours ; moins d'une fois par seconde depuis. La frappe y revient en moins de 65 ms dans 95 % des cas, contre
environ 190 ms.

Envoi lent, source en 1600x900, avant et depuis la 0.22 (moyennes de trois à six essais alternés ; « 95 % » : 95 % des images
arrivent avant ce délai) :

| Geste | 0.21 | 0.22 |
|---|---|---|
| Page qui défile sans arrêt, 95 % | 359 ms | 104 ms |
| Fenêtre déplacée, 95 % | 179 ms | 97 ms |
| Défilement avec des pauses, médiane | 160 ms | 74 ms |
| Page entière qui change, première partie visible | 300 ms | 46 ms |

Sur la fibre, seul le changement de page y gagne (67 puis 52 ms) : le reste était déjà proche du délai du réseau. Rien de gagné non plus
quand le Wi-Fi s'arrête net pendant 80 ms. En local, un écran à 144 Hz qui regarde une source à 144 images par seconde les reçoit
toutes, en 6 ms au lieu de 10, pour 59 % d'un coeur chez l'hôte au lieu de 35 %. L'effet du réglage du Wi-Fi n'a pas pu être mesuré.

Avec un envoi de 1 Mb/s, une vidéo tient environ 54 images par seconde, mais un grand mouvement de fenêtre reste
saccadé : environ 14.

Sous Windows Server 2025 virtualisé, sans carte graphique, en 1024x768 : 57 images/s en vidéo et 55 pour une
fenêtre déplacée en local, 56 et 53 sur la fibre simulée (mesuré avant les secours et la demi-définition). La frappe met environ 24 ms à revenir à l'écran. Aucune
mesure n'a encore été faite sur un PC Windows ordinaire, et Vifdesk n'a pas été comparé directement à AnyDesk.

Envoi de fichiers, déjà compressés (le cas le plus défavorable) :

| Liaison | Débit | Part de la liaison |
|---|---|---|
| Même machine, en mémoire | 429 Mo/s | |
| 500 Mb/s | 57 Mo/s, soit 1 Go en 18 s | 91 % |
| 100 Mb/s | 11,6 Mo/s, soit 1 Go en 1 min 26 | 93 % |
| Wi-Fi 60 Mb/s | 7,2 Mo/s | 96 % |
| Wi-Fi faible, 25 Mb/s | 2,5 Mo/s | 80 % |

Sous Windows Server 2025 virtualisé, les deux postes sur la même machine et son disque : 1 Go envoyé en 4,8 s (222 Mo/s),
récupéré en 8,4 s (128 Mo/s). Pendant une récupération à travers une fibre simulée à 100 Mb/s, une vidéo y garde
56 images par seconde, avec 80 ms de délai.

Son, entre deux cartes son virtuelles sous Linux : 84 ms de retard sur la même machine, 132 à 162 ms à travers une liaison
simulée de 40 ms avec 30 ms de gigue et 8 % de pertes, sans trou sur 8 secondes de musique. Il prend 4 à 5 % d'un
coeur chez l'hôte et 3 % chez l'autre ; 0,2 % en silence.

En pratique, c'est l'envoi de la connexion Internet, ou un disque lent, qui fixe la vitesse. Pendant un transfert sur
la fibre simulée, une vidéo garde 57 images par seconde ou plus ; son délai passe de 36 à 57 ms en récupération.

## Sécurité

- Chiffrement TLS 1.3 de bout en bout (QUIC), y compris à travers le serveur.
- Le mot de passe n'est jamais envoyé : il est vérifié par SPAKE2, lié à la connexion chiffrée. Un
  intermédiaire est détecté. Les essais sont limités par adresse.
- Les autorisations sont appliquées par le poste contrôlé, pas par l'autre. Qui tient à la fois sa souris et son clavier peut
  toutefois faire beaucoup : retirer l'une des deux à une personne en qui on n'a pas confiance.
- Qui a l'autorisation « Fichiers » peut en envoyer, et récupérer ceux qui sont copiés sur le poste. Les noms reçus sont vérifiés :
  rien ne s'écrit hors de Téléchargements.
- Accès par Internet : qui connaît l'identifiant peut trouver l'adresse Internet du poste dans l'annuaire, ou y déposer une
  fausse adresse pour empêcher la connexion. Cela ne donne ni le mot de passe, ni l'accès. L'annuaire sert tant
  que « Accès par Internet » est activé, ou pour chercher un identifiant absent du réseau local. L'identifiant n'est pas un secret : avec beaucoup de
  calcul, quelqu'un pourrait les essayer tous et dresser la liste des postes inscrits. Seul le mot de passe protège l'accès : pour
  l'accès permanent, en choisir un long, qui ne sert nulle part ailleurs.
- « Copier le diagnostic » ne contient aucun mot de passe, mais peut contenir l'adresse Internet du poste : ne pas le publier.
- Un bouton « Déconnecter » reste visible sur le poste contrôlé tant que l'accueil est ouvert.
- `vifdesk host` et le démarrage automatique partagent le poste sans rien afficher : à réserver à ses
  propres machines.
- Une mise à jour n'est acceptée que signée (Ed25519) par la clé de ce dépôt, avec la bonne empreinte et un numéro plus récent : un
  fichier trafiqué ou une vieille version sont refusés, même servis à la place de GitHub. Avec « Accès complet », c'est le service qui
  télécharge et vérifie, dans un dossier réservé au système ; le Vifdesk de la session peut seulement lui dire que le moment convient.
  La clé est un secret du dépôt GitHub : qui prendrait le contrôle de ce dépôt pourrait publier une version signée.
- GitHub voit l'adresse Internet de chaque poste qui cherche une mise à jour, sans identifiant ni nom.
- « Accès complet » sépare les droits : le réseau, les fichiers et le presse-papiers restent dans le programme ordinaire de la
  session. Un second, qui a les droits du système, se borne à montrer l'écran et à transmettre les gestes ; il n'obéit qu'au Vifdesk
  installé dans `Program Files`. Il n'utilise lui-même le réseau que devant l'écran de connexion, quand personne n'a de session.
- En contrepartie, une autorisation d'administrateur peut être acceptée à distance. Un logiciel malveillant déjà présent dans la
  session pourrait chercher à en profiter : n'activer « Accès complet » que là où il sert.

Ce code n'a pas fait l'objet d'un audit de sécurité externe.

## Limites

- Windows : sans « Accès complet », l'écran de connexion, les demandes d'autorisation (UAC) et les fenêtres d'administrateur ne
  sont pas contrôlables. Devant ces écrans, la priorité de 3 secondes à la personne sur place n'est pas garantie.
- L'affichage demande OpenGL 3.1, présent sur tout PC doté de son pilote graphique. Sans lui (machine
  virtuelle, bureau à distance), `vifdesk host` reste utilisable pour être contrôlé.
- Pas de macOS ni de Wayland. Le micro n'est pas transmis.
- La fenêtre d'accueil de Vifdesk ne se règle pas à distance, même sur ses propres postes.
- Le rallumage à distance ne passe pas par Internet : il faut un autre poste allumé sur le même réseau.
- UDP seulement : un réseau qui le bloque empêche la connexion. L'IPv6 ne sert que par Internet, avec l'identifiant.

## Compiler

Rust 1.95 ou plus récent, CMake, et NASM pour un encodage vidéo rapide.

    cargo build --release

Sous Debian ou Ubuntu : `apt install build-essential cmake nasm`. L'exécutable est dans `target/release`.
Pour produire la version Windows depuis Linux, voir `.claude/skills/version-windows/SKILL.md`.

Licence MIT. Les polices Figtree et JetBrains Mono (SIL Open Font License), les icônes Lucide (ISC) et le codec Opus (BSD) sont inclus
dans l'exécutable ; `vifdesk licences` affiche leurs licences.
