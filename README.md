# Vifdesk

Voir et contrôler un autre ordinateur : écran, souris, clavier et presse-papiers. Écrit en Rust, pour
Windows et Linux (X11). Un seul exécutable, sans compte ni service tiers.

Vifdesk vise le même usage qu'AnyDesk, avec son propre code, son propre protocole et sa propre interface.
Les deux ne sont pas compatibles entre eux.

## Prise en main

1. Lancer `vifdesk` sur les deux ordinateurs.
2. Sur celui à contrôler, lire l'identifiant à 9 chiffres et le mot de passe.
3. Sur l'autre, saisir l'identifiant puis le mot de passe.

Sur un même réseau local, rien d'autre n'est nécessaire. Windows demande une fois l'autorisation du
pare-feu : l'accepter pour les réseaux privés.

Pendant le contrôle, amener la souris en haut de la fenêtre affiche la barre d'outils. `Ctrl+Alt+Entrée`
bascule en plein écran ; sous Windows, `Alt+Tab` et la touche Windows partent alors vers le poste distant.

## Accès par Internet

- **Hébergé par le poste à contrôler** : cocher « Héberger l'accès par Internet » dans sa fenêtre
  d'accueil (ou `vifdesk internet on`). Il ouvre lui-même un port sur la box et affiche l'adresse à saisir
  sur l'autre poste. Aucun serveur n'est nécessaire. Le port se referme quand on décoche la case ou qu'on
  ferme Vifdesk, et au plus tard en une heure après un arrêt brutal si la box gère les durées.
  Le poste devient joignable depuis tout Internet : choisir un mot de passe permanent long.
- **Port ouvert à la main**, si la box n'a pas l'UPnP : port UDP 47110 vers le poste à contrôler, puis
  saisir l'adresse Internet de la box.
- **VPN** de type WireGuard ou Tailscale, ou **serveur `vifdesk-relay`** : les seules solutions quand
  l'opérateur partage une même adresse entre plusieurs clients (Vifdesk le signale). Le serveur permet
  aussi de se connecter par identifiant.

      vifdesk-relay --key UNE_LONGUE_CLE --data /var/lib/vifdesk

  Ouvrir les ports UDP 47120 et 47200 à 47299, puis indiquer l'adresse et la clé dans Réglages, sur les
  deux postes. Le serveur aide à établir une liaison directe ; si les box s'y opposent, il transmet les
  données sans pouvoir les lire.

## Accès sans personne devant le poste

    vifdesk password            définit un mot de passe permanent (ou : Réglages)
    vifdesk autostart on        partage le poste à chaque ouverture de session

`vifdesk --help` donne toutes les commandes.

## Pourquoi c'est rapide

- Seules les zones modifiées sont envoyées, sans perte pour le texte. Un défilement est transmis comme un
  déplacement. Photos en JPEG, vidéos en H.264, puis retour à l'image exacte dès que l'écran se calme.
- Rien n'est encodé tant que le réseau n'a pas absorbé ce qui précède : on voit toujours l'état le plus
  récent, jamais une file d'images en retard.
- Aucune activité quand rien ne bouge.

Mesures, hôte et client sur la même machine virtuelle Linux (4 coeurs à 2,1 GHz, sans carte graphique) :

| Situation | Résultat | Processeur de l'hôte (% d'un coeur) |
|---|---|---|
| Écran immobile, session ouverte | aucun envoi | 0 % |
| Frappe au clavier jusqu'à l'image décodée | 2 ms (médiane) | |
| Terminal qui défile en continu | 55 images/s, 1,1 Mb/s | 20 à 26 % |
| Vidéo 1700x900 à 60 images/s | 54 images/s, 7,8 Mb/s | 90 à 108 % |
| Même frappe, réseau simulé à 40 ms aller-retour | 43 ms | |

Sous Windows Server 2025 virtualisé, sans carte graphique, la frappe met 33 ms à revenir à l'écran. Aucune
mesure n'a encore été faite sur un PC Windows ordinaire, et Vifdesk n'a pas été comparé directement à AnyDesk.

## Sécurité

- Chiffrement TLS 1.3 de bout en bout (QUIC), y compris à travers le serveur.
- Le mot de passe n'est jamais envoyé : il est vérifié par SPAKE2, lié à la connexion chiffrée. Un
  intermédiaire est détecté. Les essais sont limités par adresse.
- Un bouton « Déconnecter » reste visible sur le poste contrôlé tant que l'accueil est ouvert.
- `vifdesk host` et le démarrage automatique partagent le poste sans rien afficher : à réserver à ses
  propres machines.

Ce code n'a pas fait l'objet d'un audit de sécurité externe.

## Limites

- Windows : l'écran de connexion et les demandes d'autorisation administrateur (UAC) ne sont pas
  contrôlables. Pour piloter une application lancée en administrateur, lancer aussi Vifdesk en administrateur.
- L'affichage demande OpenGL 3.1, présent sur tout PC doté de son pilote graphique. Sans lui (machine
  virtuelle, bureau à distance), `vifdesk host` reste utilisable pour être contrôlé.
- Pas de son, de transfert de fichiers, de macOS ni de Wayland.
- IPv4 et UDP seulement : un réseau qui bloque l'UDP empêche la connexion.

## Compiler

Rust 1.95 ou plus récent, et NASM pour un encodage vidéo rapide.

    cargo build --release

Sous Debian ou Ubuntu : `apt install build-essential nasm`. L'exécutable est dans `target/release`.
Pour produire la version Windows depuis Linux, voir `.claude/skills/version-windows/SKILL.md`.

Licence MIT.
