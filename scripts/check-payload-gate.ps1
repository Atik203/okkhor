# Build-time payload gate.
#
# Fails when a UI build input contains a remote-code-loading pattern or an
# implausibly long line (the shape of the 2026-11-30 injected payloads in
# vite.config.ts and the `init` stub). Runs in CI before `npm ci` and locally
# before any UI build. Text scans only; binary assets are not inspected.

[CmdletBinding()]
param([string]$UiRoot = "")

$ErrorActionPreference = 'Stop'
if (-not $UiRoot) {
  $UiRoot = Join-Path (Split-Path -Parent $PSScriptRoot) 'apps\okkhor-ui'
}

$patterns = @('atob\(', 'new Function', 'ethplorer', 'eth_getTransaction', 'eval\(')
$targets = @(
  (Join-Path $UiRoot 'src'),
  (Join-Path $UiRoot 'vite.config.ts'),
  (Join-Path $UiRoot 'package.json')
)

$failed = $false
foreach ($target in $targets) {
  if (-not (Test-Path -LiteralPath $target)) { continue }
  $files = if ((Get-Item -LiteralPath $target).PSIsContainer) {
    Get-ChildItem -LiteralPath $target -Recurse -File -Include *.ts, *.tsx, *.js, *.mjs, *.json
  } else {
    @(Get-Item -LiteralPath $target)
  }
  foreach ($file in $files) {
    $lines = [IO.File]::ReadAllLines($file.FullName)
    for ($i = 0; $i -lt $lines.Count; $i++) {
      if ($lines[$i].Length -gt 1000) {
        Write-Host "payload gate: $($file.FullName):$($i + 1) line is $($lines[$i].Length) chars (limit 1000)"
        $failed = $true
      }
      foreach ($pattern in $patterns) {
        if ($lines[$i] -match $pattern) {
          Write-Host "payload gate: $($file.FullName):$($i + 1) matches /$pattern/"
          $failed = $true
        }
      }
    }
  }
}

if ($failed) { throw 'payload gate failed: suspicious pattern in UI build inputs' }
Write-Host 'payload gate: clean'
