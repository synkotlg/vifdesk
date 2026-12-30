# Essai de bout en bout sous Windows : un hôte et un client sur la même machine. Le client clique
# et tape dans une fenêtre témoin ; on vérifie ce que la fenêtre a reçu et l'image obtenue.
$ErrorActionPreference = 'Stop'
$bin = Resolve-Path target/release
$out = New-Item -ItemType Directory -Force preuves
$tmp = New-Item -ItemType Directory -Force (Join-Path $env:TEMP "vifdesk-essai")
Add-Type -AssemblyName System.Windows.Forms, System.Drawing
$ecran = [System.Windows.Forms.Screen]::PrimaryScreen.Bounds
"Bureau : $($ecran.Width) x $($ecran.Height)"
$echecs = @()
function Verifier($ok, $quoi) {
    if ($ok) { "[ok]    $quoi" } else { "[ECHEC] $quoi"; $script:echecs += $quoi }
}

$temoin = @'
Add-Type -AssemblyName System.Windows.Forms, System.Drawing
$f = New-Object Windows.Forms.Form
$f.Text = 'Temoin'; $f.StartPosition = 'Manual'; $f.Location = '100,100'; $f.Size = '640,400'; $f.TopMost = $true
$t = New-Object Windows.Forms.TextBox
$t.Multiline = $true; $t.Dock = 'Fill'; $t.Font = New-Object Drawing.Font('Consolas', 20)
$t.Add_TextChanged({ [IO.File]::WriteAllText("$env:TEMOIN.txt", $t.Text) })
$t.Add_MouseDown({ $p = [Windows.Forms.Cursor]::Position; [IO.File]::WriteAllText("$env:TEMOIN.clic", "$($p.X),$($p.Y)") })
$t.Add_MouseWheel({ [IO.File]::WriteAllText("$env:TEMOIN.molette", "$($_.Delta)") })
$f.Controls.Add($t)
$f.Add_Shown({ $f.Activate(); [IO.File]::WriteAllText("$env:TEMOIN.pret", '') })
[Windows.Forms.Application]::Run($f)
'@
Set-Content "$tmp/temoin.ps1" $temoin

function Essai($nom, $gdi) {
    "`n== $nom"
    $env:TEMOIN = "$tmp/$nom"
    Remove-Item "$tmp/$nom.*" -ErrorAction SilentlyContinue
    $env:VIFDESK_GDI = if ($gdi) { '1' } else { $null }
    $f = Start-Process powershell "-STA -ExecutionPolicy Bypass -WindowStyle Hidden -File $tmp/temoin.ps1" -PassThru
    for ($i = 0; $i -lt 120 -and -not (Test-Path "$tmp/$nom.pret"); $i++) { Start-Sleep -Milliseconds 500 }
    Verifier (Test-Path "$tmp/$nom.pret") "fenêtre témoin prête"
    Start-Sleep 1
    $env:VIFDESK_DIR = "$tmp/hote"
    $h = Start-Process "$bin/examples/sonde.exe" "hote essai-local 47210" -PassThru -NoNewWindow `
        -RedirectStandardOutput "$out/$nom-hote.txt" -RedirectStandardError "$out/$nom-hote.log"
    Start-Sleep 2
    $env:VIFDESK_DIR = "$tmp/client"
    $cx = 400; $cy = 300
    $x = [int]($cx * 65535 / ($ecran.Width - 1)); $y = [int]($cy * 65535 / ($ecran.Height - 1))
    # b o n j o u r, en codes de touches physiques (clavier américain).
    $actions = @("move $x $y", "wait 200", "down", "up", "wait 300", "wheel 120") +
        (0x30, 0x18, 0x31, 0x24, 0x18, 0x16, 0x13 | ForEach-Object { "key {0:X}" -f $_ }) +
        @("wait 800", "shot $tmp/$nom.ppm", "clip presse-papiers partagé", "wait 600", "latency 20")
    # Sans marque d'ordre des octets, que la sonde prendrait pour une action.
    [IO.File]::WriteAllLines("$tmp/$nom.actions", [string[]]$actions)
    $c = Start-Process "$bin/examples/sonde.exe" "client 127.0.0.1:47210 essai-local 0" -PassThru -NoNewWindow `
        -RedirectStandardInput "$tmp/$nom.actions" -RedirectStandardOutput "$out/$nom-client.txt" -RedirectStandardError "$out/$nom-client.log"
    $image = $null
    for ($i = 0; $i -lt 60 -and -not $c.HasExited; $i++) {
        if (-not $image -and (Test-Path "$tmp/$nom.ppm")) {
            $image = New-Object Drawing.Bitmap $ecran.Width, $ecran.Height
            $g = [Drawing.Graphics]::FromImage($image); $g.CopyFromScreen(0, 0, 0, 0, $image.Size)
            $image.Save("$out/$nom-reference.png")
        }
        Start-Sleep -Milliseconds 300
    }
    if (-not $c.HasExited) { $c.Kill() }
    Get-Content "$out/$nom-client.txt", "$out/$nom-client.log", "$out/$nom-hote.log" | ForEach-Object { "    $_" }
    $lu = { param($e) if (Test-Path "$tmp/$nom.$e") { [IO.File]::ReadAllText("$tmp/$nom.$e") } else { '(rien)' } }
    $texte = & $lu txt; $clic = & $lu clic; $molette = & $lu molette
    Verifier ($texte.StartsWith('bonjour')) "clavier : reçu '$texte'"
    Verifier ($clic -eq "$cx,$cy") "souris : clic reçu en $clic, attendu $cx,$cy"
    Verifier ($molette -eq '120') "molette : $molette"
    $pp = [Windows.Forms.Clipboard]::GetText()
    Verifier ($pp -eq 'presse-papiers partagé') "presse-papiers : '$pp'"
    if (Test-Path "$tmp/$nom.ppm") { Comparer $nom $image } else { Verifier $false "image reçue" }
    foreach ($p in $h, $f) { if (-not $p.HasExited) { $p.Kill() } }
    Start-Sleep 1
}

