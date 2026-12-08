param([Parameter(Mandatory = $true)][string]$Path)

$ErrorActionPreference = 'Stop'
try {
    $signature = Get-AuthenticodeSignature -LiteralPath $Path
    $certificate = $signature.SignerCertificate
    if ($signature.Status -ne 'Valid' -or $null -eq $certificate) {
        exit 1
    }
    $publisher = $certificate.GetNameInfo([System.Security.Cryptography.X509Certificates.X509NameType]::SimpleName, $false)
    if ($publisher -cne 'Microsoft Corporation' -or $certificate.Subject -notmatch '(^|,\s*)O=Microsoft Corporation(,|$)') {
        exit 1
    }
    exit 0
} catch {
    exit 1
}
