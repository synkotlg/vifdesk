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
4. Vidéo : `DISPLAY=:11 target/fast/examples/mire 1280 720 30 30`, puis client avec une durée en dernier argument.
5. Interface réelle : `vifdesk` sur `:11`, `vifdesk view 127.0.0.1` sur un second écran virtuel, piloté par
   `xdotool`, contrôlé par `import -window root vue.png`.
6. Arrêter chaque processus lancé par son numéro, jamais par son nom.

Comparer toujours au résultat obtenu avant le changement, sur la même machine.
Internet simulé : deux espaces réseau derrière deux NAT (`iptables MASQUERADE`), `vifdesk-relay` au milieu ;
`--random-fully` empêche la liaison directe et force le relais.

Accès hébergé par l'hôte (UPnP) : remplacer la box de l'hôte par `miniupnpd` et des chaînes nftables
(`upnp_table_name`, `upnp_forward_chain`, `upnp_nat_chain`), donner à son interface extérieure une adresse
publique, par exemple 82.65.1.2, puis `vifdesk internet on`. Vérifier avec `nft list ruleset` que le port
s'ouvre, puis disparaît quand on décoche la case et à la fermeture. Avec une adresse extérieure en
100.64.0.0/10, l'application doit expliquer pourquoi c'est impossible.
