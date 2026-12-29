# Essai des mises à jour sur une machine Windows jetable, avec une clé d'essai et un serveur local : programme sans fenêtre, fenêtre
# réduite, invité connecté, annonce mal signée, puis accès complet, version défectueuse comprise. À lancer en administrateur.
param([string]$bin = 'target/release', [string]$scripts = 'scripts')
$ErrorActionPreference = 'Stop'
if (-not $env:GITHUB_ACTIONS) { throw "réservé aux machines d'essai de GitHub" }
$bin = (Resolve-Path $bin).Path; $scripts = (Resolve-Path $scripts).Path
$out = (New-Item -ItemType Directory -Force preuves-maj).FullName
$tmp = (New-Item -ItemType Directory -Force (Join-Path $env:TEMP 'vifdesk-maj')).FullName
$installe = "$env:ProgramFiles\Vifdesk\vifdesk.exe"
$echecs = @()
function Verifier($ok, $quoi) {
    if ($ok) { "[ok]    $quoi" } else { "[ECHEC] $quoi"; $script:echecs += $quoi }
}
function Version($exe) { (& $exe version | Out-String).Trim() }
function Lire($f) { if (Test-Path $f) { Get-Content -Raw $f -Encoding UTF8 } else { '' } }
function Montrer($f) { if (Test-Path $f) { Get-Content $f -Encoding UTF8 | ForEach-Object { "    $_" } } }
function Attendre($secondes, [scriptblock]$quoi) {
    for ($i = 0; $i -lt $secondes * 2; $i++) { if (& $quoi) { return $true }; Start-Sleep -Milliseconds 500 }
    [bool](& $quoi)
}

