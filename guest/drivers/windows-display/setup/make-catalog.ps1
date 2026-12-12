# Makes the driver's catalog at build time, unsigned, for a release that signs it once on the signing PC
# (guest/windows-tools/payload.sh says where it goes next). The same catalog sign-and-install.ps1 makes on a
# machine for a build that has none: New-FileCatalog, version 2 (SHA-256), over the package folder. For each
# DLL it holds the DLL's Authenticode hash, which an embedded signature added later does not change.
# Usage, on the Windows machine that built the driver: make-catalog.ps1 FOLDER, which holds GuesthouseDisplay.dll and
# GuesthouseDisplay.inf from the build and nothing else; FOLDER\GuesthouseDisplay.cat is written.
param([Parameter(Mandatory)][string]$Folder)
$ErrorActionPreference = 'Stop'
$names = @(Get-ChildItem -LiteralPath $Folder -File | Where-Object Name -ne 'GuesthouseDisplay.cat' | ForEach-Object Name | Sort-Object)
if (($names -join ',') -ne 'GuesthouseDisplay.dll,GuesthouseDisplay.inf') {
    throw "$Folder holds $($names -join ', '): it must hold GuesthouseDisplay.dll and GuesthouseDisplay.inf and nothing else, as the catalog names every file"
}
# The catalog names every file in the folder, so it's made outside and moved in.
$made = Join-Path ([IO.Path]::GetTempPath()) "GuesthouseDisplay-$PID.cat"
Remove-Item -LiteralPath $made -ErrorAction SilentlyContinue
New-FileCatalog -Path $Folder -CatalogFilePath $made -CatalogVersion 2.0 | Out-Null
Move-Item -LiteralPath $made -Destination (Join-Path $Folder 'GuesthouseDisplay.cat') -Force
"made $(Join-Path $Folder 'GuesthouseDisplay.cat'), unsigned"
