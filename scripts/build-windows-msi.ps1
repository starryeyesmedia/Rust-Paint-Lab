<#
.SYNOPSIS
  Build an unsigned per-user Windows x64 MSI testing candidate for BitchPixel.
.DESCRIPTION
  Packages an already-staged target/windows-canvas-package directory into
  target/windows-msi-package/bitchpixel-windows-x64-alpha.msi using WiX Toolset
  (v3 candle.exe/light.exe or v4 wix.exe), verifies the portable stage with
  scripts/bp_package_verify.py, and emits SHA256SUMS.txt + MSI-BUILD.txt.
#>
param(
    [string]$StageDir = "target/windows-canvas-package",
    [string]$OutDir = "target/windows-msi-package",
    [string]$CommitSha = $env:GITHUB_SHA
)

$ErrorActionPreference = 'Stop'

if (!(Test-Path "$StageDir/canvas-demo.exe" -PathType Leaf)) {
    throw "Staged executable missing at $StageDir/canvas-demo.exe. Build portable Windows package first."
}

if ($CommitSha) {
    python scripts/bp_package_verify.py $StageDir --platform windows --expected-commit $CommitSha
    if ($LASTEXITCODE -ne 0) { throw "Portable package verification failed" }
}

New-Item -ItemType Directory -Force $OutDir | Out-Null
$msiOut = Join-Path $OutDir "bitchpixel-windows-x64-alpha.msi"

$candle = Get-Command candle.exe -ErrorAction SilentlyContinue
$light = Get-Command light.exe -ErrorAction SilentlyContinue
if (!$candle -and $env:WIX -and (Test-Path "${env:WIX}bin\candle.exe")) {
    $candle = Get-Command "${env:WIX}bin\candle.exe"
    $light = Get-Command "${env:WIX}bin\light.exe"
}

if ($candle -and $light) {
    & $candle.Source -arch x64 "-dStageDir=$StageDir" -o "$OutDir/bitchpixel.wixobj" installer/bitchpixel.wxs
    if ($LASTEXITCODE -ne 0) { throw "WiX candle.exe failed" }
    & $light.Source -sice:ICE61 -o $msiOut "$OutDir/bitchpixel.wixobj"
    if ($LASTEXITCODE -ne 0) { throw "WiX light.exe failed" }
    Remove-Item "$OutDir/bitchpixel.wixobj","$OutDir/bitchpixel-windows-x64-alpha.wixpdb" -ErrorAction SilentlyContinue
} elseif (Get-Command wix.exe -ErrorAction SilentlyContinue) {
    wix build -arch x64 -d "StageDir=$StageDir" -o $msiOut installer/bitchpixel.wxs
    if ($LASTEXITCODE -ne 0) { throw "WiX v4 build failed" }
} else {
    throw "WiX Toolset (candle.exe/light.exe or wix.exe) not found on PATH."
}

$hash = (Get-FileHash $msiOut -Algorithm SHA256).Hash.ToLowerInvariant()
"$hash  bitchpixel-windows-x64-alpha.msi" | Set-Content "$OutDir/SHA256SUMS.txt" -Encoding ascii
@(
    "Commit: $CommitSha"
    "Installer: bitchpixel-windows-x64-alpha.msi"
    "SHA256: $hash"
    "Scope: Per-user x64 unsigned alpha testing candidate"
) | Set-Content "$OutDir/MSI-BUILD.txt" -Encoding utf8
Get-Content "$OutDir/MSI-BUILD.txt"
