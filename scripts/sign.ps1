<#
.SYNOPSIS
    Signs Kiroku binaries and installers (EXE, MSI) with Authenticode SHA-256 + RFC 3161 timestamp.
.DESCRIPTION
    Supports:
      1. External PFX cert via -PfxPath / -PfxPassword (or env KIROKU_CERT_PFX / KIROKU_CERT_PASSWORD)
      2. Local self-signed dev cert auto-created in Cert:\CurrentUser\My (non-CI only)
#>
param(
    [string[]]$Targets = @(),
    [string]$Subject = 'CN=sh1neiNouzen86',
    [string]$PfxPath = $env:KIROKU_CERT_PFX,
    [string]$PfxPassword = $env:KIROKU_CERT_PASSWORD,
    [string]$TimestampUrl = 'http://timestamp.digicert.com',
    [switch]$RequireTimestamp = [bool]$env:CI
)

$ErrorActionPreference = 'Stop'
if ($Targets.Count -eq 0) {
    throw 'No targets provided to sign.ps1'
}

$signtool = Get-ChildItem "C:\Program Files (x86)\Windows Kits\10\bin\*\x64\signtool.exe" -ErrorAction SilentlyContinue |
    Sort-Object FullName -Descending | Select-Object -First 1
if (-not $signtool) {
    throw 'Windows SDK signtool.exe not found.'
}

$certThumb = $null
if (-not $PfxPath) {
    if ($env:CI) {
        throw 'KIROKU_CERT_PFX is missing; refusing unsigned CI signing step.'
    }
    $store = New-Object System.Security.Cryptography.X509Certificates.X509Store('My', 'CurrentUser')
    $store.Open('ReadOnly')
    try {
        $existing = $store.Certificates |
            Where-Object {
                $_.Subject -eq $Subject -and
                $_.HasPrivateKey -and
                $_.NotAfter -gt (Get-Date).AddDays(7) -and
                ($_.EnhancedKeyUsageList | Where-Object { $_.ObjectId -eq '1.3.6.1.5.5.7.3.3' })
            } |
            Sort-Object NotAfter -Descending |
            Select-Object -First 1
    } finally {
        $store.Close()
    }
    if (-not $existing) {
        $existing = New-SelfSignedCertificate `
            -Type CodeSigningCert `
            -Subject $Subject `
            -CertStoreLocation 'Cert:\CurrentUser\My' `
            -KeyAlgorithm RSA `
            -KeyLength 3072 `
            -HashAlgorithm SHA256 `
            -NotAfter (Get-Date).AddYears(2)
    }
    $certThumb = $existing.Thumbprint
}

foreach ($target in $Targets) {
    if (-not (Test-Path $target)) {
        throw "Signing target not found: $target"
    }
    $args = @('sign', '/fd', 'SHA256')
    if ($PfxPath) {
        $args += @('/f', $PfxPath)
        if ($PfxPassword) {
            $args += @('/p', $PfxPassword)
        }
    } else {
        $args += @('/sha1', $certThumb)
    }
    $args += @('/tr', $TimestampUrl, '/td', 'SHA256', $target)

    & $signtool.FullName @args
    if ($LASTEXITCODE -ne 0) {
        if ($RequireTimestamp) {
            throw "signtool failed (timestamp required) for $target"
        }
        Write-Warning "Timestamping failed for $target; retrying without timestamp for local dev."
        $noTs = @('sign', '/fd', 'SHA256')
        if ($PfxPath) {
            $noTs += @('/f', $PfxPath)
            if ($PfxPassword) { $noTs += @('/p', $PfxPassword) }
        } else {
            $noTs += @('/sha1', $certThumb)
        }
        $noTs += $target
        & $signtool.FullName @noTs
        if ($LASTEXITCODE -ne 0) {
            throw "signtool failed for $target"
        }
    }
    Write-Host "[SIGNED] $target"
}
