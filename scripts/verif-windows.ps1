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
[Windows.Forms.Application]::Run($f)
'@
Set-Content "$tmp/temoin.ps1" $temoin

function Essai($nom, $gdi) {
    "`n== $nom"
    $env:TEMOIN = "$tmp/$nom"
    Remove-Item "$tmp/$nom.*" -ErrorAction SilentlyContinue
    $env:VIFDESK_GDI = if ($gdi) { '1' } else { $null }
    $f = Start-Process powershell "-STA -ExecutionPolicy Bypass -WindowStyle Hidden -File $tmp/temoin.ps1" -PassThru
    Start-Sleep 4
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

"`n== application"
$env:VIFDESK_DIR = "$tmp/appli"
'essai-local' | & "$bin/vifdesk.exe" password | Out-Null
Verifier (Test-Path "$tmp/appli/config.json") "ligne de commande"
$a = Start-Process "$bin/vifdesk.exe" -PassThru -RedirectStandardError "$out/application.log"
Start-Sleep 5
$image = New-Object Drawing.Bitmap $ecran.Width, $ecran.Height
[Drawing.Graphics]::FromImage($image).CopyFromScreen(0, 0, 0, 0, $image.Size)
$image.Save("$out/application.png")
# Les serveurs de test n'ont pas de carte graphique : on constate sans faire échouer.
if ($a.HasExited) { "[note]  fenêtre non ouverte (code $($a.ExitCode))" } else { "[ok]    fenêtre ouverte"; $a.Kill() }
Get-Content "$out/application.log" | ForEach-Object { "    $_" }

if ($echecs) { throw "$($echecs.Count) vérification(s) en échec" }
"`nTout est conforme."
