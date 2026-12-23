#!/bin/bash
# Refait les polices réduites de crates/app/assets/polices.
# Usage : scripts/polices.sh SOURCES [SORTIE]
#   SOURCES contient, extraits chacun dans son dossier, les paquets npm
#   figtree (@expo-google-fonts/figtree 0.4.1), jetbrains-mono (@expo-google-fonts/jetbrains-mono 0.4.1)
#   et lucide (lucide-static 1.96.0). Il faut Python avec fonttools.
set -euo pipefail
src=$(realpath "$1")
cd "$(dirname "$0")/.."
out=${2:-crates/app/assets/polices}
mkdir -p "$out"

reduire() {
    pyftsubset "$1" --output-file="$out/$2" --unicodes="$3" --no-hinting --desubroutinize \
        --layout-features='kern,liga,calt,ccmp,locl,mark,mkmk'
}
texte='U+0020-007E,U+00A0-017F,U+0218-021B,U+02C6,U+02DC,U+2010-2015,U+2018-201E,U+2020-2022,U+2026,U+202F,U+2039,U+203A,U+20AC,U+2122,U+2190-2193,U+2212'
reduire "$src/figtree/400Regular/Figtree_400Regular.ttf" texte.ttf "$texte"
reduire "$src/figtree/600SemiBold/Figtree_600SemiBold.ttf" fort.ttf "$texte"
reduire "$src/jetbrains-mono/500Medium/JetBrainsMono_500Medium.ttf" code.ttf 'U+0020-007E,U+00A0-00FF,U+2022'

# Les icônes sont celles que cite theme.rs. Les tables de composition de Lucide font échouer la réduction.
codes=$(grep -oP '\\u\{\Ke[0-9a-f]{3}(?=\})' crates/app/src/theme.rs | sort -u | paste -sd,)
python3 -I - "$src/lucide/font/lucide.ttf" "$out/icones.ttf" "$codes" <<'PY'
import sys
from fontTools import subset
from fontTools.ttLib import TTFont

font = TTFont(sys.argv[1], recalcTimestamp=False)
for table in ("GSUB", "GPOS", "GDEF"):
    if table in font:
        del font[table]
options = subset.Options()
options.hinting = False
options.notdef_outline = True
s = subset.Subsetter(options)
s.populate(unicodes=[int(c, 16) for c in sys.argv[3].split(",")])
s.subset(font)
font.save(sys.argv[2])
PY

cp "$src/figtree/LICENSE_FONT" "$out/LICENCE-Figtree.txt"
cp "$src/jetbrains-mono/LICENSE_FONT" "$out/LICENCE-JetBrainsMono.txt"
cp "$src/lucide/LICENSE" "$out/LICENCE-Lucide.txt"
