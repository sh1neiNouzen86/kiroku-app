<#
.SYNOPSIS
    Fails unless every EXE and MSI in -Dir is Authenticode signed and timestamped.
    When packaging\codesign.cer is present, also asserts the signer thumbprint matches it.
#>
param([string]$Dir = "$PSScriptRoot\..\dist")

$ErrorActionPreference = 'Stop'
$cerPath = Join-Path $PSScriptRoot '..\packaging\codesign.cer'
$expectedThumb = $null
if (Test-Path $cerPath) {
    $expectedThumb = [System.Security.Cryptography.X509Certificates.X509Certificate2]::new(
        (Resolve-Path $cerPath).Path
    ).Thumbprint
}

$files = @(Get-ChildItem $Dir -File | Where-Object { $_.Extension -in '.exe', '.msi' })
if ($files.Count -eq 0) {
    throw "Nothing to verify in $Dir"
}

foreach ($file in $files) {
    $sig = Get-AuthenticodeSignature -FilePath $file.FullName
    if ($sig.Status -in 'NotSigned', 'HashMismatch', 'NotSupportedFileFormat', 'Incompatible') {
        throw "$($file.Name): signature status $($sig.Status)"
    }
    if ($expectedThumb -and $sig.SignerCertificate.Thumbprint -ne $expectedThumb) {
        throw "$($file.Name): unexpected signer thumbprint $($sig.SignerCertificate.Thumbprint)"
    }
    if (-not $sig.TimeStamperCertificate) {
        throw "$($file.Name): signature is not timestamped"
    }
    Write-Host "[VERIFIED] $($file.Name)"
}
