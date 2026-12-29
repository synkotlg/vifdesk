# Essai de l'accès complet sur une machine Windows jetable : installe le service, verrouille la session, la rouvre à distance,
# puis revient d'un écran de connexion où personne n'a de session. À lancer en administrateur, depuis la session affichée.
# Change le mot de passe de l'utilisateur : jamais sur un vrai poste.
param([string]$bin = 'target/release')
$ErrorActionPreference = 'Stop'
if (-not $env:GITHUB_ACTIONS) { throw "réservé aux machines d'essai de GitHub" }
$bin = (Resolve-Path $bin).Path
$out = (New-Item -ItemType Directory -Force preuves-acces).FullName
$tmp = (New-Item -ItemType Directory -Force (Join-Path $env:TEMP 'vifdesk-acces')).FullName
$installe = "$env:ProgramFiles\Vifdesk\vifdesk.exe"
$echecs = @()
function Verifier($ok, $quoi) {
    if ($ok) { "[ok]    $quoi" } else { "[ECHEC] $quoi"; $script:echecs += $quoi }
}
Add-Type -AssemblyName System.Drawing
Add-Type -ReferencedAssemblies System.Collections, System.Runtime.InteropServices -TypeDefinition @'
using System; using System.IO; using System.Collections.Generic; using System.Runtime.InteropServices;
public static class Vue {
    public static int Largeur, Hauteur, Couleurs;
    // Lit une image reçue : ses points en BGRA, ses dimensions et son nombre de couleurs, limité à 1000.
    public static byte[] Lire(string ppm) {
        byte[] o = File.ReadAllBytes(ppm); int d = Array.IndexOf(o, (byte)10) + 1;
        string[] t = System.Text.Encoding.ASCII.GetString(o, 0, d).Split(' ');
        Largeur = int.Parse(t[1]); Hauteur = int.Parse(t[2]);
        byte[] b = new byte[Largeur * Hauteur * 4]; var vues = new HashSet<int>();
        for (int i = 0, j = d; i < b.Length; i += 4, j += 3) {
            b[i] = o[j + 2]; b[i + 1] = o[j + 1]; b[i + 2] = o[j]; b[i + 3] = 255;
            if (vues.Count < 1000) vues.Add(o[j] << 16 | o[j + 1] << 8 | o[j + 2]);
        }
        Couleurs = vues.Count;
        return b;
    }
    // Part des pixels qui diffèrent entre deux images reçues.
    public static double Ecart(string a, string b) {
        byte[] x = File.ReadAllBytes(a), y = File.ReadAllBytes(b); if (x.Length != y.Length) return 100;
        int d = Array.IndexOf(x, (byte)10) + 1, n = 0, t = 0;
        for (int i = d; i + 2 < x.Length; i += 21) { t++; if (Math.Abs(x[i] - y[i]) + Math.Abs(x[i + 1] - y[i + 1]) + Math.Abs(x[i + 2] - y[i + 2]) > 24) n++; }
        return Math.Round(100.0 * n / t, 1);
    }
    [DllImport("kernel32.dll")] static extern int WTSGetActiveConsoleSessionId();
    public static int Affichee() { return WTSGetActiveConsoleSessionId(); }
    [DllImport("user32.dll")] public static extern bool LockWorkStation();
}
'@
function Client($nom, [string[]]$actions, $port = 47110) {
    [IO.File]::WriteAllLines("$tmp/$nom.actions", $actions)
    $env:VIFDESK_DIR = "$tmp/client"
    $c = Start-Process "$bin/examples/sonde.exe" "client 127.0.0.1:$port essai-local 0" -PassThru -NoNewWindow `
        -RedirectStandardInput "$tmp/$nom.actions" -RedirectStandardOutput "$out/$nom.txt" -RedirectStandardError "$out/$nom.log"
    [void]$c.WaitForExit(40000)
    if (-not $c.HasExited) { $c.Kill() }
    Get-Content "$out/$nom.txt", "$out/$nom.log" -Encoding UTF8 | ForEach-Object { "    $_" }
}
function Voir($nom) {
    if (-not (Test-Path "$tmp/$nom.ppm")) { Verifier $false "image $nom reçue"; return }
    $points = [Vue]::Lire("$tmp/$nom.ppm")
    $m = New-Object Drawing.Bitmap ([Vue]::Largeur), ([Vue]::Hauteur)
    $l = $m.LockBits([Drawing.Rectangle]::new(0, 0, $m.Width, $m.Height), 'WriteOnly', 'Format32bppArgb')
    [Runtime.InteropServices.Marshal]::Copy($points, 0, $l.Scan0, $points.Length)
    $m.UnlockBits($l); $m.Save("$out/$nom.png"); $m.Dispose()
    # Windows affiche parfois l'horloge avant son fond d'écran : du blanc adouci sur du noir, 17 couleurs. Une image vide en a moins de 10.
    Verifier ([Vue]::Couleurs -gt 10) "image $nom : $([Vue]::Couleurs) couleurs"
}
# Un rideau se lève à la première touche ; l'espace est ensuite effacé, au cas où le mot de passe était déjà demandé.
function Visible {
    try { $i = New-Object Drawing.Bitmap 64, 64; [Drawing.Graphics]::FromImage($i).CopyFromScreen(0, 0, 0, 0, $i.Size); $true } catch { $false }
}

"== installation"
$moi = (Get-Process -Id $PID).SessionId
"    session $moi, session affichée $([Vue]::Affichee()), utilisateur $env:USERNAME"
$p = Start-Process "$bin/vifdesk.exe" 'service install' -PassThru -Wait -NoNewWindow -RedirectStandardError "$out/installation.log"
Get-Content "$out/installation.log" -Encoding UTF8 | ForEach-Object { "    $_" }
Verifier ($p.ExitCode -eq 0) "installation"
Start-Sleep 3
$s = Get-Service Vifdesk
Verifier ($s.Status -eq 'Running' -and $s.StartType -eq 'Automatic') "service : $($s.Status), $($s.StartType)"
$agents = @(Get-CimInstance Win32_Process -Filter "Name='vifdesk.exe'" | Where-Object CommandLine -match 'service agent')
Verifier ($agents.Count -eq 1 -and $agents[0].SessionId -eq [Vue]::Affichee()) "un agent, dans la session affichée"
$qui = ($agents | Invoke-CimMethod -MethodName GetOwner).User
Verifier ($qui -eq 'SYSTEM') "l'agent appartient au système : $qui"
$droits = (icacls "$env:ProgramFiles\Vifdesk\poste" | Select-Object -First 3) -join ' '
Verifier ($droits -notmatch 'Users|Everyone|Authenticated') "réglages de l'agent à l'abri : $droits"
Verifier ([bool](Get-NetFirewallRule -DisplayName 'Vifdesk (acc*' -ErrorAction SilentlyContinue)) "règle de pare-feu"
Verifier (Test-Path "$env:ProgramData\Microsoft\Windows\Start Menu\Programs\Vifdesk.lnk") "raccourci du menu Démarrer"

"`n== hôte dans la session"
$env:VIFDESK_DIR = "$tmp/hote"
'essai-local' | & "$bin/vifdesk.exe" password | Out-Null
$h = Start-Process $installe 'host' -PassThru -NoNewWindow -RedirectStandardOutput "$out/hote.txt" -RedirectStandardError "$out/hote.log"
Start-Sleep 3
Client 'avant' @('wait 1500', "shot $tmp/avant.ppm", 'listen 200')
Voir 'avant'
Verifier ((Get-Content -Raw "$out/avant.txt") -match 'complet : true') "l'invité sait que l'accès complet est là"
# Même version ailleurs sur le disque : l'agent doit refuser de lui prêter ses droits.
$env:VIFDESK_DIR = "$tmp/intrus"
$i = Start-Process "$bin/examples/sonde.exe" 'hote essai-local 47299' -PassThru -NoNewWindow -RedirectStandardOutput "$out/intrus.txt" -RedirectStandardError "$out/intrus.log"
Start-Sleep 2
$env:VIFDESK_DIR = "$tmp/client"
$r = 'listen 800' | & "$bin/examples/sonde.exe" client 127.0.0.1:47299 essai-local 0 2>$null | Out-String
Verifier ($r -notmatch 'complet : true') "un autre programme n'obtient pas l'accès complet"
# Les gestes passent par l'agent pour l'hôte installé, et directement pour l'autre. Indicatif, dans une zone de texte.
$champ = "$tmp/champ.ps1"
[IO.File]::WriteAllText($champ, @'
Add-Type -AssemblyName System.Windows.Forms, System.Drawing
$f = New-Object Windows.Forms.Form -Property @{ StartPosition = 'Manual'; Location = '100,100'; Size = '500,300'; TopMost = $true; Text = 'essai' }
$f.Controls.Add((New-Object Windows.Forms.TextBox -Property @{ Multiline = $true; Dock = 'Fill'; WordWrap = $true }))
[Windows.Forms.Application]::Run($f)
'@)
$c = Start-Process powershell "-STA -ExecutionPolicy Bypass -WindowStyle Hidden -File $champ" -PassThru
for ($k = 0; $k -lt 40; $k++) { $c.Refresh(); if ($c.MainWindowTitle -eq 'essai') { break }; Start-Sleep -Milliseconds 250 }
Start-Sleep 1
foreach ($k in 1, 2) {
    foreach ($v in @(@('agent', 47110), @('direct', 47299))) {
        "    -- $($v[0])"
        Client "touches-$($v[0])-$k" @('wait 700', 'move 22000 23000', 'wait 100', 'down', 'up', 'listen 500', 'latency 15') $v[1] | Select-String 'latence|Error'
    }
}
foreach ($q in $c, $i) { if (-not $q.HasExited) { $q.Kill() } }

"`n== session verrouillée"
# Mot de passe connu d'elle seule, pour cette machine qui disparaît après l'essai.
$secret = 'Vif' + -join (1..12 | ForEach-Object { 'abcdefghjkmnpqrstuvwxyz23456789'[(Get-Random 31)] }) + '7'
"::add-mask::$secret"
Set-LocalUser $env:USERNAME -Password (ConvertTo-SecureString $secret -AsPlainText -Force)
Verifier (Visible) "écran lisible par un programme ordinaire avant"
[void][Vue]::LockWorkStation()
Start-Sleep 4
Verifier (-not (Visible)) "écran caché aux programmes ordinaires une fois verrouillé"
Client 'verrou' @('wait 5000', "shot $tmp/verrou.ppm", 'attention', 'wait 3000', "shot $tmp/attention.ppm", 'key 39', 'wait 1500', 'key E',
    "shot $tmp/saisie.ppm", "type $secret", 'wait 500', "shot $tmp/tape.ppm", 'key 1C', 'wait 6000', "shot $tmp/rouvert.ppm")
foreach ($n in 'verrou', 'attention', 'saisie', 'tape', 'rouvert') { Voir $n }
if (Test-Path "$tmp/rouvert.ppm") {
    "    écarts : verrou et avant $([Vue]::Ecart("$tmp/verrou.ppm", "$tmp/avant.ppm")) %, rouvert et avant $([Vue]::Ecart("$tmp/rouvert.ppm", "$tmp/avant.ppm")) %"
    Verifier ([Vue]::Ecart("$tmp/verrou.ppm", "$tmp/avant.ppm") -gt 20) "l'invité voit l'écran verrouillé"
}
Verifier (Visible) "session rouverte à distance"

"`n== écran de connexion, personne"
# L'hôte de la session reste ouvert : il doit céder la place à l'agent, puis la reprendre.
$avant = [Vue]::Affichee()
& tsdiscon.exe
Start-Sleep 12
"    session affichée : $avant, puis $([Vue]::Affichee())"
& query.exe session | ForEach-Object { "    $_" }
Verifier ([Vue]::Affichee() -ne $avant) "autre session affichée"
Verifier ((Get-Content -Raw "$out/hote.txt" -Encoding UTF8) -match 'prend la suite') "l'hôte de la session a cédé la place"
# Personne n'est devant ce poste : ni l'arrivée ni Ctrl+Alt+Suppr ne doivent passer pour un geste sur place, qui arrêterait l'invité.
Client 'arrivee' @('listen 2500')
Client 'suppr' @('attention', 'listen 4500')
foreach ($n in 'arrivee', 'suppr') { Verifier ((Get-Content -Raw "$out/$n.txt") -notmatch 'prise sur place') "l'invité garde la main : $n" }
Client 'connexion' @('wait 2000', "shot $tmp/connexion.ppm", 'attention', 'wait 3000', 'key 39', 'wait 1500', 'key E', "shot $tmp/connexion-saisie.ppm", "type $secret",
    'wait 500', 'key 1C', 'listen 9000')
Voir 'connexion'
Voir 'connexion-saisie'
Start-Sleep 3
"    session affichée : $([Vue]::Affichee())"
Verifier ([Vue]::Affichee() -eq $moi) "session retrouvée depuis l'écran de connexion"
Client 'retour' @('wait 1500', "shot $tmp/retour.ppm", 'listen 200')
Voir 'retour'
Verifier (@(Select-String "$out/hote.log" -Pattern 'session \d+ : sonde').Count -ge 3) "l'hôte de la session a repris la suite"
if (-not $h.HasExited) { $h.Kill() }
Start-Sleep 1
Get-Content "$out/hote.txt", "$out/hote.log" -Encoding UTF8 | ForEach-Object { "    $_" }

"`n== retrait"
foreach ($n in 'service', 'agent') {
    Copy-Item "$env:ProgramFiles\Vifdesk\poste\$n.log" "$out/$n-systeme.log" -ErrorAction SilentlyContinue
    if (Test-Path "$out/$n-systeme.log") { "    -- $n"; Get-Content "$out/$n-systeme.log" -Encoding UTF8 | ForEach-Object { "    $_" } }
}
$p = Start-Process "$bin/vifdesk.exe" 'service remove' -PassThru -Wait -NoNewWindow -RedirectStandardError "$out/retrait.log"
Get-Content "$out/retrait.log" -Encoding UTF8 | ForEach-Object { "    $_" }
Start-Sleep 1
Verifier ($p.ExitCode -eq 0 -and -not (Get-Service Vifdesk -ErrorAction SilentlyContinue)) "service retiré"
Verifier (-not (Test-Path "$env:ProgramFiles\Vifdesk")) "dossier retiré"
Verifier (-not (Get-NetFirewallRule -DisplayName 'Vifdesk (acc*' -ErrorAction SilentlyContinue)) "règle de pare-feu retirée"
$regle = Get-ItemProperty 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System'
Verifier ($null -eq $regle.SoftwareSASGeneration) "réglage de Ctrl+Alt+Suppr rendu : $($regle.SoftwareSASGeneration)"

if ($echecs) { throw "$($echecs.Count) vérification(s) en échec" }
"`nTout est conforme."
# Sinon, le code de `query.exe`, qui n'est pas nul même en cas de succès, serait celui de l'essai.
exit 0
