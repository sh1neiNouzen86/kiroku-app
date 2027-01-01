<#
.SYNOPSIS
    Collects signed Windows build outputs into release\ for publishing.
#>
$ErrorActionPreference = 'Stop'
$root = (Resolve-Path "$PSScriptRoot\..").Path
$dist = "$root\dist"
$out = "$root\release"

if (Test-Path $out) { Remove-Item $out -Recurse -Force }
New-Item -ItemType Directory -Path $out | Out-Null

Copy-Item "$dist\kiroku-app.exe", "$dist\*.msi", "$dist\*.zip" $out
$cer = "$root\packaging\codesign.cer"
if (Test-Path $cer) {
    Copy-Item $cer "$out\kiroku-app-codesign.cer"
}
Write-Host "[COLLECTED] Windows release assets in $out"
