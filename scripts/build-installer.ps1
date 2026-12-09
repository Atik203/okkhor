# Build the per-user Okkhor installer from a staged portable layout.
#
# Usage:
#   .\scripts\build-installer.ps1 -Version 0.10.0
#
# Expects:
#   dist\Okkhor-<Version>-win64\ (produced by build-beta.ps1)
#   dist\models\onet-bn-i8.oknm and onet-en-i8.oknm
#   Inno Setup 6 (ISCC.exe); per-user winget install is enough.

[CmdletBinding()]
param(
  [Parameter(Mandatory = $true)][string]$Version,
  [string]$StageDir = "",
  [string]$ModelsDir = "",
  [string]$OutputDir = "",
  [string]$Iscc = "",
  [switch]$WithoutModels
)

$ErrorActionPreference = 'Stop'
$repo = Split-Path -Parent $PSScriptRoot
if (-not $StageDir) { $StageDir = Join-Path $repo "dist\Okkhor-$Version-win64" }
if (-not $ModelsDir) { $ModelsDir = Join-Path $repo 'dist\models' }
if (-not $OutputDir) { $OutputDir = Join-Path $repo 'dist' }

foreach ($required in @(
    (Join-Path $StageDir 'Okkhor.exe'),
    (Join-Path $StageDir 'bin\okkhor-engine.exe'),
    (Join-Path $StageDir 'bin\okkhor-worker.exe')
  )) {
  if (-not (Test-Path -LiteralPath $required)) {
    throw "Missing staged file: $required. Run build-beta.ps1 -Version $Version first."
  }
}

if (-not $WithoutModels) { foreach ($model in @('onet-bn-i8.oknm', 'onet-en-i8.oknm')) {
  $path = Join-Path $ModelsDir $model
  if (-not (Test-Path -LiteralPath $path)) { throw "Missing model: $path" }
  $file = Get-Item -LiteralPath $path
  if ($file.Length -lt 50MB) { throw "$model is too small (expected the int8 container)." }
  $magic = [Text.Encoding]::ASCII.GetString([IO.File]::ReadAllBytes($path)[0..3])
  if ($magic -ne 'OKNM') { throw "$model is not an OKNM container." }
} }

if (-not $Iscc) {
  $candidates = @(
    (Join-Path $env:LOCALAPPDATA 'Programs\Inno Setup 6\ISCC.exe'),
    'C:\Program Files (x86)\Inno Setup 6\ISCC.exe',
    'C:\Program Files\Inno Setup 6\ISCC.exe'
  )
  $Iscc = $candidates | Where-Object { Test-Path -LiteralPath $_ } | Select-Object -First 1
}
if (-not $Iscc) {
  throw 'ISCC.exe not found. Install Inno Setup 6 (winget install JRSoftware.InnoSetup).'
}

$iss = Join-Path $PSScriptRoot 'okkhor-installer.iss'
$defineArgs = @()
if ($WithoutModels) { $defineArgs += '/DWithoutModels=1' }
& $Iscc `
  $defineArgs `
  "/DVersion=$Version" `
  "/DStageDir=$StageDir" `
  "/DModelsDir=$ModelsDir" `
  "/DOutputDir=$OutputDir" `
  "/DRepoRoot=$repo" `
  $iss
if ($LASTEXITCODE -ne 0) { throw "ISCC failed (exit $LASTEXITCODE)." }

$setup = Join-Path $OutputDir "Okkhor-$Version-win64-setup.exe"
if (-not (Test-Path -LiteralPath $setup)) { throw "Installer was not produced: $setup" }
$hash = (Get-FileHash -LiteralPath $setup -Algorithm SHA256).Hash
$size = [math]::Round((Get-Item -LiteralPath $setup).Length / 1MB, 1)
Write-Host "Installer: $setup ($size MB)" -ForegroundColor Green
Write-Host "SHA256:    $hash"
