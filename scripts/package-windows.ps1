# Package Windows release binaries into a portable archive.
# For MSI/MSIX installers, install WiX Toolset v4+ or Windows SDK MakeAppx + SignTool
# and supply a code-signing certificate.
$ErrorActionPreference = "Stop"

$cargo = "$env:USERPROFILE\.cargo\bin\cargo.exe"
$root = Split-Path -Parent $PSScriptRoot
$dist = Join-Path $root "dist"
$stage = Join-Path $dist "lanxfer-windows-x64"

Write-Output "Building release binaries..."
& $cargo build --release -p lan-transfer-app -p transfer-cli
if ($LASTEXITCODE -ne 0) { throw "Release build failed" }

if (Test-Path $stage) { Remove-Item -Recurse -Force $stage }
New-Item -ItemType Directory -Force -Path $stage | Out-Null

Copy-Item (Join-Path $root "target\release\lan-transfer-app.exe") $stage
Copy-Item (Join-Path $root "target\release\transfer-cli.exe") $stage
Copy-Item (Join-Path $root "README.md") $stage

$zip = Join-Path $dist "lanxfer-windows-x64.zip"
if (Test-Path $zip) { Remove-Item -Force $zip }
Compress-Archive -Path "$stage\*" -DestinationPath $zip -Force
Write-Output "Packaged: $zip ($([math]::Round((Get-Item $zip).Length / 1MB, 1)) MB)"

# Optional MSI build if WiX Toolset v4+ (`wix`) is installed
if (Get-Command wix -ErrorAction SilentlyContinue) {
    $msi = Join-Path $dist "LanXfer-0.1.0-x64.msi"
    Write-Output "Building MSI installer via WiX..."
    wix build (Join-Path $PSScriptRoot "lanxfer.wxs") -arch x64 -o $msi
    if ($LASTEXITCODE -eq 0) {
        Write-Output "Packaged MSI: $msi ($([math]::Round((Get-Item $msi).Length / 1MB, 1)) MB)"
    } else {
        Write-Warning "WiX MSI build failed with exit code $LASTEXITCODE"
    }
} else {
    Write-Output "WiX Toolset v4+ not found; skipped .msi build (definition ready at scripts\lanxfer.wxs)."
}