# Compare l'image reçue par le client à une capture indépendante, un pixel sur 7.
function Comparer($nom, $ref) {
    $o = [IO.File]::ReadAllBytes("$tmp/$nom.ppm")
    $debut = [Array]::IndexOf($o, [byte]10) + 1
    $w = $ecran.Width; $h = $ecran.Height
    $b = New-Object Drawing.Bitmap $w, $h
    $faux = 0; $vus = 0; $noirs = 0
    for ($y = 0; $y -lt $h; $y += 7) {
        for ($x = 0; $x -lt $w; $x += 7) {
            $i = $debut + ($y * $w + $x) * 3
            $p = $ref.GetPixel($x, $y); $vus++
            if ($p.R -ne $o[$i] -or $p.G -ne $o[$i + 1] -or $p.B -ne $o[$i + 2]) { $faux++ }
            if ($o[$i] + $o[$i + 1] + $o[$i + 2] -eq 0) { $noirs++ }
        }
    }
    $part = [math]::Round(100 * $faux / $vus, 2)
    Verifier ($part -lt 2 -and $noirs -lt $vus) "image : $part % de pixels différents de la référence"
}

Essai 'dxgi' $false
Essai 'gdi' $true
$env:VIFDESK_GDI = $null

Add-Type @'
using System; using System.Runtime.InteropServices;
public static class Main { [DllImport("user32.dll")] public static extern void mouse_event(uint f, int x, int y, uint d, UIntPtr e); }
'@
# Couleur d'un pixel d'une image PPM.
function Pixel($fichier, $x, $y) {
    $o = [IO.File]::ReadAllBytes($fichier)
    $i = [Array]::IndexOf($o, [byte]10) + 1 + ($y * $ecran.Width + $x) * 3
    , @($o[$i], $o[$i + 1], $o[$i + 2])
}

# Priorité à la personne sur place, puis dessin que la souris traverse.
function Partage($nom, $gdi) {
    "`n== priorité et dessin, $nom"
    $env:TEMOIN = "$tmp/partage-$nom"
    Remove-Item "$env:TEMOIN*" -ErrorAction SilentlyContinue
    $env:VIFDESK_GDI = if ($gdi) { '1' } else { $null }
    $f = Start-Process powershell "-STA -ExecutionPolicy Bypass -WindowStyle Hidden -File $tmp/temoin.ps1" -PassThru
    for ($i = 0; $i -lt 120 -and -not (Test-Path "$env:TEMOIN.pret"); $i++) { Start-Sleep -Milliseconds 500 }
    Start-Sleep 1
    $env:VIFDESK_DIR = "$tmp/hote"
    $h = Start-Process "$bin/examples/sonde.exe" "hote essai-local 47212" -PassThru -NoNewWindow `
        -RedirectStandardOutput "$out/partage-$nom-hote.txt" -RedirectStandardError "$out/partage-$nom-hote.log"
    Start-Sleep 2
    $env:VIFDESK_DIR = "$tmp/client"
    $u = { param($x, $y) "$([int]($x * 65535 / ($ecran.Width - 1))) $([int]($y * 65535 / ($ecran.Height - 1)))" }
    $actions = @("move $(& $u 400 300)", "wait 200", "down", "up", "listen 2000",
        "key 1E", "listen 3500", "key 30", "listen 300",
        "pen $(& $u 200 300) $(& $u 600 300)", "listen 800", "shot $env:TEMOIN-trait.ppm",
        "move $(& $u 300 300)", "wait 100", "down", "up", "listen 300",
        "erase $(& $u 400 200) $(& $u 400 400)", "listen 800", "shot $env:TEMOIN-gomme.ppm",
        "clear", "listen 800", "shot $env:TEMOIN-vide.ppm")
    [IO.File]::WriteAllLines("$env:TEMOIN.actions", [string[]]$actions)
    $c = Start-Process "$bin/examples/sonde.exe" "client 127.0.0.1:47212 essai-local 0" -PassThru -NoNewWindow `
        -RedirectStandardInput "$env:TEMOIN.actions" -RedirectStandardOutput "$out/partage-$nom-client.txt" -RedirectStandardError "$out/partage-$nom-client.log"
    Start-Sleep -Milliseconds 1100
    # Sans la marque de Vifdesk, ce mouvement compte comme celui de la personne sur place.
    for ($i = 0; $i -lt 8; $i++) { [Main]::mouse_event(1, 2, 0, 0, [UIntPtr]::Zero); Start-Sleep -Milliseconds 15 }
    [void]$c.WaitForExit(30000)
    if (-not $c.HasExited) { $c.Kill() }
    Get-Content "$out/partage-$nom-client.txt", "$out/partage-$nom-client.log", "$out/partage-$nom-hote.log" | ForEach-Object { "    $_" }
    $dit = Get-Content -Raw "$out/partage-$nom-client.txt"
    Verifier ($dit -match '(?s)main prise sur place.*main rendue') "l'invité perd puis retrouve la main"
    $texte = if (Test-Path "$env:TEMOIN.txt") { [IO.File]::ReadAllText("$env:TEMOIN.txt") } else { '(rien)' }
    Verifier ($texte -eq 'b') "frappe refusée pendant la priorité, acceptée ensuite : reçu '$texte'"
    $clic = [IO.File]::ReadAllText("$env:TEMOIN.clic")
    Verifier ($clic -eq '300,300') "le clic traverse le dessin : reçu en $clic"
    $rouge = { param($p) $p[0] -gt 200 -and $p[1] -lt 90 -and $p[2] -lt 90 }
    if (Test-Path "$env:TEMOIN-vide.ppm") {
        $a = Pixel "$env:TEMOIN-trait.ppm" 400 300; Verifier (& $rouge $a) "crayon : $a"
        $a = Pixel "$env:TEMOIN-gomme.ppm" 400 300; Verifier (-not (& $rouge $a)) "gomme : $a"
        $a = Pixel "$env:TEMOIN-gomme.ppm" 250 300; Verifier (& $rouge $a) "la gomme ne prend que son passage : $a"
        $a = Pixel "$env:TEMOIN-vide.ppm" 250 300; Verifier (-not (& $rouge $a)) "tout effacer : $a"
    } else { Verifier $false "images du dessin reçues" }
    foreach ($p in $h, $f) { if (-not $p.HasExited) { $p.Kill() } }
    Start-Sleep 1
}
Partage 'dxgi' $false
Partage 'gdi' $true
$env:VIFDESK_GDI = $null

