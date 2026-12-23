<#
.SYNOPSIS
  Brings the Windows dev VM to the state EchoSync's development expects.

.DESCRIPTION
  Idempotent: every step checks first and only changes what differs, so it can
  run on a fresh Hyper-V Quick Create VM or again on one that already works.
  Run it at the VM's console, in PowerShell as administrator.

  -Check reports what would change and changes nothing.

  Steps:
    1. Packages and Visual Studio components (configuration.winget).
    2. Rust: stable MSVC toolchain, rustfmt/clippy, the Tauri CLI (M5).
    3. WebView2 runtime present (built into Windows 11; Tauri app, M5).
    4. Work folders: C:\dev, the clone of the repository ($Repo).
    5. Firewall: inbound UDP for the echosync binaries of the checkout and
       of its git worktrees.
    6. Power: never sleep on AC (an asleep VM drops long tests).
#>
param(
    [switch]$Check,
    [string]$WorkRoot = 'C:\dev',
    # The checkout everything is developed in. Cloned when missing, never
    # updated afterwards.
    [string]$Repo = (Join-Path $HOME 'echosync'),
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

# 4. Work folders -----------------------------------------------------------
Step "folder $WorkRoot" { Test-Path $WorkRoot } { New-Item -ItemType Directory -Path $WorkRoot | Out-Null }
Step "clone of $RepoUrl in $Repo" {
    Test-Path (Join-Path $Repo '.git')
} {
    git clone -q -b $Branch $RepoUrl $Repo
    if ($LASTEXITCODE -ne 0) { throw "git clone failed ($LASTEXITCODE)" }
}

# 5. Firewall for echosync --------------------------------------------------
# Inbound UDP for the binary (QUIC on 47000 by default, mDNS on 5353, the
# random port a sender's code listens on). Program rules: nothing else opens.
# The CLI and the desktop app, in the checkout and in each of its git
# worktrees (one per branch worked on at the same time, e.g.
# C:\dev\echosync-v2). Run this again after adding a worktree.
$checkouts = @($Repo)
if (Test-Path (Join-Path $Repo '.git')) {
    $checkouts = @(git -C $Repo worktree list --porcelain |
        Where-Object { $_ -like 'worktree *' } |
        ForEach-Object { $_.Substring(9).Replace('/', '\') })
}
$programs = @()
foreach ($checkout in $checkouts) {
    foreach ($buildProfile in @('release', 'debug')) {
        foreach ($exe in @('echosync.exe', 'echosync-desktop.exe')) {
            $programs += Join-Path $checkout "target\$buildProfile\$exe"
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

# Information only ----------------------------------------------------------
$lic = (cscript //nologo "$env:SystemRoot\System32\slmgr.vbs" /xpr) -join ' '
Write-Host "info    license: $($lic.Trim())"

if ($Check) {
    if ($drift -gt 0) { Write-Host "$drift step(s) differ."; exit 2 }
    Write-Host 'In the described state.'
}
