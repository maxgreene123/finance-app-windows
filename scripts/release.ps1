# Builds dist\finance_<version>_x64-setup.exe. Needs Rust (MSVC) and VS Build
# Tools (C++, Windows SDK). Run: powershell -ExecutionPolicy Bypass -File scripts\release.ps1
$ErrorActionPreference = 'Stop'
Set-Location (Split-Path $PSScriptRoot -Parent)
$env:Path = "$env:USERPROFILE\.cargo\bin;$env:Path"

# Native commands ignore $ErrorActionPreference.
function Invoke-Checked([string]$Command, [Parameter(ValueFromRemainingArguments)][string[]]$Arguments) {
    & $Command @Arguments
    if ($LASTEXITCODE -ne 0) { throw "$Command $Arguments failed (exit $LASTEXITCODE)" }
}

if (-not (Get-Command cargo-packager -ErrorAction SilentlyContinue)) {
    Invoke-Checked cargo install cargo-packager --locked
}

Remove-Item dist\*-setup.exe -ErrorAction SilentlyContinue
# Unsigned: SmartScreen warns on first run.
Invoke-Checked cargo packager --release --formats nsis

$installer = Get-ChildItem dist\*-setup.exe | Select-Object -First 1
Write-Host "Built $($installer.FullName)"
