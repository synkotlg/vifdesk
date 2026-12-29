#!/bin/bash
# Annonce signée d'une version, que les Vifdesk installés vérifient avant de se mettre à jour (`crates/engine/src/update.rs`).
#   annonce.sh cle                   clé publique, à inscrire dans crates/engine/assets/cles-publiques.txt
#   annonce.sh PROGRAMME VERSION     annonce, par exemple pour la version 0.17.0
# CLE_SIGNATURE : clé privée, 32 octets tirés au hasard, en base64. Elle n'est écrite nulle part, ni sur le disque ni à l'écran.
set -euo pipefail
: "${CLE_SIGNATURE:?clé de signature absente}"
if [ "$(base64 -d <<<"$CLE_SIGNATURE" 2>/dev/null | wc -c)" -ne 32 ]; then
  echo "clé de signature invalide : 32 octets en base64 attendus" >&2
  exit 1
fi
# Une clé Ed25519 au format DER est cet en-tête, puis les 32 octets.
cle() { { printf '\x30\x2e\x02\x01\x00\x30\x05\x06\x03\x2b\x65\x70\x04\x22\x04\x20'; base64 -d <<<"$CLE_SIGNATURE"; } | openssl pkey -inform DER "$@"; }
hexa() { od -An -v -tx1 | tr -d ' \r\n'; }

if [ "$1" = cle ]; then
  cle -pubout -outform DER | tail -c 32 | hexa
  echo
  exit
fi
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
printf 'vifdesk windows-x64 1\nversion %s\ntaille %s\nsha256 %s\n' "$2" "$(wc -c <"$1" | tr -d ' ')" "$(sha256sum <"$1" | cut -d' ' -f1)" >"$tmp/texte"
openssl pkeyutl -sign -rawin -inkey <(cle) -in "$tmp/texte" -out "$tmp/signature"
hexa <"$tmp/signature"
echo
cat "$tmp/texte"
