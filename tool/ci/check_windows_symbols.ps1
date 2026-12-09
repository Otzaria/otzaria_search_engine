param(
    [Parameter(Mandatory = $true)][string]$Library,
    [Parameter(Mandatory = $true)][string]$Pdb
)

$ErrorActionPreference = 'Stop'
$Library = (Resolve-Path $Library).Path
$Pdb = (Resolve-Path $Pdb).Path
if ((Get-Item $Pdb).Length -eq 0) { throw 'The publisher emitted an empty PDB' }

# LLVM is installed on both Windows runner images. Use its format-aware reader
# rather than accepting an arbitrary nonempty file with a .pdb extension.
$command = Get-Command llvm-pdbutil.exe -ErrorAction SilentlyContinue
$pdbutil = if ($command) { $command.Source } else {
    Join-Path $env:ProgramFiles 'LLVM/bin/llvm-pdbutil.exe'
}
if (-not (Test-Path $pdbutil)) { throw 'llvm-pdbutil is required for the symbols check' }

$summary = (& $pdbutil dump -summary $Pdb) -join "`n"
if ($LASTEXITCODE -ne 0) { throw 'Cannot read the PDB' }
$guidMatch = [regex]::Match($summary, '(?im)^\s*GUID:\s*({[0-9a-f-]+})')
$ageMatch = [regex]::Match($summary, '(?im)^\s*Age:\s*(\d+)')
if (-not $guidMatch.Success -or -not $ageMatch.Success) {
    throw 'PDB identity is missing'
}
$pdbGuid = [guid]$guidMatch.Groups[1].Value
$pdbAge = [int]$ageMatch.Groups[1].Value

# PEReader works for both x64 and arm64 native DLLs and validates the actual
# debug directory, rather than searching the DLL for an incidental byte string.
Add-Type -AssemblyName System.Reflection.Metadata
$stream = [System.IO.File]::OpenRead($Library)
$reader = [System.Reflection.PortableExecutable.PEReader]::new($stream)
try {
    $entries = @($reader.ReadDebugDirectory() | Where-Object {
        $_.Type -eq [System.Reflection.PortableExecutable.DebugDirectoryEntryType]::CodeView
    })
    if ($entries.Count -ne 1) { throw 'Expected one DLL CodeView record' }
    $codeView = $reader.ReadCodeViewDebugDirectoryData($entries[0])
    if ($codeView.Guid -ne $pdbGuid -or $codeView.Age -ne $pdbAge) {
        throw "DLL and PDB do not match: $($codeView.Guid)/$($codeView.Age) vs $pdbGuid/$pdbAge"
    }
} finally {
    $reader.Dispose()
    $stream.Dispose()
}

# Find a module with real engine source. Inspect only that module's lines and
# symbols, avoiding a very large all-dependencies dump in CI.
$files = & $pdbutil dump -files $Pdb
if ($LASTEXITCODE -ne 0) { throw 'Cannot read the PDB source files' }
$module = $null
$engineModule = $null
foreach ($line in $files) {
    if ($line -match '^\s*Mod\s+(\d+)\b') { $module = [int]$Matches[1] }
    if ($line -match 'search_engine\.rs' -and $null -ne $module) {
        $engineModule = $module
        break
    }
}
if ($null -eq $engineModule) { throw 'No search_engine.rs source information in PDB' }

$lines = (& $pdbutil dump "-modi=$engineModule" -l $Pdb) -join "`n"
if ($LASTEXITCODE -ne 0) { throw 'Cannot read PDB line tables' }
$sourceLines = 'search_engine\.rs[^\r\n]*\r?\n\s*[0-9a-f]+:[0-9a-f]+-[0-9a-f]+,\s+line(?:/column)?/addr entries = [1-9]\d*'
if ($lines -notmatch $sourceLines) { throw 'Engine source has no address-to-line mappings' }
$symbols = (& $pdbutil dump "-modi=$engineModule" -symbols $Pdb) -join "`n"
if ($LASTEXITCODE -ne 0) { throw 'Cannot read PDB function symbols' }
if ($symbols -notmatch 'S_[GL]PROC32') { throw 'No engine function symbols in PDB' }

Write-Host "Verified DLL/PDB GUID $pdbGuid, age $pdbAge, engine functions and source lines."
Write-Host "DLL bytes: $((Get-Item $Library).Length); PDB bytes: $((Get-Item $Pdb).Length)"
