<#
.SYNOPSIS
    Clean reproducible Windows build pipeline for Kiroku (tests, release EXE, WiX v5 MSI, portable ZIP, Authenticode signing).
.EXAMPLE
    .\scripts\build-windows.ps1 -All
    .\scripts\build-windows.ps1 -All -Sign
#>
param(
    [switch]$Test,
    [switch]$Msi,
    [switch]$Portable,
    [switch]$Sign,
    [switch]$All
)

$ErrorActionPreference = 'Stop'
$RepoRoot = (Resolve-Path "$PSScriptRoot\..").Path
$Meta = cargo metadata --no-deps --format-version 1 --manifest-path "$RepoRoot\Cargo.toml" | ConvertFrom-Json
$Pkg = $Meta.packages | Where-Object { $_.name -eq 'kiroku-app' } | Select-Object -First 1
$Version = $Pkg.version
if (-not $Version) { throw 'Could not read kiroku-app version from Cargo.toml' }
$NumericVersion = ($Version -split '[-+]')[0]

$DistDir = Join-Path $RepoRoot 'dist'
$TargetRelease = Join-Path $RepoRoot 'target\release'

if ($All) {
    $Test = $true
    $Msi = $true
    $Portable = $true
}

Push-Location $RepoRoot
try {
    if ($Test) {
        Write-Host "`n=== [1] Running workspace tests ===" -ForegroundColor Cyan
        cargo test --workspace --locked
        if ($LASTEXITCODE -ne 0) { throw 'cargo test failed' }
    }

    Write-Host "`n=== [2] Building release binary (kiroku-app.exe) ===" -ForegroundColor Cyan
    cargo build --release -p kiroku-app --locked
    if ($LASTEXITCODE -ne 0) { throw 'cargo build --release failed' }

    if (Test-Path $DistDir) { Remove-Item $DistDir -Recurse -Force }
    New-Item -ItemType Directory -Path $DistDir -Force | Out-Null
    Copy-Item "$TargetRelease\kiroku-app.exe" "$DistDir\kiroku-app.exe" -Force

    if ($Sign) {
        Write-Host "`n=== [2b] Signing kiroku-app.exe before packaging ===" -ForegroundColor Cyan
        & "$PSScriptRoot\sign.ps1" -Targets @("$DistDir\kiroku-app.exe")
    }

    if ($Msi) {
        Write-Host "`n=== [3] Building WiX v5 MSI installer ===" -ForegroundColor Cyan
        $msiOut = Join-Path $DistDir "kiroku-app-$Version-x64.msi"
        wix build "$RepoRoot\packaging\msi\kiroku-app.wxs" `
            -d ProductVersion="$NumericVersion" `
            -d BinDir="$DistDir" `
            -d AssetsDir="$RepoRoot\packaging\assets" `
            -d RepoRoot="$RepoRoot" `
            -o $msiOut
        if ($LASTEXITCODE -ne 0) { throw 'wix build failed' }
        if ($Sign) {
            & "$PSScriptRoot\sign.ps1" -Targets @($msiOut)
        }
    }

    if ($Portable) {
        Write-Host "`n=== [4] Building portable ZIP ===" -ForegroundColor Cyan
        $zipOut = Join-Path $DistDir "kiroku-app-$Version-x64-portable.zip"
        $stage = Join-Path $DistDir 'portable-stage'
        New-Item -ItemType Directory -Path $stage -Force | Out-Null
        Copy-Item "$DistDir\kiroku-app.exe" "$stage\kiroku-app.exe" -Force
        Copy-Item "$RepoRoot\LICENSE" "$stage\LICENSE" -Force
        Compress-Archive -Path "$stage\*" -DestinationPath $zipOut -Force
        Remove-Item $stage -Recurse -Force
    }
} finally {
    Pop-Location
}
