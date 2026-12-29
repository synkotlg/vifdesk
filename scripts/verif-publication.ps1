# Après une publication : le même programme, qui se croit bien plus ancien, doit la trouver sur le vrai GitHub et se remplacer seul.
# Sur une machine Windows jetable, sans clé ni compilation.
$ErrorActionPreference = 'Stop'
if (-not $env:GITHUB_ACTIONS) { throw "réservé aux machines d'essai de GitHub" }
$n = (Get-ChildItem versions -Directory | Where-Object Name -match '^\d+\.\d+(\.\d+)?$' | Sort-Object { [version]$_.Name } | Select-Object -Last 1).Name
$complet = if ($n -match '\..*\.') { $n } else { "$n.0" }
$publie = (Resolve-Path "versions/$n/vifdesk.exe").Path
$d = (New-Item -ItemType Directory -Force (Join-Path $env:TEMP 'vifdesk-publication')).FullName
"version publiée : $complet"

# GitHub met parfois quelques secondes à montrer la dernière publication.
$annonce = ''
for ($i = 0; $i -lt 20 -and $annonce -notmatch "version $([regex]::Escape($complet))\b"; $i++) {
    if ($i) { Start-Sleep 3 }
    try {
        $r = (Invoke-WebRequest "https://github.com/$env:GITHUB_REPOSITORY/releases/latest/download/version.txt" -UseBasicParsing).Content
        $annonce = if ($r -is [byte[]]) { [Text.Encoding]::UTF8.GetString($r) } else { "$r" }
    } catch { $annonce = "$_" }
}
$annonce
if ($annonce -notmatch "version $([regex]::Escape($complet))\b") { throw "GitHub n'annonce pas la version $complet" }

# Chaque chiffre de son numéro devient un zéro : même longueur, donc rien d'autre ne bouge dans le fichier.
[IO.File]::WriteAllText("$d/ancien.py", @'
import re, sys
b, v = open(sys.argv[1], 'rb').read(), sys.argv[2].encode()
assert v in b
open(sys.argv[3], 'wb').write(b.replace(v, re.sub(rb'\d', b'0', v)))
'@)
python -I "$d/ancien.py" $publie $complet "$d/vifdesk.exe"
if ($LASTEXITCODE) { throw "programme d'essai" }
"programme d'essai : $((& "$d/vifdesk.exe" version | Out-String).Trim())"
$env:VIFDESK_DIR = "$d/reglages"
& "$d/vifdesk.exe" internet off | Out-Null
$p = Start-Process "$d/vifdesk.exe" 'host' -PassThru -NoNewWindow -RedirectStandardOutput "$d/sortie.txt" -RedirectStandardError "$d/journal.txt"
for ($i = 0; $i -lt 120 -and -not $p.HasExited; $i++) { Start-Sleep 1 }
Start-Sleep 3
$empreinte = (Get-FileHash "$d/vifdesk.exe").Hash
$suite = @(Get-Process vifdesk -ErrorAction SilentlyContinue | Where-Object Path -like "$d*")
Get-Content "$d/journal.txt" -Encoding UTF8 | Select-String 'update|mise à jour'
"programme en place : $((& "$d/vifdesk.exe" version | Out-String).Trim())"
$suite | Stop-Process -Force
if ($empreinte -ne (Get-FileHash $publie).Hash) { throw "l'ancien programme ne s'est pas remplacé par celui qui est publié" }
if ($suite.Count -ne 1) { throw "la nouvelle version n'a pas pris la suite : $($suite.Count) en route" }
"L'ancien programme s'est mis à jour depuis GitHub, et la nouvelle version a pris la suite."
exit 0
