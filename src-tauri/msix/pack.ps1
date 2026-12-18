# Builds the Microsoft Store package (MSIX) from the app that `cargo tauri build` made.
#
#   cd src-tauri; cargo tauri build; ./msix/pack.ps1
#
# The package is not signed: the Store signs it after upload. To try it first, turn on Developer
# Mode and register the layout folder:
#   Add-AppxPackage -Register target\release\msix\layout\AppxManifest.xml
#
# The identity must match the app reserved in Partner Center (Product management > Product
# identity); set it with these environment variables (repository variables in CI). The defaults
# make a package for testing only.
param(
  [string]$IdentityName = $(if ($env:MSIX_IDENTITY_NAME) { $env:MSIX_IDENTITY_NAME } else { 'K3IT.qsorder' }),
  [string]$Publisher = $(if ($env:MSIX_PUBLISHER) { $env:MSIX_PUBLISHER } else { 'CN=K3IT' }),
  [string]$PublisherDisplayName = $(if ($env:MSIX_PUBLISHER_DISPLAY_NAME) { $env:MSIX_PUBLISHER_DISPLAY_NAME } else { 'K3IT' }),
  [string]$DisplayName = $(if ($env:MSIX_DISPLAY_NAME) { $env:MSIX_DISPLAY_NAME } else { 'qsorder' })
)
$ErrorActionPreference = 'Stop'
$app = Split-Path $PSScriptRoot  # src-tauri
$out = Join-Path $app 'target\release\msix'
$layout = Join-Path $out 'layout'

# The Store wants four numbers with the last one 0: 4.2.231 becomes 4.2.231.0.
$version = (Select-String -Path (Join-Path $app 'Cargo.toml') -Pattern '^version = "(\d+)\.(\d+)\.(\d+)' |
  Select-Object -First 1).Matches[0].Groups
$version = "$($version[1]).$($version[2]).$($version[3]).0"

$exe = Join-Path $app 'target\release\qsorder.exe'
if (-not (Test-Path $exe)) { throw "$exe not found: run cargo tauri build first" }

if (Test-Path $out) { Remove-Item -Recurse -Force $out }
New-Item -ItemType Directory -Force $layout | Out-Null
Copy-Item $exe $layout
# Logos in every size Windows asks for (assets/render-icons.sh makes them); resources.pri,
# made below, lets it pick the right one for the screen.
Copy-Item -Recurse (Join-Path $PSScriptRoot 'Assets') $layout

$escape = { param($s) [Security.SecurityElement]::Escape($s) }
$manifest = (Get-Content -Raw (Join-Path $PSScriptRoot 'AppxManifest.xml')).
  Replace('{{IDENTITY_NAME}}', (& $escape $IdentityName)).
  Replace('{{PUBLISHER}}', (& $escape $Publisher)).
  Replace('{{PUBLISHER_DISPLAY_NAME}}', (& $escape $PublisherDisplayName)).
  Replace('{{DISPLAY_NAME}}', (& $escape $DisplayName)).
  Replace('{{VERSION}}', $version)
[IO.File]::WriteAllText((Join-Path $layout 'AppxManifest.xml'), $manifest) # UTF-8, no BOM

# makeappx and makepri come with the Windows SDK; take the newest ones installed.
function Find-SdkTool($name) {
  $tool = Get-ChildItem "${env:ProgramFiles(x86)}\Windows Kits\10\bin\*\x64\$name" -ErrorAction SilentlyContinue |
    Sort-Object { [version]$_.Directory.Parent.Name } -Descending | Select-Object -First 1
  if (-not $tool) { throw "$name not found: install the Windows SDK" }
  $tool
}
$makeappx = Find-SdkTool 'makeappx.exe'
$makepri = Find-SdkTool 'makepri.exe'

$priconfig = Join-Path $out 'priconfig.xml'
& $makepri.FullName createconfig /cf $priconfig /dq en-US /o
if ($LASTEXITCODE) { throw "makepri createconfig failed ($LASTEXITCODE)" }
& $makepri.FullName new /pr $layout /cf $priconfig /mn (Join-Path $layout 'AppxManifest.xml') /of (Join-Path $layout 'resources.pri') /o
if ($LASTEXITCODE) { throw "makepri new failed ($LASTEXITCODE)" }

$package = Join-Path $out "qsorder_${version}_x64.msix"
& $makeappx.FullName pack /o /d $layout /p $package
if ($LASTEXITCODE) { throw "makeappx failed ($LASTEXITCODE)" }
Write-Host "Store package: $package ($IdentityName $version)"
