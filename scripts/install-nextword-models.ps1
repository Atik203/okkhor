# Install the optional 1B next-word models into the daemon data home.
#
# The portable zip stays small; the two int8 containers (about 323 MB each) are
# published as separate release assets. The daemon reads
# `<data home>\data\models\onet-bn-i8.oknm` and `onet-en-i8.oknm` on the next
# start and falls back to the bigram prior when either file is missing.
#
# Usage:
#   .\install-nextword-models.ps1 -SourceDir .\downloads
#   .\install-nextword-models.ps1 -SourceDir .\downloads -WhatIf
#
# The script verifies the OKNM magic, a minimum size and, when a
# SHA256SUMS.txt is present, the published SHA-256 before copying anything.

[CmdletBinding(SupportsShouldProcess = $true)]
param(
  [string]$SourceDir = $PSScriptRoot,
  [string]$DataHome = "",
  [switch]$Force
)

$ErrorActionPreference = 'Stop'

$models = @(
  @{ Name = 'onet-bn-i8.oknm'; Aliases = @('onet-bn-i8.oknm', 'nextword-student-bn-i8.oknm') },
  @{ Name = 'onet-en-i8.oknm'; Aliases = @('onet-en-i8.oknm', 'nextword-student-en-i8.oknm') }
)
$MinimumBytes = 50MB

if (-not $DataHome) {
  $DataHome = if ($env:OKKHOR_DATA_HOME) { $env:OKKHOR_DATA_HOME }
              elseif ($env:LOCALAPPDATA) { Join-Path $env:LOCALAPPDATA 'Okkhor' }
              else { throw 'No data home: set OKKHOR_DATA_HOME or run on Windows with LOCALAPPDATA.' }
}
$modelDir = Join-Path $DataHome 'data\models'

$source = (Resolve-Path -LiteralPath $SourceDir).Path
$published = @{}
$sums = Join-Path $source 'SHA256SUMS.txt'
if (Test-Path -LiteralPath $sums) {
  foreach ($line in Get-Content -LiteralPath $sums) {
    if ($line -match '^([0-9A-Fa-f]{64})\s+\*?(.+)$') {
      $published[$matches[2].Trim()] = $matches[1].ToUpperInvariant()
    }
  }
}

$resolved = @()
foreach ($model in $models) {
  $path = $null
  foreach ($candidate in $model.Aliases) {
    $try = Join-Path $source $candidate
    if (Test-Path -LiteralPath $try) { $path = $try; break }
  }
  if (-not $path) {
    throw "Missing $($model.Name) under $source. Download the model assets next to this script."
  }
  $file = Get-Item -LiteralPath $path
  if ($file.Length -lt $MinimumBytes) {
    throw "$($file.Name) is only $([math]::Round($file.Length / 1MB)) MB; expected the int8 container."
  }
  $magic = [System.IO.File]::ReadAllBytes($file.FullName)[0..3]
  if ([System.Text.Encoding]::ASCII.GetString($magic) -ne 'OKNM') {
    throw "$($file.Name) is not an OKNM container."
  }
  $hash = (Get-FileHash -LiteralPath $file.FullName -Algorithm SHA256).Hash
  $expected = $published[$model.Name]
  if ($expected -and $expected -ne $hash) {
    throw "$($file.Name) SHA-256 does not match SHA256SUMS.txt."
  }
  $resolved += [pscustomobject]@{ File = $file; Target = (Join-Path $modelDir $model.Name); Hash = $hash }
}

if (-not (Test-Path -LiteralPath $modelDir)) {
  if ($PSCmdlet.ShouldProcess($modelDir, 'create model directory')) {
    New-Item -ItemType Directory -Force -Path $modelDir | Out-Null
  }
}

foreach ($row in $resolved) {
  if ((Test-Path -LiteralPath $row.Target) -and -not $Force) {
    $existing = (Get-FileHash -LiteralPath $row.Target -Algorithm SHA256).Hash
    if ($existing -eq $row.Hash) {
      Write-Host "$($row.File.Name): already installed" -ForegroundColor DarkGray
      continue
    }
    throw "$($row.Target) exists with a different hash; pass -Force to replace it."
  }
  if ($PSCmdlet.ShouldProcess($row.Target, "copy $($row.File.Name)")) {
    Copy-Item -LiteralPath $row.File.FullName -Destination $row.Target -Force
    Write-Host "$($row.File.Name) -> $($row.Target)" -ForegroundColor Green
    Write-Host "  sha256 $($row.Hash)"
  }
}

Write-Host ''
Write-Host 'Restart Okkhor (tray -> Exit, then start it again) to load the models.'
Write-Host 'Remove the two files to fall back to the bigram prior.'
