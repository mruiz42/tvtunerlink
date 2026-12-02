# Build tvtunerlink.exe in release mode against a prebuilt LGPL FFmpeg and package it with
# the DLLs it needs: dist/tvtunerlink-<ver>-windows-x86_64.zip
#
# Every DLL of the FFmpeg build is copied (no hard-coded versioned names, which break on
# an FFmpeg bump), then the exe's imports are checked: each FFmpeg DLL it names must be
# in the package.
#
# Usage: ci/package.ps1 -FfmpegDir <extracted FFmpeg dir with bin/, include/, lib/> [-Out dist]
param(
    [Parameter(Mandatory = $true)][string]$FfmpegDir,
    [string]$Out = "dist"
)
$ErrorActionPreference = "Stop"

$root = (Resolve-Path "$PSScriptRoot/..").Path
Set-Location $root
$ff = (Resolve-Path $FfmpegDir).Path
New-Item -ItemType Directory -Force $Out | Out-Null
$out = (Resolve-Path $Out).Path

$version = (Select-String -Path Cargo.toml -Pattern '^version = "(.*)"' | Select-Object -First 1).Matches[0].Groups[1].Value
$env:FFMPEG_DIR = $ff
$env:CARGO_TARGET_DIR = "$root\target\dist"
# Keep local paths (user profile, checkout location) out of the binary.
$env:RUSTFLAGS = "--remap-path-prefix=$root=tvtunerlink --remap-path-prefix=$($env:USERPROFILE)=~"

cargo build --release --locked -p tvtunerlink
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

$name = "tvtunerlink-$version-windows-x86_64"
$dir = Join-Path $out $name
Remove-Item -Recurse -Force $dir -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force $dir | Out-Null
$exe = Join-Path $dir "tvtunerlink.exe"
Copy-Item "$($env:CARGO_TARGET_DIR)\release\tvtunerlink.exe" $dir
Copy-Item (Join-Path $ff "bin\*.dll") $dir
Copy-Item LICENSE, README.md, NOTICE.md, CHANGELOG.md $dir
Copy-Item (Join-Path $ff "LICENSE.txt") (Join-Path $dir "FFMPEG-LICENSE.txt")

# Linkage: list the exe's imported DLLs (dumpbin if the VS tools are on PATH, else LLVM's
# objdump, which CI already has for bindgen) and check every FFmpeg one is packaged.
$dumpbin = Get-Command dumpbin -ErrorAction SilentlyContinue
if ($dumpbin) {
    $imports = & dumpbin /dependents $exe | Select-String -Pattern '^\s+(\S+\.dll)\s*$' | ForEach-Object { $_.Matches[0].Groups[1].Value }
} else {
    $objdump = Get-Command llvm-objdump -ErrorAction SilentlyContinue
    if (-not $objdump) { $objdump = Get-Item "C:\Program Files\LLVM\bin\llvm-objdump.exe" -ErrorAction SilentlyContinue }
    if (-not $objdump) { throw "neither dumpbin nor llvm-objdump found: can't check the exe's DLLs" }
    $imports = & $objdump.Source -p $exe | Select-String -Pattern 'DLL Name:\s*(\S+)' | ForEach-Object { $_.Matches[0].Groups[1].Value }
}
$ffImports = @($imports | Where-Object { $_ -match '^(av|sw)' })
if ($ffImports.Count -eq 0) { throw "the exe imports no FFmpeg DLL?" }
foreach ($dll in $ffImports) {
    if (-not (Test-Path (Join-Path $dir $dll))) { throw "the exe needs $dll, which isn't packaged" }
}
Write-Output "FFmpeg DLLs imported and packaged: $($ffImports -join ', ')"

$zip = Join-Path $out "$name.zip"
Compress-Archive -Force -Path $dir -DestinationPath $zip
$hash = (Get-FileHash $zip -Algorithm SHA256).Hash.ToLower()
"$hash  $name.zip" | Out-File -Encoding ascii "$zip.sha256"
Write-Output $zip
