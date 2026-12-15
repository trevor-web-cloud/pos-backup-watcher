param([string]$PackageDir = '')
$ErrorActionPreference = 'Stop'
if (-not $PackageDir) { $PackageDir = Split-Path -Parent $MyInvocation.MyCommand.Definition }
$Manifest = Join-Path $PackageDir 'SHA256SUMS.txt'
$StrictUtf8 = New-Object System.Text.UTF8Encoding($false, $true)
$Seen = @{}
foreach ($Line in [IO.File]::ReadAllLines($Manifest, $StrictUtf8)) {
    if (-not $Line.Trim()) { continue }
    if ($Line -notmatch '\A([0-9a-fA-F]{64})  ([^/\\:*?"<>|]+)\z') { throw 'Unexpected manifest entry.' }
    $Expected = $Matches[1]
    $Name = $Matches[2]
    if ($Name -eq '.' -or $Name -eq '..' -or $Seen.ContainsKey($Name)) { throw 'Invalid or duplicate manifest name.' }
    $Seen[$Name] = $true
    $File = [IO.File]::OpenRead((Join-Path $PackageDir $Name))
    $SHA = [Security.Cryptography.SHA256]::Create()
    try { $Actual = [BitConverter]::ToString($SHA.ComputeHash($File)).Replace('-','') }
    finally { $File.Dispose(); $SHA.Dispose() }
    if ($Actual -ne $Expected) { throw ('SHA-256 mismatch: ' + $Name) }
    Write-Output ('OK  ' + $Name)
}
if ($Seen.Count -ne 5 -or -not $Seen.ContainsKey('POS-WinCC-Backup-0.8.2-Win7-x86.exe')) { throw 'Incomplete manifest.' }
Write-Output 'Package verified. No backup or scheduled task was started.'
