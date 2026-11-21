# Builds the Windows installer into dist\ (finance_<version>_x64-setup.exe).
# Needs Rust (MSVC toolchain) and Visual Studio Build Tools with the C++
# workload and a Windows SDK. Run from any folder:
#   powershell -ExecutionPolicy Bypass -File scripts\release.ps1
$ErrorActionPreference = 'Stop'
Set-Location (Split-Path $PSScriptRoot -Parent)
$env:Path = "$env:USERPROFILE\.cargo\bin;$env:Path"

# Native commands don't trip $ErrorActionPreference; stop on a nonzero exit.
function Invoke-Checked([string]$Command, [Parameter(ValueFromRemainingArguments)][string[]]$Arguments) {
    & $Command @Arguments
    if ($LASTEXITCODE -ne 0) { throw "$Command $Arguments failed (exit $LASTEXITCODE)" }
}

if (-not (Get-Command cargo-packager -ErrorAction SilentlyContinue)) {
    Invoke-Checked cargo install cargo-packager --locked
}

Remove-Item dist\*-setup.exe -ErrorAction SilentlyContinue
# Not code signed: SmartScreen warns on first run (More info -> Run anyway).
Invoke-Checked cargo packager --release --formats nsis

$installer = Get-ChildItem dist\*-setup.exe | Select-Object -First 1
Write-Host "Built $($installer.FullName)"
