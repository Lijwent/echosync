<#
.SYNOPSIS
  Brings the Windows test/build VM to the state EchoSync's tests expect.

.DESCRIPTION
  Idempotent: every step checks first and only changes what differs, so it can
  run on a fresh Hyper-V Quick Create VM (after bootstrap.ps1) or again on one
  that already works. Run it elevated; over SSH it is, for an administrator
  key login. tools/vm-windows.sh provision copies this folder over and runs it.

  -Check reports what would change and changes nothing.

  Steps:
    1. Packages and Visual Studio components (configuration.winget).
    2. Rust: stable MSVC toolchain, rustfmt/clippy, the Tauri CLI (M5).
    3. WebView2 runtime present (built into Windows 11; Tauri app, M5).
    4. OpenSSH server running at boot, administrator key in place.
    5. Firewall: inbound UDP for the echosync binaries wherever they are built.
    6. Power: never sleep on AC (an asleep VM drops tests and SSH).
    7. Work folders: C:\dev\echosync (a clone of the repository, for
       development on the VM), C:\dev\echosync-sync (what
       tools/vm-windows.sh sends, overwritten at each sync), C:\dev\infra.
#>
param(
    [switch]$Check,
    # Public keys allowed to log in (administrator account). Empty: keep the
    # existing file as is.
    [string[]]$AuthorizedKeys = @(),
    [string]$WorkRoot = 'C:\dev',
    # Cloned into $WorkRoot\echosync when missing (never updated afterwards:
    # that checkout belongs to whoever develops on the VM).
    [string]$RepoUrl = 'https://github.com/Lijwent/echosync.git',
    [string]$Branch = 'm5-desktop'
)
$ErrorActionPreference = 'Stop'
$drift = 0

function Step([string]$name, [scriptblock]$test, [scriptblock]$fix) {
    $ok = & $test
    if ($ok) { Write-Host "ok      $name"; return }
    if ($Check) { Write-Host "DRIFT   $name"; $script:drift++; return }
    Write-Host "fixing  $name"
    & $fix
    if (-not (& $test)) { throw "still not in state after fixing: $name" }
}

$principal = New-Object Security.Principal.WindowsPrincipal([Security.Principal.WindowsIdentity]::GetCurrent())
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    throw 'Run elevated (administrator).'
}

# 1. Packages ---------------------------------------------------------------
$config = Join-Path $PSScriptRoot 'configuration.winget'
Step 'winget configuration (Git, CMake, Rustup, VS 2022 + C++ tools, SDK)' {
    winget configure test -f $config --accept-configuration-agreements --disable-interactivity *> $null
    $LASTEXITCODE -eq 0
} {
    winget configure -f $config --accept-configuration-agreements --disable-interactivity
    if ($LASTEXITCODE -ne 0) { throw "winget configure failed ($LASTEXITCODE)" }
}

# Tools installed above are not on this session's PATH yet.
$env:Path = [Environment]::GetEnvironmentVariable('Path', 'Machine') + ';' +
            [Environment]::GetEnvironmentVariable('Path', 'User')
$cargoBin = Join-Path $HOME '.cargo\bin'
if ($env:Path -notlike "*$cargoBin*") { $env:Path += ";$cargoBin" }

# 2. Rust -------------------------------------------------------------------
Step 'Rust stable-x86_64-pc-windows-msvc is the default' {
    (& rustup default 2>$null) -match '^stable-x86_64-pc-windows-msvc'
} {
    rustup set default-host x86_64-pc-windows-msvc
    rustup default stable-x86_64-pc-windows-msvc
}
Step 'rustfmt and clippy' {
    $c = & rustup component list --installed 2>$null
    ($c -match '^rustfmt') -and ($c -match '^clippy')
} {
    rustup component add rustfmt clippy
}
Step 'Tauri CLI 2 (cargo tauri)' {
    # Through cmd: PowerShell 5.1 turns a native command's stderr into a
    # terminating error under ErrorActionPreference Stop, even redirected.
    (cmd /c 'cargo tauri --version 2>nul') -match '^tauri-cli 2\.'
} {
    # A few minutes: it is compiled.
    cargo install tauri-cli --version '^2' --locked
    if ($LASTEXITCODE -ne 0) { throw "cargo install tauri-cli failed ($LASTEXITCODE)" }
}

# 3. WebView2 ---------------------------------------------------------------
Step 'WebView2 runtime' {
    $k = 'HKLM:\SOFTWARE\WOW6432Node\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}'
    (Test-Path $k) -and ((Get-ItemProperty $k).pv -notin @($null, '', '0.0.0.0'))
} {
    winget install --id Microsoft.EdgeWebView2Runtime -e --accept-package-agreements --accept-source-agreements --disable-interactivity
}

