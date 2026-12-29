# Essai du menu d'installation sur une machine Windows jetable : vrais clics dans la fenêtre, puis ce qui est posé et ce qui est
# retiré, pour la personne puis dans les dossiers du système. À lancer en administrateur.
param([string]$bin = 'target/release')
$ErrorActionPreference = 'Stop'
if (-not $env:GITHUB_ACTIONS) { throw "réservé aux machines d'essai de GitHub" }
$bin = (Resolve-Path $bin).Path
$out = (New-Item -ItemType Directory -Force preuves-installation).FullName
$tmp = (New-Item -ItemType Directory -Force (Join-Path $env:TEMP 'vifdesk-installation')).FullName
$echecs = @()
function Verifier($ok, $quoi) {
    if ($ok) { "[ok]    $quoi" } else { "[ECHEC] $quoi"; $script:echecs += $quoi }
}
function Attendre($secondes, [scriptblock]$quoi) {
    for ($i = 0; $i -lt $secondes * 2; $i++) { if (& $quoi) { return $true }; Start-Sleep -Milliseconds 500 }
    [bool](& $quoi)
}
Add-Type -AssemblyName System.Windows.Forms, System.Drawing
Add-Type @'
using System; using System.Runtime.InteropServices;
public static class Main {
    [StructLayout(LayoutKind.Sequential)] public struct P { public int X, Y; }
    [DllImport("user32.dll")] public static extern bool ClientToScreen(IntPtr h, ref P p);
    [StructLayout(LayoutKind.Sequential)] public struct R { public int Left, Top, Right, Bottom; }
    [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out R r);
    [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
    [DllImport("user32.dll")] public static extern int GetWindowThreadProcessId(IntPtr h, out int pid);
    [DllImport("user32.dll")] public static extern bool IsZoomed(IntPtr h);
    [DllImport("user32.dll")] public static extern bool SetCursorPos(int x, int y);
    [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
    [DllImport("user32.dll")] public static extern bool SetWindowPos(IntPtr h, IntPtr after, int x, int y, int w, int t, uint f);
    [DllImport("user32.dll")] public static extern void mouse_event(uint f, int x, int y, uint d, UIntPtr e);
}
'@
$ecran = [Windows.Forms.Screen]::PrimaryScreen.Bounds
function Photo($nom) {
    $image = New-Object Drawing.Bitmap $ecran.Width, $ecran.Height
    [Drawing.Graphics]::FromImage($image).CopyFromScreen(0, 0, 0, 0, $image.Size)
    $image.Save("$out/$nom.png")
}
# Position dans la fenêtre, en pixels.
function Clic($p, $x, $y) {
    $p.Refresh()
    $c = New-Object Main+P
    [void][Main]::SetForegroundWindow($p.MainWindowHandle)
    [void][Main]::ClientToScreen($p.MainWindowHandle, [ref]$c)
    [void][Main]::SetCursorPos($c.X + $x, $c.Y + $y); Start-Sleep -Milliseconds 250
    [Main]::mouse_event(2, 0, 0, 0, [UIntPtr]::Zero); Start-Sleep -Milliseconds 80; [Main]::mouse_event(4, 0, 0, 0, [UIntPtr]::Zero)
    Start-Sleep -Milliseconds 700
}
function Cadre($p) { $p.Refresh(); $r = New-Object Main+R; [void][Main]::GetWindowRect($p.MainWindowHandle, [ref]$r); $r }
function Titre($p) { $p.Refresh(); if ($p.HasExited) { '(fermé)' } else { $p.MainWindowTitle } }
# Par la fin du chemin : le dossier temporaire a deux noms, dont un court.
function Ouverts($exe) {
    $fin = '*\' + ((Split-Path (Split-Path $exe)) | Split-Path -Leaf) + '\' + ((Split-Path $exe) | Split-Path -Leaf) + '\vifdesk.exe'
    @(Get-Process vifdesk -ErrorAction SilentlyContinue | Where-Object Path -like $fin)
}
function Devant($p) { $qui = 0; [void][Main]::GetWindowThreadProcessId([Main]::GetForegroundWindow(), [ref]$qui); $p -and $qui -eq $p.Id }
function Fermer { Get-Process vifdesk -ErrorAction SilentlyContinue | Where-Object SessionId -eq (Get-Process -Id $PID).SessionId | Stop-Process -Force; Start-Sleep 1 }
function Cible($lien) { if (Test-Path $lien) { (New-Object -ComObject WScript.Shell).CreateShortcut($lien).TargetPath } }
function Valeur($cle, $nom) { (Get-ItemProperty $cle -ErrorAction SilentlyContinue).$nom }
function Reglage($nom) { (Get-Content -Raw "$env:VIFDESK_DIR/config.json" -Encoding UTF8 | ConvertFrom-Json).$nom }
# Sans attendre les programmes qu'il lance à son tour.
function Lancer($exe, $arguments, $nom) {
    $p = Start-Process $exe $arguments -PassThru -NoNewWindow -RedirectStandardOutput "$out/$nom.txt" -RedirectStandardError "$out/$nom.log"
    [void]$p.Handle
    [void]$p.WaitForExit(45000)
    # Une question de Windows à laquelle personne ne répond ?
    if (-not $p.HasExited) { Photo "$nom-bloque"; $p.Kill() }
    Get-Content "$out/$nom.log" -Encoding UTF8 | ForEach-Object { "    $_" }
    Verifier ($p.HasExited -and $p.ExitCode -eq 0) "commande : vifdesk $arguments"
}

$fiche = 'Software\Microsoft\Windows\CurrentVersion\Uninstall\Vifdesk'
$demarrage = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'
$dossier = "$env:LOCALAPPDATA\Programs\Vifdesk"
$perso = "$dossier\vifdesk.exe"
$systeme = "$env:ProgramFiles\Vifdesk\vifdesk.exe"
$bureau = Join-Path ([Environment]::GetFolderPath('Desktop')) 'Vifdesk.lnk'
$menu = Join-Path ([Environment]::GetFolderPath('Programs')) 'Vifdesk.lnk'
$env:VIFDESK_DIR = "$tmp/reglages"
$env:GALLIUM_DRIVER = 'llvmpipe'
# Comme un programme téléchargé, marque de Windows comprise.
$depart = "$tmp\telecharge\vifdesk.exe"
New-Item -ItemType Directory -Force "$tmp/telecharge", $dossier | Out-Null
Copy-Item "$bin/vifdesk.exe", "$env:MESA/*.dll" "$tmp/telecharge"
Set-Content $depart -Stream Zone.Identifier -Value "[ZoneTransfer]`r`nZoneId=3"
# OpenGL logiciel, déjà là quand le programme installé s'ouvre.
Copy-Item "$env:MESA/*.dll" $dossier
$version = (& $depart version | Out-String).Trim().Split(' ')[0]

"== menu du premier lancement, version $version"
$p = Start-Process $depart -PassThru -RedirectStandardError "$out/menu.log"
Verifier (Attendre 20 { (Titre $p) -eq 'Installer Vifdesk' }) "le menu s'ouvre : $(Titre $p)"
Start-Sleep 2
Photo 'menu'
$p.Refresh(); $avant = $p.TotalProcessorTime.TotalMilliseconds; Start-Sleep 3; $p.Refresh()
$repos = $p.TotalProcessorTime.TotalMilliseconds - $avant
Verifier ($repos -lt 90) "au repos : $repos ms de processeur en 3 s"
Clic $p 543 160
Photo 'menu-choix'
Clic $p 70 559
Verifier (Attendre 30 { $p.HasExited }) "installé, le menu se ferme"
if (-not $p.HasExited) { Photo 'menu-reste' }
Verifier (Attendre 20 { $q = Ouverts $perso; $q.Count -eq 1 -and $q[0].MainWindowTitle -eq 'Vifdesk' }) "le programme installé s'ouvre"
Start-Sleep 3
Photo 'installe'
Verifier (Devant (Ouverts $perso)[0]) "sa fenêtre est devant les autres"
Verifier ((Test-Path $perso) -and (Get-FileHash $perso).Hash -eq (Get-FileHash $depart).Hash) "programme dans le dossier de la personne"
Verifier (-not (Get-Item $perso -Stream Zone.Identifier -ErrorAction SilentlyContinue)) "sans la marque « venu d'Internet »"
Verifier ((Cible $menu) -eq $perso) "menu Démarrer : $(Cible $menu)"
Verifier ((Cible $bureau) -eq $perso) "icône sur le bureau : $(Cible $bureau)"
Verifier ((Valeur $demarrage 'Vifdesk') -eq "`"$perso`" reduit") "démarrage de Windows : $(Valeur $demarrage 'Vifdesk')"
Verifier ((Valeur "HKCU:\$fiche" 'DisplayVersion') -eq $version) "applications installées : version $(Valeur "HKCU:\$fiche" 'DisplayVersion')"
Verifier (-not (Reglage 'no_update') -and (Reglage 'internet') -and -not (Reglage 'portable')) "choix enregistrés"
Verifier (-not (Get-Service Vifdesk -ErrorAction SilentlyContinue)) "aucun service"

"`n== barre de titre"
$q = (Ouverts $perso)[0]
# Windows place chaque nouvelle fenêtre un peu plus loin : ses boutons pourraient sortir de ce petit écran.
[void][Main]::SetWindowPos($q.MainWindowHandle, [IntPtr]::Zero, 20, 20, 0, 0, 0x15); Start-Sleep -Milliseconds 500
$r = Cadre $q
"    fenêtre de $($r.Right - $r.Left) x $($r.Bottom - $r.Top)"
Clic $q ($r.Right - $r.Left - 68) 20
Photo 'agrandie'
$g = Cadre $q; $place = [Windows.Forms.Screen]::PrimaryScreen.WorkingArea
Verifier ([Main]::IsZoomed($q.MainWindowHandle) -and [Math]::Abs($g.Right - $g.Left - $place.Width) -le 20) "agrandie : $($g.Right - $g.Left) x $($g.Bottom - $g.Top), place de $($place.Width) x $($place.Height)"
Clic $q ($place.Width - 68) 20
$g = Cadre $q
Verifier (-not [Main]::IsZoomed($q.MainWindowHandle) -and $g.Left -eq $r.Left -and $g.Right -eq $r.Right) "rétablie à la même place"
[void][Main]::SetCursorPos($r.Left + 300, $r.Top + 20); Start-Sleep -Milliseconds 200
[Main]::mouse_event(2, 0, 0, 0, [UIntPtr]::Zero)
for ($i = 1; $i -le 12; $i++) { Start-Sleep -Milliseconds 40; [void][Main]::SetCursorPos($r.Left + 300 + 3 * $i, $r.Top + 20 + 4 * $i) }
Start-Sleep -Milliseconds 200
[Main]::mouse_event(4, 0, 0, 0, [UIntPtr]::Zero); Start-Sleep -Milliseconds 700
$g = Cadre $q
Verifier ($g.Left - $r.Left -in 20..36 -and $g.Top - $r.Top -in 28..48) "glissée de $($g.Left - $r.Left), $($g.Top - $r.Top)"
[void][Main]::SetCursorPos($g.Left + 2, $g.Top + 300); Start-Sleep -Milliseconds 200
[Main]::mouse_event(2, 0, 0, 0, [UIntPtr]::Zero)
for ($i = 1; $i -le 10; $i++) { Start-Sleep -Milliseconds 40; [void][Main]::SetCursorPos($g.Left + 2 + 5 * $i, $g.Top + 300) }
Start-Sleep -Milliseconds 200
[Main]::mouse_event(4, 0, 0, 0, [UIntPtr]::Zero); Start-Sleep -Milliseconds 700
$e = Cadre $q
Verifier ($e.Left - $g.Left -in 44..56 -and $e.Right -eq $g.Right) "étirée par le bord gauche : $($e.Left - $g.Left)"
[void][Main]::SetCursorPos($e.Right - 24, $e.Top + 20); Start-Sleep 1
Photo 'fermer'
Clic $q ($e.Right - $e.Left - 24) 20
Verifier (Attendre 10 { $q.HasExited }) "fermée par sa croix"

"`n== le programme téléchargé, ouvert une seconde fois"
$p = Start-Process $depart -PassThru -RedirectStandardError "$out/second.log"
Verifier (Attendre 15 { $p.HasExited }) "il laisse la place au programme installé"
Start-Sleep 2
Verifier ((Ouverts $perso).Count -eq 1 -and (Ouverts $depart).Count -eq 0) "un seul Vifdesk ouvert"

"`n== désinstallation, depuis les réglages de Windows"
$commande = Valeur "HKCU:\$fiche" 'UninstallString'
Verifier ($commande -eq "`"$perso`" desinstaller") "commande : $commande"
$p = Start-Process $perso 'desinstaller' -PassThru -RedirectStandardError "$out/desinstaller.log"
Verifier (Attendre 20 { (Titre $p) -eq 'Désinstaller Vifdesk' }) "la fenêtre s'ouvre : $(Titre $p)"
Start-Sleep 2
Photo 'desinstaller'
Clic $p 81 244
Verifier (Attendre 20 { -not (Test-Path $perso) }) "programme retiré"
Start-Sleep 1
Photo 'desinstalle'
Verifier ((Ouverts $perso).Count -le 1) "le Vifdesk ouvert est fermé"
Verifier (-not (Test-Path $menu) -and -not (Test-Path $bureau)) "raccourcis retirés"
Verifier (-not (Valeur $demarrage 'Vifdesk') -and -not (Test-Path "HKCU:\$fiche")) "démarrage et liste des applications nettoyés"
Verifier (Test-Path "$env:VIFDESK_DIR/config.json") "réglages gardés"
Fermer
$reste = @(Get-ChildItem $dossier -ErrorAction SilentlyContinue | Where-Object Extension -ne '.dll')
Verifier ($reste.Count -eq 0) "rien d'autre dans le dossier : $($reste.Name)"

"`n== sans installer"
$p = Start-Process $depart -PassThru -RedirectStandardError "$out/sans.log"
[void](Attendre 20 { (Titre $p) -eq 'Installer Vifdesk' }); Start-Sleep 2
Clic $p 207 559
Verifier (Attendre 20 { $p.HasExited -and (Ouverts $depart | Where-Object MainWindowTitle -eq 'Vifdesk') }) "Vifdesk s'ouvre sans être installé"
Start-Sleep 1
Photo 'sans-installer'
Verifier (Devant (Ouverts $depart)[0]) "sa fenêtre est devant les autres"
Verifier ((Reglage 'portable') -and -not (Test-Path $perso)) "choix retenu, rien n'est installé"
Fermer
$p = Start-Process $depart -PassThru -RedirectStandardError "$out/sans-2.log"
Verifier (Attendre 20 { (Titre $p) -eq 'Vifdesk' }) "le menu ne revient pas : $(Titre $p)"
Fermer

"`n== dossiers du système"
Lancer $depart 'installer oui bureau sans-maj complet' 'systeme'
Photo 'systeme'
Verifier ((Get-Service Vifdesk -ErrorAction SilentlyContinue).Status -eq 'Running') "service en marche"
Verifier ((Cible $bureau) -eq $systeme) "icône sur le bureau : $(Cible $bureau)"
Verifier ((Valeur $demarrage 'Vifdesk') -eq "`"$systeme`" reduit") "démarrage de Windows : $(Valeur $demarrage 'Vifdesk')"
Verifier ((Valeur "HKLM:\$fiche" 'DisplayVersion') -eq $version -and -not (Test-Path "HKCU:\$fiche")) "une seule fiche, pour tout le PC"
Verifier (Reglage 'no_update') "mises à jour automatiques coupées, comme demandé"
Verifier (Attendre 10 { @(Ouverts $systeme | Where-Object SessionId -eq (Get-Process -Id $PID).SessionId).Count -ge 1 }) "le programme installé s'ouvre"

"`n== retour au dossier de la personne"
Lancer $depart 'installer oui demarrage' 'retour'
Verifier (-not (Get-Service Vifdesk -ErrorAction SilentlyContinue)) "service retiré"
Verifier (-not (Test-Path $systeme) -and -not (Test-Path "HKLM:\$fiche")) "programme du système et sa fiche retirés"
Verifier ((Test-Path $perso) -and (Valeur $demarrage 'Vifdesk') -eq "`"$perso`" reduit") "installé pour la personne"
Verifier (-not (Test-Path $bureau)) "icône retirée, comme demandé"

"`n== tout effacer"
Lancer $perso 'desinstaller oui tout' 'tout'
Verifier (-not (Test-Path $perso) -and -not (Test-Path $menu) -and -not (Test-Path "HKCU:\$fiche") -and -not (Valeur $demarrage 'Vifdesk')) "plus rien d'installé"
Verifier (-not (Test-Path "$env:VIFDESK_DIR/config.json")) "réglages effacés"
Fermer

if ($echecs) { throw "$($echecs.Count) échec(s) : $($echecs -join ' ; ')" }
"`nMenu d'installation : tout est bon."