"== versions d'essai"
$actuelle = (Version "$bin/vifdesk.exe").Split(' ')[0]
"    actuelle : $actuelle"
$graine = New-Object byte[] 32
[Security.Cryptography.RandomNumberGenerator]::Create().GetBytes($graine)
$env:CLE_SIGNATURE = [Convert]::ToBase64String($graine)
# L'openssl de MSYS2 : celui de Git ne sait pas lire la clé que le script lui passe sans l'écrire sur le disque.
function Annonce { & C:\msys64\usr\bin\env.exe PATH=/usr/bin /usr/bin/bash ($scripts -replace '\\', '/' -replace '$', '/annonce.sh') @args }
$cle = Annonce cle
Verifier ($cle -match '^[0-9a-f]{64}$') "clé publique d'essai"
# Le même programme, dont le numéro est changé dans le fichier. Le second se dit plus récent, mais son service ne démarre pas.
[IO.File]::WriteAllText("$tmp/copies.py", @'
import sys
b = open(sys.argv[1], 'rb').read()
old, broken = sys.argv[2].encode(), b.replace(b'" service run', b'" service ruX')
assert old in b and broken != b
open(sys.argv[3], 'wb').write(b.replace(old, b'0.99.0'))
open(sys.argv[4], 'wb').write(broken.replace(old, b'0.98.0'))
'@)
python -I "$tmp/copies.py" "$bin/vifdesk.exe" $actuelle "$tmp/bonne.exe" "$tmp/mauvaise.exe"
if ($LASTEXITCODE) { throw "versions d'essai" }
Verifier ((Version "$tmp/bonne.exe") -like '0.99.0*' -and (Version "$tmp/mauvaise.exe") -like '0.98.0*') "numéros des versions d'essai"
function Publier($dossier, $exe, $version) {
    New-Item -ItemType Directory -Force "$tmp/web/$dossier/latest/download", "$tmp/web/$dossier/download/v$($version -replace '\.0$')" | Out-Null
    Copy-Item $exe "$tmp/web/$dossier/download/v$($version -replace '\.0$')/vifdesk.exe"
    $annonce = Annonce ($exe -replace '\\', '/') $version
    if ($LASTEXITCODE) { throw "annonce" }
    [IO.File]::WriteAllText("$tmp/web/$dossier/latest/download/version.txt", ($annonce -join "`n") + "`n")
}
Publier 'bonne' "$tmp/bonne.exe" '0.99.0'
Publier 'service' "$tmp/mauvaise.exe" '0.98.0'
$web = Start-Process python "-I -m http.server 8470 --bind 127.0.0.1 -d $tmp/web" -PassThru -NoNewWindow -RedirectStandardError "$out/serveur.log" -RedirectStandardOutput "$tmp/serveur.txt"
Verifier (Attendre 10 { try { (Invoke-WebRequest http://127.0.0.1:8470/ -UseBasicParsing).StatusCode -eq 200 } catch { $false } }) "serveur d'essai"
$source = "http://127.0.0.1:8470/bonne $cle"

"`n== programme ordinaire"
# Chacun son dossier : le programme se remplace là où il est.
function Lancer($nom, $arguments, $maj) {
    $d = (New-Item -ItemType Directory -Force "$tmp/$nom").FullName
    Copy-Item "$bin/vifdesk.exe" $d
    if ($nom -eq 'fenetre') { Copy-Item "$env:MESA/*.dll" $d }
    $env:VIFDESK_DIR = "$d/reglages"; $env:VIFDESK_MAJ = $maj
    if ($nom -ne 'seul') { 'essai-local' | & "$d/vifdesk.exe" password | Out-Null }
    Start-Process "$d/vifdesk.exe" $arguments -PassThru -NoNewWindow -RedirectStandardOutput "$out/$nom.txt" -RedirectStandardError "$out/$nom.log"
}
$env:GALLIUM_DRIVER = 'llvmpipe'
$p = @{}
$p.seul = Lancer 'seul' 'host' $source
$p.fenetre = Lancer 'fenetre' 'reduit' $source
$p.occupe = Lancer 'occupe' 'host' $source
$p.faux = Lancer 'faux' 'host' ("http://127.0.0.1:8470/bonne " + ('11' * 32))
$p.github = Lancer 'github' 'host' "https://github.com/synkotlg/vifdesk/releases $cle"
[void](Attendre 10 { (Lire "$out/occupe.txt") -match 'port UDP \d+' })
$port = [regex]::Match((Lire "$out/occupe.txt"), 'port UDP (\d+)').Groups[1].Value
# Reste connecté bien après que la version est prête.
[IO.File]::WriteAllLines("$tmp/reste.actions", [string[]]@('listen 40000'))
$env:VIFDESK_DIR = "$tmp/client"; $env:VIFDESK_MAJ = $null
$c = Start-Process "$bin/examples/sonde.exe" "client 127.0.0.1:$port essai-local 0" -PassThru -NoNewWindow `
    -RedirectStandardInput "$tmp/reste.actions" -RedirectStandardOutput "$out/invite.txt" -RedirectStandardError "$out/invite.log"
Verifier (Attendre 45 { (Lire "$out/seul.txt") -match 'prend la suite[\s\S]*port UDP' }) "sans fenêtre : la nouvelle version a pris la suite"
$texte = Lire "$out/seul.txt"
$mots = @([regex]::Matches($texte, 'temporaire : (\S+)') | ForEach-Object { $_.Groups[1].Value })
$ports = @([regex]::Matches($texte, 'port UDP (\d+)') | ForEach-Object { $_.Groups[1].Value })
Verifier ($mots.Count -eq 2 -and $mots[0] -eq $mots[1]) "le mot de passe temporaire est resté le même"
Verifier ($ports.Count -eq 2 -and $ports[0] -eq $ports[1]) "le port aussi : $ports"
Verifier ($p.seul.HasExited -and (Version "$tmp/seul/vifdesk.exe") -like '0.99.0*') "programme remplacé au même endroit : $(Version "$tmp/seul/vifdesk.exe")"
Verifier (Attendre 20 { $p.fenetre.HasExited }) "fenêtre réduite : l'ancienne s'est fermée"
$suite = { Get-CimInstance Win32_Process -Filter "Name='vifdesk.exe'" | Where-Object CommandLine -match 'fenetre.*suite reduit' }
Verifier (Attendre 10 { [bool](& $suite) }) "et la nouvelle s'est ouverte, réduite"
Start-Sleep 2
$f = & $suite
Verifier ($f -and [bool](Get-Process -Id $f.ProcessId).MainWindowHandle) "avec sa fenêtre"
Verifier ((Version "$tmp/fenetre/vifdesk.exe") -like '0.99.0*') "programme de la fenêtre remplacé"
Verifier ((Lire "$out/occupe.log") -match 'version 0\.99 prête' -and -not $c.HasExited -and -not $p.occupe.HasExited) "invité connecté : la version prête attend"
Verifier ((Version "$tmp/occupe/vifdesk.exe") -notlike '0.99.0*') "et rien n'est remplacé sous ses pieds"
[void]$c.WaitForExit(40000)
Verifier (Attendre 15 { $p.occupe.HasExited -and (Version "$tmp/occupe/vifdesk.exe") -like '0.99.0*' }) "l'invité parti, elle prend la suite"
Verifier ((Lire "$out/faux.log") -match "n'est pas signée" -and -not $p.faux.HasExited -and (Version "$tmp/faux/vifdesk.exe") -notlike '0.99.0*') "annonce signée par un autre : refusée"
Verifier ((Lire "$out/github.log") -match "github.com a répondu 404|n'est pas signée") "GitHub joint pour de vrai, et rien d'accepté de lui avec la clé d'essai"
foreach ($n in 'seul', 'fenetre', 'occupe', 'faux', 'github') { "    -- $n"; Montrer "$out/$n.txt"; Montrer "$out/$n.log" }
Get-Process vifdesk -ErrorAction SilentlyContinue | Where-Object { $_.Path -like "$tmp*" } | Stop-Process -Force
# Le ménage se fait au lancement suivant.
$env:VIFDESK_DIR = "$tmp/seul/reglages"; $env:VIFDESK_MAJ = $source
Verifier (@(Get-ChildItem "$tmp/seul/*.ancien").Count -le 1) "au plus une ancienne version gardée"
$m = Start-Process "$tmp/seul/vifdesk.exe" 'host' -PassThru -NoNewWindow -RedirectStandardOutput "$tmp/menage.txt" -RedirectStandardError "$tmp/menage.log"
Verifier (Attendre 10 { @(Get-ChildItem "$tmp/seul/*.ancien").Count -eq 0 }) "ancienne version supprimée"
$m.Kill()

"`n== accès complet"
$env:VIFDESK_MAJ = $null
$i = Start-Process "$bin/vifdesk.exe" 'service install' -PassThru -Wait -NoNewWindow -RedirectStandardError "$out/installation.log"
Montrer "$out/installation.log"
Verifier ($i.ExitCode -eq 0) "installation"
# Variables du service, que seul un administrateur peut poser.
$source = "http://127.0.0.1:8470/service $cle"
New-ItemProperty 'HKLM:\SYSTEM\CurrentControlSet\Services\Vifdesk' -Name Environment -PropertyType MultiString -Value "VIFDESK_MAJ=$source", 'RUST_BACKTRACE=1' -Force | Out-Null
Restart-Service Vifdesk
$env:VIFDESK_DIR = "$tmp/hote"; $env:VIFDESK_MAJ = $source
'essai-local' | & $installe password | Out-Null
$journaux = "$env:ProgramFiles\Vifdesk\poste"
$h = Start-Process $installe 'host' -PassThru -NoNewWindow -RedirectStandardOutput "$out/hote-1.txt" -RedirectStandardError "$out/hote-1.log"
Verifier (Attendre 90 { (Lire "$journaux\maj.log") -match 'non installée' }) "version dont le service ne démarre pas : refusée"
Start-Sleep 2
$s = Get-Service Vifdesk
Verifier ($s.Status -eq 'Running' -and (Version $installe) -like "$actuelle*" -and (Lire "$env:ProgramFiles\Vifdesk\version.txt") -like "$actuelle*") `
    "l'ancienne est revenue : $($s.Status), $(Version $installe)"
$commande = (Get-CimInstance Win32_Service -Filter "Name='Vifdesk'").PathName
Verifier ($commande -like '*service run') "avec sa commande de lancement : $commande"
Verifier (-not $h.HasExited) "l'hôte de la session n'a pas bougé"
$h.Kill()
Publier 'service' "$tmp/bonne.exe" '0.99.0'
$h = Start-Process $installe 'host' -PassThru -NoNewWindow -RedirectStandardOutput "$out/hote-2.txt" -RedirectStandardError "$out/hote-2.log"
Verifier (Attendre 90 { (Lire "$out/hote-2.txt") -match 'prend la suite[\s\S]*port UDP' }) "le service l'a mise à jour, et l'hôte de la session a suivi"
$s = Get-Service Vifdesk
Verifier ($s.Status -eq 'Running' -and (Version $installe) -like '0.99.0*' -and (Lire "$env:ProgramFiles\Vifdesk\version.txt") -like '0.99.0*') `
    "programme installé : $($s.Status), $(Version $installe)"
$agents = @(Get-CimInstance Win32_Process -Filter "Name='vifdesk.exe'" | Where-Object CommandLine -match 'service agent')
Verifier ($agents.Count -eq 1 -and ($agents | Invoke-CimMethod -MethodName GetOwner).User -eq 'SYSTEM') "un agent, au nom du système"
$droits = (icacls $installe) -join ' '
Verifier ($droits -match 'BUILTIN\\Users:\(I\)\(RX\)' -and $droits -notmatch 'Users:\(I\)\((F|M|W)') "chacun peut lancer le programme, pas le modifier"
$droits = (icacls "$journaux") -join ' '
Verifier ($droits -notmatch 'Users|Everyone|Authenticated') "dossier de téléchargement du service à l'abri"
$env:VIFDESK_DIR = "$tmp/client"
$r = 'listen 800' | & "$bin/examples/sonde.exe" client 127.0.0.1:47110 essai-local 0 2>$null | Out-String
Verifier ($r -match 'complet : true') "l'invité retrouve l'accès complet"
foreach ($n in 'hote-1', 'hote-2') { "    -- $n"; Montrer "$out/$n.txt"; Montrer "$out/$n.log" }
foreach ($n in 'service', 'agent', 'maj') { "    -- journal $n"; Copy-Item "$journaux\$n.log" "$out/$n-systeme.log" -ErrorAction SilentlyContinue; Montrer "$out/$n-systeme.log" }
Get-Process vifdesk -ErrorAction SilentlyContinue | Where-Object { $_.SessionId -eq (Get-Process -Id $PID).SessionId -and $_.Id -ne $agents[0].ProcessId } | Stop-Process -Force
$i = Start-Process "$bin/vifdesk.exe" 'service remove' -PassThru -Wait -NoNewWindow
Verifier ($i.ExitCode -eq 0 -and -not (Get-Service Vifdesk -ErrorAction SilentlyContinue)) "service retiré"
$web.Kill()

if ($echecs) { throw "$($echecs.Count) vérification(s) en échec" }
"`nTout est conforme."
exit 0
