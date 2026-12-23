# Polices de l'interface

| Fichier | Origine | Licence |
| --- | --- | --- |
| `texte.ttf`, `fort.ttf` | Figtree Regular et SemiBold | SIL Open Font License 1.1 |
| `code.ttf` | JetBrains Mono Medium | SIL Open Font License 1.1 |
| `icones.ttf` | Lucide | ISC, et MIT pour les icônes venues de Feather |

Ces fichiers sont réduits aux caractères utiles et inclus dans l'exécutable. `vifdesk licences` affiche leurs
licences : ne pas retirer cette commande, elle est ce qui permet de distribuer l'exécutable seul.

Pour ajouter une icône : prendre son code dans `lucide-static`, l'ajouter au module `icon` de
`crates/app/src/theme.rs`, puis relancer `scripts/polices.sh`. Le test `caracteres_presents` signale un oubli.