# 4. OpenSSH server ---------------------------------------------------------
Step 'OpenSSH server installed' {
    (Get-WindowsCapability -Online -Name 'OpenSSH.Server*').State -eq 'Installed'
} {
    Get-WindowsCapability -Online -Name 'OpenSSH.Server*' | Add-WindowsCapability -Online | Out-Null
}
Step 'sshd starts at boot and is running' {
    $s = Get-Service sshd -ErrorAction SilentlyContinue
    $s -and $s.StartType -eq 'Automatic' -and $s.Status -eq 'Running'
} {
    Set-Service sshd -StartupType Automatic
    Start-Service sshd
}
Step 'firewall allows SSH (TCP 22)' {
    $r = Get-NetFirewallRule -Name 'OpenSSH-Server-In-TCP' -ErrorAction SilentlyContinue
    $r -and $r.Enabled -eq 'True'
} {
    if (Get-NetFirewallRule -Name 'OpenSSH-Server-In-TCP' -ErrorAction SilentlyContinue) {
        Enable-NetFirewallRule -Name 'OpenSSH-Server-In-TCP'
    } else {
        New-NetFirewallRule -Name 'OpenSSH-Server-In-TCP' -DisplayName 'OpenSSH Server (sshd)' `
            -Direction Inbound -Protocol TCP -LocalPort 22 -Action Allow | Out-Null
    }
}
$adminKeys = Join-Path $env:ProgramData 'ssh\administrators_authorized_keys'
if ($AuthorizedKeys.Count -gt 0) {
    Step 'administrator SSH keys' {
        if (-not (Test-Path $adminKeys)) { return $false }
        $have = @(Get-Content $adminKeys | Where-Object { $_.Trim() })
        @($AuthorizedKeys | Where-Object { $_ -notin $have }).Count -eq 0
    } {
        $have = @()
        if (Test-Path $adminKeys) { $have = @(Get-Content $adminKeys | Where-Object { $_.Trim() }) }
        $all = @($have) + @($AuthorizedKeys | Where-Object { $_ -notin $have })
        Set-Content -Path $adminKeys -Value $all -Encoding ascii
    }
}
Step 'administrator key file readable only by Administrators and SYSTEM' {
    if (-not (Test-Path $adminKeys)) { return $true }
    $acl = Get-Acl $adminKeys
    $who = @($acl.Access | ForEach-Object { $_.IdentityReference.Value })
    $acl.AreAccessRulesProtected -and
        @($who | Where-Object { $_ -notin @('BUILTIN\Administrators', 'NT AUTHORITY\SYSTEM') }).Count -eq 0
} {
    icacls.exe $adminKeys /inheritance:r /grant 'Administrators:F' /grant 'SYSTEM:F' | Out-Null
}

# 5. Firewall for echosync --------------------------------------------------
# Inbound UDP for the binary (QUIC on 47000 by default, mDNS on 5353, the
# random port a sender's code listens on). Program rules: nothing else opens.
# The CLI and the desktop app (M5: apps/desktop, binary echosync-desktop;
# add its name here if it ends up different), in both checkouts.
$programs = @((Join-Path $HOME 'echosync.exe'))                    # copied builds
foreach ($checkout in @('echosync', 'echosync-sync')) {
    foreach ($buildProfile in @('release', 'debug')) {
        foreach ($exe in @('echosync.exe', 'echosync-desktop.exe')) {
            $programs += Join-Path $WorkRoot "$checkout\target\$buildProfile\$exe"
        }
    }
}
foreach ($p in $programs) {
    $name = 'echosync-' + ([BitConverter]::ToString(
        [Security.Cryptography.MD5]::Create().ComputeHash([Text.Encoding]::UTF8.GetBytes($p.ToLower()))
    ).Replace('-', '').Substring(0, 8))
    Step "firewall allows UDP in for $p" {
        $existing = Get-NetFirewallApplicationFilter -Program $p -ErrorAction SilentlyContinue |
            Get-NetFirewallRule -ErrorAction SilentlyContinue |
            Where-Object { $_.Direction -eq 'Inbound' -and $_.Action -eq 'Allow' -and $_.Enabled -eq 'True' }
        @($existing | Where-Object {
            ($_ | Get-NetFirewallPortFilter).Protocol -in @('UDP', 'Any')
        }).Count -gt 0
    } {
        New-NetFirewallRule -Name $name -DisplayName "echosync ($p)" -Direction Inbound `
            -Program $p -Protocol UDP -Action Allow -Profile Any | Out-Null
    }
}

# 6. Power ------------------------------------------------------------------
Step 'never sleep on AC' {
    $q = powercfg /query SCHEME_CURRENT SUB_SLEEP STANDBYIDLE | Select-String 'Current AC Power Setting Index: (0x[0-9a-f]+)'
    [Convert]::ToInt32($q.Matches[0].Groups[1].Value, 16) -eq 0
} {
    powercfg /change standby-timeout-ac 0
}

# 7. Work folders -----------------------------------------------------------
foreach ($d in @($WorkRoot, (Join-Path $WorkRoot 'infra'))) {
    Step "folder $d" { Test-Path $d } { New-Item -ItemType Directory -Path $d | Out-Null }
}
$sync = Join-Path $WorkRoot 'echosync-sync'
Step "git repository $sync (receives bundles from tools/vm-windows.sh)" {
    Test-Path (Join-Path $sync '.git')
} {
    git init -q $sync
}
$clone = Join-Path $WorkRoot 'echosync'
Step "clone of $RepoUrl in $clone" {
    Test-Path (Join-Path $clone '.git')
} {
    git clone -q -b $Branch $RepoUrl $clone
    if ($LASTEXITCODE -ne 0) { throw "git clone failed ($LASTEXITCODE)" }
}

# Information only ----------------------------------------------------------
$lic = (cscript //nologo "$env:SystemRoot\System32\slmgr.vbs" /xpr) -join ' '
Write-Host "info    license: $($lic.Trim())"

if ($Check) {
    if ($drift -gt 0) { Write-Host "$drift step(s) differ."; exit 2 }
    Write-Host 'In the described state.'
}
