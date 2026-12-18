<#
.SYNOPSIS
  First step on a fresh Windows VM, run once at its console in an elevated
  PowerShell: makes it reachable over SSH with a key, so everything else
  (setup.ps1) can run from the dev machine with tools/vm-windows.sh.

.EXAMPLE
  # On the dev machine: print the key to paste.
  #   cat ~/.ssh/id_ed25519.pub
  # On the VM (PowerShell as administrator):
  Set-ExecutionPolicy -Scope Process Bypass
  .\bootstrap.ps1 -PublicKey 'ssh-ed25519 AAAA... name'
#>
param([Parameter(Mandatory)] [string]$PublicKey)
$ErrorActionPreference = 'Stop'

if ((Get-WindowsCapability -Online -Name 'OpenSSH.Server*').State -ne 'Installed') {
    Get-WindowsCapability -Online -Name 'OpenSSH.Server*' | Add-WindowsCapability -Online | Out-Null
}
Set-Service sshd -StartupType Automatic
Start-Service sshd
if (-not (Get-NetFirewallRule -Name 'OpenSSH-Server-In-TCP' -ErrorAction SilentlyContinue)) {
    New-NetFirewallRule -Name 'OpenSSH-Server-In-TCP' -DisplayName 'OpenSSH Server (sshd)' `
        -Direction Inbound -Protocol TCP -LocalPort 22 -Action Allow | Out-Null
}
Enable-NetFirewallRule -Name 'OpenSSH-Server-In-TCP'

# Administrators log in with this file, not ~/.ssh/authorized_keys.
$keys = Join-Path $env:ProgramData 'ssh\administrators_authorized_keys'
$have = @()
if (Test-Path $keys) { $have = @(Get-Content $keys | Where-Object { $_.Trim() }) }
if ($PublicKey -notin $have) { Set-Content -Path $keys -Value (@($have) + $PublicKey) -Encoding ascii }
icacls.exe $keys /inheritance:r /grant 'Administrators:F' /grant 'SYSTEM:F' | Out-Null

$ip = (Get-NetIPAddress -AddressFamily IPv4 | Where-Object { $_.IPAddress -notlike '127.*' -and $_.IPAddress -notlike '169.254.*' }).IPAddress -join ', '
Write-Host "SSH ready: $env:USERNAME@$ip"