# Fichiers dans les deux sens. L'hôte et le client partagent ici le même presse-papiers ; c'est Windows lui-même
# qui colle ce que l'hôte vient de recevoir.
"`n== fichiers"
$source = "$tmp/source"; $recus = "$tmp/recus"; $colle = "$tmp/colle"
Remove-Item $source, $recus, $colle -Recurse -Force -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force "$source/Dossier été/vide", "$recus/hote", "$recus/client", $colle | Out-Null
$source = (Resolve-Path $source).Path; $colle = (Resolve-Path $colle).Path
$alea = New-Object byte[] 64MB; (New-Object Random 1).NextBytes($alea)
$g = [IO.File]::Create("$source/gros fichier.bin"); 1..16 | ForEach-Object { $g.Write($alea, 0, $alea.Length) }; $g.Close()
[IO.File]::WriteAllText("$source/Dossier été/note.txt", 'bonjour')
$empreinte = (Get-FileHash "$source/gros fichier.bin").Hash
function Conforme($dossier) {
    (Test-Path "$dossier/gros fichier.bin") -and (Get-FileHash "$dossier/gros fichier.bin").Hash -eq $empreinte -and
        (Get-Content "$dossier/Dossier été/note.txt") -eq 'bonjour' -and (Test-Path "$dossier/Dossier été/vide")
}
function Echange($nom, $actions, $port = 47216, $duree = 0, $verbe = 'client') {
    [IO.File]::WriteAllLines("$tmp/fichiers-$nom.actions", [string[]]$actions)
    $env:VIFDESK_DIR = "$tmp/client"; $env:VIFDESK_RECUS = "$recus/client"
    $c = Start-Process "$bin/examples/sonde.exe" "$verbe 127.0.0.1:$port essai-local $duree" -PassThru -NoNewWindow `
        -RedirectStandardInput "$tmp/fichiers-$nom.actions" -RedirectStandardOutput "$out/fichiers-$nom.txt" -RedirectStandardError "$out/fichiers-$nom.log"
    [void]$c.WaitForExit(120000)
    if (-not $c.HasExited) { $c.Kill() }
    Get-Content "$out/fichiers-$nom.txt", "$out/fichiers-$nom.log" | ForEach-Object { "    $_" }
}
$env:VIFDESK_DIR = "$tmp/hote"; $env:VIFDESK_RECUS = "$recus/hote"
$h = Start-Process "$bin/examples/sonde.exe" "hote essai-local 47216" -PassThru -NoNewWindow `
    -RedirectStandardOutput "$out/fichiers-hote.txt" -RedirectStandardError "$out/fichiers-hote.log"
Start-Sleep 1
[Windows.Forms.Clipboard]::SetText('ancien texte')
Echange 'envoi' @('wait 500', "envoie $source\gros fichier.bin|$source\Dossier été", 'wait 500')
Verifier (Conforme "$recus/hote") "envoi : fichiers identiques chez l'hôte"
$liste = @([Windows.Forms.Clipboard]::GetFileDropList())
Verifier ($liste.Count -eq 2 -and -not [Windows.Forms.Clipboard]::ContainsText()) "presse-papiers : $($liste -join ', ')"
(New-Object -ComObject Shell.Application).NameSpace($colle).Self.InvokeVerb('paste')
for ($i = 0; $i -lt 40 -and (Test-Path "$recus/hote/gros fichier.bin"); $i++) { Start-Sleep -Milliseconds 250 }
Start-Sleep 1
Verifier (Conforme $colle) "Windows colle les fichiers reçus"
Verifier (-not (Test-Path "$recus/hote/gros fichier.bin")) "ils sont déplacés, sans seconde copie"
# Session ouverte pour des fichiers : l'hôte n'ouvre la capture qu'à la demande de l'écran.
Echange 'sans-ecran' @("envoie $source\Dossier été", 'listen 500', 'controle', 'listen 2000') 47216 0 'fichiers'
Verifier ((Test-Path "$recus/hote/Dossier été/note.txt") -and -not (Test-Path "$recus/hote/gros fichier.bin")) "envoi sans contrôle de l'écran"
$journal = (Get-Content -Raw "$out/fichiers-hote.log") -replace '(?s)^.*(?=, Files)', ''
Verifier ($journal -match '(?s)^, Files(?:(?!capture de).)*demande l.*capture de') "écran ouvert seulement à la demande"
$copies = New-Object Collections.Specialized.StringCollection
[void]$copies.Add("$source\gros fichier.bin"); [void]$copies.Add("$source\Dossier été")
[Windows.Forms.Clipboard]::SetFileDropList($copies)
$h.Kill(); Start-Sleep 1
$env:VIFDESK_DIR = "$tmp/hote"; $env:VIFDESK_RECUS = "$recus/hote"
$h = Start-Process "$bin/examples/sonde.exe" "hote essai-local 47216" -PassThru -NoNewWindow `
    -RedirectStandardOutput "$out/fichiers-hote-2.txt" -RedirectStandardError "$out/fichiers-hote-2.log"
Start-Sleep 1
Echange 'recup' @('wait 800', 'recupere 1', 'wait 500')
Verifier (Conforme "$recus/client") "récupération : fichiers identiques chez le client"
# Indicatif : la vidéo pendant une grosse récupération, à travers une fibre à 100 Mb/s.
[Windows.Forms.Clipboard]::SetFileDropList($copies)
$p = Start-Process "$bin/examples/lien.exe" "47217 127.0.0.1:47216 10 3 0.3 100 100 100" -PassThru -WindowStyle Hidden
$v = Start-Process "$bin/examples/mire.exe" "960 600 60 20 video" -PassThru -WindowStyle Hidden
Start-Sleep 1
Echange 'video' @('wait 800', 'recupere+ 1', 'wait 2500') 47217 4
foreach ($p in $h, $p, $v) { if (-not $p.HasExited) { $p.Kill() } }
Get-Content "$out/fichiers-hote.log", "$out/fichiers-hote-2.log" | ForEach-Object { "    $_" }
$env:VIFDESK_RECUS = $null
Remove-Item $source, $recus, $colle -Recurse -Force -ErrorAction SilentlyContinue

# Adresse Internet demandée à un vrai serveur public. Indicatif : dépend d'un service extérieur.
"`n== tous les écrans ensemble"
$r = & "$bin/examples/sonde.exe" ensemble 2>&1 | ForEach-Object { "$_" }
$r | ForEach-Object { "    $_" }
Verifier (@($r -match '^capture \d').Count -eq 2 -and @($r -match ', 0 images').Count -eq 0 -and @($r -match ', 0 % de').Count -eq 0) "deux captures de suite, avec une image"

"`n== carte réseau"
$r = & "$bin/examples/sonde.exe" cartes
"    $r"
Verifier ($r -match '^[1-4] cartes') "carte réseau trouvée, pour l'allumage à distance"

"`n== images du presse-papiers"
Add-Type @'
using System; using System.Runtime.InteropServices;
public static class Papiers {
    [DllImport("user32.dll")] public static extern bool OpenClipboard(IntPtr h);
    [DllImport("user32.dll")] public static extern bool CloseClipboard();
}
'@
function Dessin($l, $h, $couleur) {
    $b = New-Object Drawing.Bitmap $l, $h
    $g = [Drawing.Graphics]::FromImage($b); $g.Clear($couleur); $g.Dispose()
    [Windows.Forms.Clipboard]::SetImage($b)
}
Dessin 640 360 ([Drawing.Color]::Teal)
$r = & "$bin/examples/sonde.exe" colle 2>&1 | Out-String
"    $r"
Verifier ($r -match 'image 640x360') "image copiée par un autre programme, lue"
$env:VIFDESK_DIR = "$tmp/hote"
$h = Start-Process "$bin/examples/sonde.exe" 'hote essai-local 47230' -PassThru -NoNewWindow -RedirectStandardOutput "$out/image-hote.txt" -RedirectStandardError "$out/image-hote.log"
Start-Sleep 2
$env:VIFDESK_DIR = "$tmp/client"
[IO.File]::WriteAllLines("$tmp/image.actions", [string[]]@('wait 11000'))
$c = Start-Process "$bin/examples/sonde.exe" 'client 127.0.0.1:47230 essai-local 0' -PassThru -NoNewWindow `
    -RedirectStandardInput "$tmp/image.actions" -RedirectStandardOutput "$out/image-client.txt" -RedirectStandardError "$out/image-client.log"
Start-Sleep 3
Dessin 500 300 ([Drawing.Color]::Crimson)
# Comme un historique du presse-papiers qui le lit au même moment : la copie doit attendre, pas se perdre.
$tenu = [Papiers]::OpenClipboard([IntPtr]::Zero); Start-Sleep -Milliseconds 1200; [void][Papiers]::CloseClipboard()
Verifier $tenu "presse-papiers retenu 1,2 s par un autre programme"
Start-Sleep 5
# Les deux postes partagent ici le même presse-papiers : l'image part de celui qui la voit le premier, ou des deux s'ils la voient
# ensemble. Elle doit passer, et jamais deux fois dans le même sens, sinon elle tourne en rond.
$n, $m = 'hote', 'client' | ForEach-Object { @(Select-String -Path "$out/image-$_.log" 'image 500x300 reçue').Count }
Verifier ($n + $m -ge 1 -and $n -le 1 -and $m -le 1) "image passée d'un poste à l'autre, sans tourner en rond ($n vers l'hôte, $m vers le client)"
$i = [Windows.Forms.Clipboard]::GetImage()
$p = if ($i) { $i.GetPixel(250, 150) }
Verifier ($i -and $i.Width -eq 500 -and $i.Height -eq 300 -and $p.R -eq 220 -and $p.G -eq 20 -and $p.B -eq 60) "image reçue lisible par un autre programme : $($i.Width) x $($i.Height), $p"
foreach ($q in $c, $h) { if (-not $q.HasExited) { $q.Kill() } }
Get-Content "$out/image-hote.log", "$out/image-client.log" | ForEach-Object { "    $_" }

"`n== adresse Internet"
$r = & "$bin/examples/sonde.exe" adresse 2>$null
"    $(if ($r) { $r } else { 'non trouvée' })"

# Pare-feu : la réponse doit suivre les règles posées pour ce programme, copié là où il n'en a aucune.
"`n== pare-feu"
# Pas dans le dossier temporaire : son chemin abrégé (RUNNER~1) est refusé dans une règle.
$copie = (New-Item -ItemType Directory -Force "$bin/pare-feu").FullName
Copy-Item "$bin/examples/sonde.exe" $copie
$avant = Get-NetFirewallProfile | Select-Object Name, Enabled, DefaultInboundAction
$defaut = (Get-NetFirewallProfile -PolicyStore ActiveStore | ForEach-Object { "$($_.Name) $($_.DefaultInboundAction)" }) -join ', '
"    connexions entrantes sans règle : $defaut ; réseau : $((Get-NetConnectionProfile).NetworkCategory -join ', ')"
"    au départ : $(($avant | ForEach-Object { "$($_.Name) $($_.Enabled)" }) -join ', ')"
function PareFeu { (& "$copie/sonde.exe" parefeu 2>&1 | Out-String).Trim() }
try {
    Set-NetFirewallProfile -All -Enabled True -DefaultInboundAction Allow
    $r = PareFeu
    Verifier ($r -match ': false$') "sans règle, entrées permises par défaut : $r"
    Set-NetFirewallProfile -All -DefaultInboundAction Block
    $r = PareFeu
    Verifier ($r -match ': true$') "sans règle, réglage habituel de Windows : $r"
    if ($r -notmatch ': true$') {
        (New-Object -ComObject HNetCfg.FwPolicy2).Rules | Where-Object {
            $_.Enabled -and $_.Direction -eq 1 -and -not $_.ApplicationName -and -not $_.serviceName -and -not $_.LocalAppPackageId -and $_.Protocol -in 17, 256
        } | ForEach-Object { "    règle générale : $($_.Name), ports $($_.LocalPorts), action $($_.Action)" }
    }
    $regle = @{ Program = "$copie\sonde.exe"; Direction = 'Inbound'; Protocol = 'UDP'; Profile = 'Any' }
    New-NetFirewallRule -DisplayName 'vifdesk-essai-oui' @regle -Action Allow | Out-Null
    $r = PareFeu
    Verifier ($r -match ': false$') "programme autorisé : $r"
    if ($r -notmatch ': false$') {
        (New-Object -ComObject HNetCfg.FwPolicy2).Rules | Where-Object Name -eq 'vifdesk-essai-oui' |
            Format-List Name, ApplicationName, serviceName, LocalAppPackageId, Protocol, LocalPorts, Profiles, Enabled, Direction, Action | Out-String
        $env:RUST_LOG = 'debug'; PareFeu; $env:RUST_LOG = $null
    }
    # Le cas courant : autorisé en réseau privé, alors que celui-ci est public.
    Set-NetFirewallRule -DisplayName 'vifdesk-essai-oui' -Profile Private
    $prive = (Get-NetConnectionProfile).NetworkCategory -contains 'Private'
    $r = PareFeu
    Verifier ($r -match ": $((-not $prive).ToString().ToLower())$") "autorisé en privé seulement : $r"
    Set-NetFirewallRule -DisplayName 'vifdesk-essai-oui' -Profile Any
    New-NetFirewallRule -DisplayName 'vifdesk-essai-non' @regle -Action Block | Out-Null
    $r = PareFeu
    Verifier ($r -match ': true$') "programme refusé : $r"
    Set-NetFirewallProfile -All -Enabled False
    $r = PareFeu
    Verifier ($r -match ': false$') "pare-feu éteint : $r"
} catch {
    Verifier $false "pare-feu : $_"
} finally {
    Remove-NetFirewallRule -DisplayName 'vifdesk-essai-*' -ErrorAction SilentlyContinue
    $avant | ForEach-Object { Set-NetFirewallProfile -Name $_.Name -Enabled $_.Enabled -DefaultInboundAction $_.DefaultInboundAction }
}

# Images par seconde et âge de l'image à travers une liaison simulée, avec et sans les réglages de
# `platform::Boost`. Indicatif : la machine n'a pas de carte graphique.
"`n== fluidité"
foreach ($reglage in 'avec', 'sans') {
    $env:VIFDESK_SANS_PRIORITE = if ($reglage -eq 'sans') { '1' } else { $null }
    $env:VIFDESK_DIR = "$tmp/hote"
    $h = Start-Process "$bin/examples/sonde.exe" "hote essai-local 47213" -PassThru -WindowStyle Hidden
    foreach ($l in @(@('réseau local', '0.3 0.2 0 0 0'), @('fibre', '10 3 0.3 50 100'))) {
        $p = Start-Process "$bin/examples/lien.exe" "47214 127.0.0.1:47213 $($l[1])" -PassThru -WindowStyle Hidden
        foreach ($m in 'video', 'fenetre') {
            $v = Start-Process "$bin/examples/mire.exe" "960 600 60 9 $m" -PassThru -WindowStyle Hidden
            Start-Sleep 2
            $env:VIFDESK_DIR = "$tmp/client"
            $r = '' | & "$bin/examples/sonde.exe" client 127.0.0.1:47214 essai-local 4 2>$null | Select-String 'mire|gularit|kb/s'
            "    $reglage réglages, $($l[0]), $m : $($r -join ' ; ')"
            if (-not $v.HasExited) { $v.Kill() }
        }
        $p.Kill()
    }
    $h.Kill()
    Start-Sleep 1
}
$env:VIFDESK_SANS_PRIORITE = $null

"`n== carte graphique"
$r = & "$bin/examples/sonde.exe" carte 2>&1 | ForEach-Object { "$_" }
$r | ForEach-Object { "    $_" }
Verifier (@($r -match '^\d+ encodeur').Count -eq 1) "recherche des cartes graphiques"
# Ces machines n'ont pas de carte : l'encodeur logiciel de Windows passe par le même code, sauf l'attente des événements.
$env:VIFDESK_ENCODEUR = 'logiciel'
$r = & "$bin/examples/sonde.exe" carte 1280 720 2>&1 | ForEach-Object { "$_" }
$r | ForEach-Object { "    $_" }
Verifier (@($r -match 'ms par image').Count -ge 1) "encodeur logiciel de Windows accepté à l'essai"
$env:VIFDESK_DIR = "$tmp/hote"
$h = Start-Process "$bin/examples/sonde.exe" "hote essai-local 47215" -PassThru -NoNewWindow -RedirectStandardOutput "$out/carte-hote.txt" -RedirectStandardError "$out/carte-hote.log"
$v = Start-Process "$bin/examples/mire.exe" "960 600 60 12 video" -PassThru -WindowStyle Hidden
Start-Sleep 2
$env:VIFDESK_DIR = "$tmp/client"
$r = '' | & "$bin/examples/sonde.exe" client 127.0.0.1:47215 essai-local 7 2>"$out/carte-client.log" | Select-String 'mire|gularit|kb/s'
"    $($r -join ' ; ')"
foreach ($q in $v, $h) { if (-not $q.HasExited) { $q.Kill() } }
$env:VIFDESK_ENCODEUR = $null
Start-Sleep 1
$l = @(Select-String -Path "$out/carte-hote.log" 'carte graphique')
$l | ForEach-Object { "    $($_.Line)" }
Verifier (@($l -match "à l'essai").Count -eq 1 -and $l.Count -eq 1) "vidéo confiée à cet encodeur pendant une session, sans retour au processeur"
Verifier (@($r -match ' images différentes/s').Count -ge 1) "la vidéo arrive toujours"
# Pilote qui plante : seul le programme d'essai doit tomber. La session dure plus que les 20 s qui lui sont laissées.
$env:VIFDESK_ENCODEUR = 'panne'
$env:VIFDESK_DIR = "$tmp/hote"
$h = Start-Process "$bin/examples/sonde.exe" "hote essai-local 47216" -PassThru -NoNewWindow -RedirectStandardOutput "$out/panne-hote.txt" -RedirectStandardError "$out/panne-hote.log"
$v = Start-Process "$bin/examples/mire.exe" "960 600 60 32 video" -PassThru -WindowStyle Hidden
Start-Sleep 2
$env:VIFDESK_DIR = "$tmp/client"
$r = '' | & "$bin/examples/sonde.exe" client 127.0.0.1:47216 essai-local 24 2>"$out/panne-client.log" | Select-String 'mire|gularit|kb/s'
"    $($r -join ' ; ')"
Verifier (-not $h.HasExited) "pilote en panne : le partage continue"
foreach ($q in $v, $h) { if (-not $q.HasExited) { $q.Kill() } }
$env:VIFDESK_ENCODEUR = $null
Start-Sleep 1
Select-String -Path "$out/panne-hote.log" 'essai du pilote|terminé en' | ForEach-Object { "    $($_.Line)" }
$l = @(Select-String -Path "$out/panne-hote.log" 'carte graphique')
$l | ForEach-Object { "    $($_.Line)" }
Verifier (@($l -match 'planter').Count -eq 1 -and @($r -match ' images différentes/s').Count -ge 1) "pilote en panne : le processeur garde la vidéo"

function Photo($nom) {
    $image = New-Object Drawing.Bitmap $ecran.Width, $ecran.Height
    [Drawing.Graphics]::FromImage($image).CopyFromScreen(0, 0, 0, 0, $image.Size)
    $image.Save("$out/$nom.png")
}

"`n== application"
$env:VIFDESK_DIR = "$tmp/appli"
'essai-local' | & "$bin/vifdesk.exe" password | Out-Null
# Le menu d'installation a son propre essai.
& "$bin/vifdesk.exe" installer non
$a = Start-Process "$bin/vifdesk.exe" -PassThru -RedirectStandardError "$out/application.log"
Start-Sleep 4
Photo 'application'
# Sans carte graphique, un message doit rester affiché ; avec, c'est l'accueil.
Verifier (-not $a.HasExited) "une fenêtre ou un message reste à l'écran"
if (-not $a.HasExited) { $a.Kill() }
Get-Content "$out/application.log" | ForEach-Object { "    $_" }

# Les serveurs de test n'ont pas de carte graphique : MESA désigne un dossier de DLL OpenGL logicielles.
if ($env:MESA) {
    "`n== application, OpenGL logiciel"
    $logiciel = New-Item -ItemType Directory -Force "$tmp/logiciel"
    Copy-Item "$bin/vifdesk.exe", "$env:MESA/*.dll" $logiciel
    $env:GALLIUM_DRIVER = 'llvmpipe'
    $accueil = Start-Process "$logiciel/vifdesk.exe" -PassThru -RedirectStandardError "$out/accueil.log"
    Start-Sleep 5
    Photo 'accueil'
    $env:VIFDESK_DIR = "$tmp/visionneuse"
    $vue = Start-Process "$logiciel/vifdesk.exe" "view 127.0.0.1" -PassThru -RedirectStandardError "$out/visionneuse.log"
    Start-Sleep 5
    [void](New-Object -ComObject WScript.Shell).AppActivate($vue.Id)
    Start-Sleep -Milliseconds 500
    [Windows.Forms.SendKeys]::SendWait('essai-local')
    Start-Sleep 1
    Photo 'mot-de-passe'
    [Windows.Forms.SendKeys]::SendWait('{ENTER}')
    Start-Sleep 4
    Photo 'visionneuse'
    Verifier (-not $accueil.HasExited) "accueil ouvert"
    Verifier (-not $vue.HasExited) "visionneuse ouverte"
    foreach ($p in $vue, $accueil) { if (-not $p.HasExited) { $p.Kill() } }
    Start-Sleep 1
    Get-Content "$out/accueil.log", "$out/visionneuse.log" | ForEach-Object { "    $_" }
    Verifier ((Get-Content -Raw "$out/accueil.log") -match 'capture de') "la visionneuse a ouvert une session"

    # L'invité tient la souris, mais ne doit pas pouvoir s'accorder lui-même des autorisations.
    "`n== boutons d'autorisation"
    $env:VIFDESK_DIR = "$tmp/appli"
    $accueil = Start-Process "$logiciel/vifdesk.exe" -PassThru -RedirectStandardError "$out/boutons.log"
    Start-Sleep 4
    $fen = Add-Type -Name Cadre -Namespace Essai -PassThru -MemberDefinition @'
[StructLayout(LayoutKind.Sequential)] public struct P { public int X, Y; }
[DllImport("user32.dll")] public static extern bool ClientToScreen(IntPtr h, ref P p);
[DllImport("user32.dll")] public static extern bool SetCursorPos(int x, int y);
[DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
'@
    $accueil.Refresh()
    $p = New-Object Essai.Cadre+P
    $cadre = $fen | Where-Object Name -eq 'Cadre'
    [void]$cadre::ClientToScreen($accueil.MainWindowHandle, [ref]$p)
    $sx = $p.X + 172; $sy = $p.Y + 112
    "    bouton Souris attendu en $sx,$sy"
    $u = "$([int]($sx * 65535 / ($ecran.Width - 1))) $([int]($sy * 65535 / ($ecran.Height - 1)))"
    $env:VIFDESK_DIR = "$tmp/client"
    # Clic, puis Tab et Espace au clavier.
    [IO.File]::WriteAllLines("$tmp/boutons.actions", [string[]]@('wait 1500', "move $u", 'wait 200', 'down', 'wait 80', 'up', 'listen 800',
        'key F', 'key 39', 'key F', 'key 39', 'listen 5000'))
    $c = Start-Process "$bin/examples/sonde.exe" 'client 127.0.0.1 essai-local 0' -PassThru -NoNewWindow `
        -RedirectStandardInput "$tmp/boutons.actions" -RedirectStandardOutput "$out/boutons-client.txt" -RedirectStandardError "$out/boutons-client.log"
    Start-Sleep 5
    Photo 'boutons-invite'
    $apres = @(Get-Content "$out/boutons-client.txt" | Select-String 'permis :').Count
    # Sans la marque de Vifdesk, ce clic compte comme celui de la personne sur place.
    [void]$cadre::SetCursorPos($sx, $sy); Start-Sleep -Milliseconds 200
    [Main]::mouse_event(2, 0, 0, 0, [UIntPtr]::Zero); Start-Sleep -Milliseconds 80; [Main]::mouse_event(4, 0, 0, 0, [UIntPtr]::Zero)
    [void]$c.WaitForExit(20000)
    Photo 'boutons-sur-place'
    foreach ($q in $c, $accueil) { if (-not $q.HasExited) { $q.Kill() } }
    Start-Sleep 1
    Get-Content "$out/boutons-client.txt", "$out/boutons.log" | ForEach-Object { "    $_" }
    $dit = Get-Content -Raw "$out/boutons-client.txt"
    Verifier ($apres -eq 1) "les boutons ignorent l'invité : $apres état(s) reçu(s)"
    Verifier ($dit -match "n'ob.*sur place") "l'invité en est averti"
    Verifier ($dit -match 'mouse: false') "les boutons obéissent à la personne sur place"

    # Les réglages, et leur suite plus bas.
    $env:VIFDESK_DIR = "$tmp/appli"
    $accueil = Start-Process "$logiciel/vifdesk.exe" -PassThru -RedirectStandardError "$out/reglages.log"
    Start-Sleep 4
    $accueil.Refresh()
    $p = New-Object Essai.Cadre+P
    [void]$cadre::ClientToScreen($accueil.MainWindowHandle, [ref]$p)
    [void]$cadre::SetCursorPos($p.X + 402, $p.Y + 80); Start-Sleep -Milliseconds 200
    [Main]::mouse_event(2, 0, 0, 0, [UIntPtr]::Zero); Start-Sleep -Milliseconds 80; [Main]::mouse_event(4, 0, 0, 0, [UIntPtr]::Zero)
    Start-Sleep 1
    Photo 'reglages'
    [void]$cadre::SetCursorPos($p.X + 450, $p.Y + 300); Start-Sleep -Milliseconds 200
    for ($i = 0; $i -lt 3; $i++) { [Main]::mouse_event(0x800, 0, 0, 4294967176, [UIntPtr]::Zero); Start-Sleep -Milliseconds 100 }
    Start-Sleep 1
    Photo 'reglages-suite'
    if (-not $accueil.HasExited) { $accueil.Kill() }

    # Remplacement de l'ancienne version : la seconde fenêtre, même réduite, prend le relais de la première.
    "`n== relais entre deux fenêtres"
    $env:VIFDESK_DIR = "$tmp/appli"
    $w = Add-Type -Name Fenetre -Namespace Essai -PassThru -MemberDefinition @'
[DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr h, int n);
[DllImport("user32.dll")] public static extern bool IsIconic(IntPtr h);
[DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern IntPtr FindWindowEx(IntPtr parent, IntPtr after, string cls, string title);
[DllImport("user32.dll")] public static extern int GetWindowThreadProcessId(IntPtr h, out int pid);
[DllImport("user32.dll")] public static extern bool PostMessage(IntPtr h, uint m, IntPtr w, IntPtr l);
// `MainWindowHandle` désigne une fenêtre interne de winit quand celle de Vifdesk est réduite.
public static IntPtr De(int pid) {
    IntPtr h = IntPtr.Zero; int p;
    while ((h = FindWindowEx(IntPtr.Zero, h, null, "Vifdesk")) != IntPtr.Zero) { GetWindowThreadProcessId(h, out p); if (p == pid) return h; }
    return IntPtr.Zero;
}
'@
    $un = Start-Process "$logiciel/vifdesk.exe" 'reduit' -PassThru -RedirectStandardError "$out/relais-1.log"
    Start-Sleep 4
    $f1 = $w::De($un.Id)
    Verifier ($f1 -ne [IntPtr]::Zero -and $w::IsIconic($f1)) "ouverte réduite avec Windows"
    # Le même programme relancé montre la fenêtre déjà ouverte.
    $bis = Start-Process "$logiciel/vifdesk.exe" -PassThru -RedirectStandardError "$out/relais-bis.log"
    Start-Sleep 3
    Verifier ($bis.HasExited -and -not $w::IsIconic($f1)) "relancé, il ramène la fenêtre déjà ouverte"
    if (-not $bis.HasExited) { $bis.Kill() }
    # Une autre version se trouve ailleurs.
    $neuf = New-Item -ItemType Directory -Force "$tmp/neuf"
    Copy-Item "$logiciel/*" $neuf
    $deux = Start-Process "$neuf/vifdesk.exe" -PassThru -RedirectStandardError "$out/relais-2.log"
    Start-Sleep 4
    Photo 'relais-avant'
    $f2 = $w::De($deux.Id)
    [void]$w::ShowWindow($f2, 6)
    [void]$w::PostMessage($f1, 0x10, [IntPtr]::Zero, [IntPtr]::Zero)
    Start-Sleep 3
    Verifier $un.HasExited "première fenêtre fermée"
    $env:VIFDESK_DIR = "$tmp/client"
    '' | & "$bin/examples/sonde.exe" client 127.0.0.1 essai-local 1 2>$null | ForEach-Object { "    $_" }
    [void]$w::ShowWindow($f2, 9)
    Start-Sleep 1
    Photo 'relais-apres'
    foreach ($p in $deux, $un) { if (-not $p.HasExited) { $p.Kill() } }
    Start-Sleep 1
    Get-Content "$out/relais-2.log" | ForEach-Object { "    $_" }
    Verifier ((Get-Content -Raw "$out/relais-2.log") -match 'capture de') "la seconde fenêtre a pris le relais"
}

if ($echecs) { throw "$($echecs.Count) vérification(s) en échec" }
"`nTout est conforme."
