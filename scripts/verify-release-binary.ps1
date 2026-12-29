param(
    [Parameter(Mandatory = $true)]
    [string]$BinaryPath
)

$ErrorActionPreference = 'Stop'

if (-not (Test-Path -LiteralPath $BinaryPath)) {
    throw "Binary not found: $BinaryPath"
}

$bytes = [System.IO.File]::ReadAllBytes((Resolve-Path -LiteralPath $BinaryPath))
$sizeMb = [Math]::Round($bytes.Length / 1MB, 2)
Write-Host "Binary: $BinaryPath ($($bytes.Length) bytes / $sizeMb MB)"

function Read-UInt16LE([byte[]]$buf, [int]$offset) {
    return [BitConverter]::ToUInt16($buf, $offset)
}

function Read-UInt32LE([byte[]]$buf, [int]$offset) {
    return [BitConverter]::ToUInt32($buf, $offset)
}

# Parse PE32+ Import Directory
if ($bytes[0] -ne 0x4D -or $bytes[1] -ne 0x5A) {
    throw 'Not a valid PE file (missing MZ signature).'
}

$peOffset = [int](Read-UInt32LE $bytes 0x3C)
if ($bytes[$peOffset] -ne 0x50 -or $bytes[$peOffset + 1] -ne 0x45 -or $bytes[$peOffset + 2] -ne 0 -or $bytes[$peOffset + 3] -ne 0) {
    throw 'Not a valid PE file (missing PE signature).'
}

$numSections = [int](Read-UInt16LE $bytes ($peOffset + 6))
$optHeaderSize = [int](Read-UInt16LE $bytes ($peOffset + 20))
$optMagic = Read-UInt16LE $bytes ($peOffset + 24)
if ($optMagic -ne 0x20B) {
    throw "Expected PE32+ (64-bit) binary, got magic 0x$($optMagic.ToString('X'))."
}

$subsystem = Read-UInt16LE $bytes ($peOffset + 24 + 68)
if ($subsystem -ne 2) {
    throw "Expected IMAGE_SUBSYSTEM_WINDOWS_GUI (2), got $subsystem."
}

$importRva = Read-UInt32LE $bytes ($peOffset + 24 + 112 + 8)
$sectionTableOffset = $peOffset + 24 + $optHeaderSize
$sections = for ($i = 0; $i -lt $numSections; $i++) {
    $off = $sectionTableOffset + 40 * $i
    [PSCustomObject]@{
        VirtualSize = Read-UInt32LE $bytes ($off + 8)
        VirtualAddress = Read-UInt32LE $bytes ($off + 12)
        SizeOfRawData = Read-UInt32LE $bytes ($off + 16)
        PointerToRawData = Read-UInt32LE $bytes ($off + 20)
    }
}

function Convert-RvaToOffset([uint32]$rva) {
    foreach ($sec in $sections) {
        $span = [Math]::Max([uint64]$sec.VirtualSize, [uint64]$sec.SizeOfRawData)
        if ($rva -ge $sec.VirtualAddress -and $rva -lt ($sec.VirtualAddress + $span)) {
            return [int]($sec.PointerToRawData + ($rva - $sec.VirtualAddress))
        }
    }
    throw "Could not map RVA 0x$($rva.ToString('X')) to file offset."
}

$descOffset = Convert-RvaToOffset $importRva
$importedDlls = [System.Collections.Generic.HashSet[string]]::new([System.StringComparer]::OrdinalIgnoreCase)

while ($true) {
    $origFirstThunk = Read-UInt32LE $bytes $descOffset
    $nameRva = Read-UInt32LE $bytes ($descOffset + 12)
    $firstThunk = Read-UInt32LE $bytes ($descOffset + 16)
    if ($origFirstThunk -eq 0 -and $nameRva -eq 0 -and $firstThunk -eq 0) {
        break
    }
    $nameOff = Convert-RvaToOffset $nameRva
    $endOff = $nameOff
    while ($bytes[$endOff] -ne 0) { $endOff++ }
    $dllName = [System.Text.Encoding]::ASCII.GetString($bytes, $nameOff, $endOff - $nameOff)
    [void]$importedDlls.Add($dllName.ToLowerInvariant())
    $descOffset += 20
}

$allowedOsDlls = @(
    'advapi32.dll',
    'api-ms-win-core-synch-l1-2-0.dll',
    'bcrypt.dll',
    'bcryptprimitives.dll',
    'combase.dll',
    'comctl32.dll',
    'dwmapi.dll',
    'gdi32.dll',
    'kernel32.dll',
    'ntdll.dll',
    'ole32.dll',
    'oleaut32.dll',
    'rpcrt4.dll',
    'shell32.dll',
    'shlwapi.dll',
    'user32.dll',
    'uxtheme.dll',
    'ws2_32.dll'
)

$sortedImports = $importedDlls | Sort-Object
Write-Host "Imported DLLs ($($sortedImports.Count)): $($sortedImports -join ', ')"

$unexpected = $sortedImports | Where-Object { $_ -notin $allowedOsDlls }
if ($unexpected) {
    throw "Unexpected non-OS or external DLL imports detected: $($unexpected -join ', ')"
}

# Verify embedded application manifest markers
$ascii = [System.Text.Encoding]::ASCII.GetString($bytes)
if ($ascii -notmatch 'PerMonitorV2') {
    throw 'Embedded manifest is missing PerMonitorV2 DPI awareness.'
}
if ($ascii -notmatch 'Microsoft\.Windows\.Common-Controls') {
    throw 'Embedded manifest is missing Common Controls v6 dependency.'
}

Write-Host 'Verification passed: single-binary static CRT, Windows OS DLLs only, PerMonitorV2 + ComCtl32 v6 manifest embedded.'
