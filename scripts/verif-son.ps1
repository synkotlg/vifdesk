# Essai du son sous Windows, sur une machine qui a un appareil de sortie : une carte son virtuelle suffit.
# `$bin` : dossier de sonde.exe.
param([string]$bin = 'target/release/examples')
$ErrorActionPreference = 'Stop'
$sonde = (Resolve-Path "$bin/sonde.exe").Path
$out = New-Item -ItemType Directory -Force preuves-son
$echecs = @()
function Verifier($ok, $quoi) {
    if ($ok) { "[ok]    $quoi" } else { "[ECHEC] $quoi"; $script:echecs += $quoi }
}
function Lancer($nom, $arguments) {
    Start-Process $sonde $arguments -PassThru -NoNewWindow -RedirectStandardOutput "$out/$nom.txt" -RedirectStandardError "$out/$nom.log"
}
function Dire($nom) { Get-Content "$out/$nom.txt", "$out/$nom.log" | ForEach-Object { "    $_" } }

"== silence"
$e = Lancer 'silence' 'ecoute 3'
[void]$e.WaitForExit(15000)
$cpu = [math]::Round($e.TotalProcessorTime.TotalMilliseconds)
Dire 'silence'
Verifier ((Get-Content -Raw "$out/silence.txt") -match 'silence') "rien n'est entendu quand rien ne joue ($cpu ms de processeur en 3 s)"

"`n== un la joué puis écouté"
$e = Lancer 'ecoute' 'ecoute 6'
Start-Sleep 1
$j = Lancer 'joue' 'joue 3'
[void]$e.WaitForExit(15000); [void]$j.WaitForExit(5000)
Dire 'joue'; Dire 'ecoute'
$dit = Get-Content -Raw "$out/ecoute.txt"
$ok = $dit -match '(\d+) ms de son, (\d+) Hz, (\d+) trous'
Verifier ($ok -and [int]$Matches[1] -in 2700..3300) "durée entendue"
Verifier ($ok -and [int]$Matches[2] -in 435..445) "hauteur entendue"
Verifier ($ok -and [int]$Matches[3] -eq 0) "aucun trou"

"`n== de l'hôte au client"
# Un seul appareil : le client rejoue ce que l'hôte écoute. Seul le passage des paquets est jugé.
$env:VIFDESK_SON_LOCAL = '1'
$env:VIFDESK_DIR = "$env:TEMP/vifdesk-son/hote"
$h = Lancer 'hote' 'hote essai-local 47230'
Start-Sleep 2
$j = Lancer 'joue-2' 'joue 6'
$env:VIFDESK_DIR = "$env:TEMP/vifdesk-son/client"
$r = '' | & $sonde client 127.0.0.1:47230 essai-local 4 2>"$out/client.log"
$r | ForEach-Object { "    $_" }
if (-not $h.HasExited) { $h.Kill() }
Dire 'hote'; Get-Content "$out/client.log" | ForEach-Object { "    $_" }
Verifier (($r -join ' ') -match 'son : (\d+) paquets' -and [int]$Matches[1] -gt 150) "le son arrive au client"
if ($echecs) { throw "$($echecs.Count) vérification(s) en échec" }
"`nTout est conforme."
