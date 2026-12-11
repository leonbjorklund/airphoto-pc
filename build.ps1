param([string]$SigningThumbprint)

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$target = 'x86_64-pc-windows-msvc'
$work = Join-Path $PSScriptRoot 'build'
$payload = Join-Path $work 'payload'
$toolsDir = Join-Path $work 'tools'
$dist = Join-Path $PSScriptRoot 'dist'
$null = New-Item -ItemType Directory -Force -Path $payload, $toolsDir, $dist
$signing = 'sign', '/sha1', $SigningThumbprint, '/fd', 'SHA256', '/tr', 'http://time.certum.pl', '/td', 'SHA256'

function Set-ReleaseSignature([string[]]$files) {
    if (!$SigningThumbprint) { return }
    & signtool.exe @signing @files
    if ($LASTEXITCODE -ne 0) { throw "Could not sign $files." }
    & signtool.exe verify /pa @files
    if ($LASTEXITCODE -ne 0) { throw "Could not verify $files." }
}

function Get-BuildTool([string]$name, [string]$url, [string]$hash, [string]$executable) {
    $archive = Join-Path $toolsDir $name
    if (!(Test-Path -LiteralPath $archive) -or (Get-FileHash -LiteralPath $archive).Hash -ne $hash) {
        & curl.exe --fail --silent --show-error --location --retry 2 --output $archive $url
        if ($LASTEXITCODE -ne 0) { throw "Could not download $name." }
        if ((Get-FileHash -LiteralPath $archive).Hash -ne $hash) { throw "Invalid SHA-256 for $name." }
    }
    & "$env:SystemRoot\System32\tar.exe" -xf $archive -C $toolsDir
    if ($LASTEXITCODE -ne 0) { throw "Could not extract $name." }
    return (Join-Path $toolsDir $executable)
}

$nsis = Get-BuildTool 'nsis-3.13.zip' 'https://downloads.sourceforge.net/project/nsis/NSIS%203/3.13/nsis-3.13.zip' 'ba63dffc4410ee89193e1cb5a41989991bd77c61068da17e3156d136b7b0b3d8' 'nsis-3.13/Bin/makensis.exe'
$about = Get-BuildTool 'cargo-about-0.9.3.tar.gz' 'https://github.com/EmbarkStudios/cargo-about/releases/download/0.9.3/cargo-about-0.9.3-x86_64-pc-windows-msvc.tar.gz' '9e2942533ef1c592c4a70bdb384cae1550a3f5fc9ae40379b6662e3d2f16fe02' 'cargo-about-0.9.3-x86_64-pc-windows-msvc/cargo-about.exe'

& (Join-Path $PSScriptRoot 'app/prepare-idevice.ps1')

$ui = Join-Path $PSScriptRoot 'ui'
& pnpm --dir $ui install --frozen-lockfile
if ($LASTEXITCODE -ne 0) { throw 'Could not install the page dependencies.' }
& pnpm --dir $ui build
if ($LASTEXITCODE -ne 0) { throw 'Could not build the page.' }

$cargoOutput = Join-Path $work 'cargo'
# Link the MSVC runtime into the app so fresh PCs need no separate runtime installer.
$rustFlags = @('-C', 'target-feature=+crt-static', "--remap-path-prefix=$env:USERPROFILE=.") | ConvertTo-Json -Compress
$cargoConfig = Join-Path $work 'release.toml'
[IO.File]::WriteAllText($cargoConfig, "target.$target.rustflags=$rustFlags")
# custom-protocol embeds ui/dist in the executable.
& cargo build --locked --release -p airphoto-pc --features tauri/custom-protocol --target $target --config $cargoConfig --target-dir $cargoOutput --manifest-path (Join-Path $PSScriptRoot 'Cargo.toml')
if ($LASTEXITCODE -ne 0) { throw 'Could not build AirPhoto PC.' }
$app = Copy-Item -LiteralPath (Join-Path $cargoOutput "$target/release/airphoto-pc.exe") -Destination (Join-Path $payload 'AirPhotoPC.exe') -Force -PassThru
Set-ReleaseSignature $app.FullName
$version = $app.VersionInfo.ProductVersion
if ($version -notmatch '^\d+\.\d+\.\d+$') { throw "Invalid release version: $version" }
# The uninstaller recursively deletes %LOCALAPPDATA%\<identifier>.
$id = (Get-Content -Raw -LiteralPath (Join-Path $PSScriptRoot 'app/tauri.conf.json') | ConvertFrom-Json).identifier
if ($id -cnotmatch '^[A-Za-z0-9-]+(\.[A-Za-z0-9-]+)+$') { throw "Invalid identifier: $id" }

$installer = Join-Path $PSScriptRoot 'installer'
$helper = Join-Path $work 'SetupHelper.exe'
& (Join-Path $env:WINDIR 'Microsoft.NET/Framework64/v4.0.30319/csc.exe') /nologo /platform:x64 /optimize+ /warnaserror+ "/out:$helper" (Join-Path $installer 'SetupHelper.cs')
if ($LASTEXITCODE -ne 0) { throw 'Could not build the setup helper.' }
Set-ReleaseSignature $helper

$notices = Join-Path $payload 'THIRD-PARTY-NOTICES.txt'
& $about generate --locked --fail --target $target --manifest-path (Join-Path $PSScriptRoot 'app/Cargo.toml') --config (Join-Path $installer 'licenses.toml') --output-file $notices (Join-Path $installer 'licenses.hbs')
if ($LASTEXITCODE -ne 0) { throw 'Could not collect dependency licenses.' }
[IO.File]::AppendAllText($notices, [Environment]::NewLine + 'Source code for each crate listed above is available at https://crates.io/crates/<name>/<version>.' + [Environment]::NewLine)
foreach ($source in "$PSScriptRoot/LICENSE", "$PSScriptRoot/app/idevice-LICENSE.txt", "$ui/dist/.vite/license.md", "$ui/src/fonts/inter-LICENSE.txt", "$toolsDir/nsis-3.13/COPYING") {
    [IO.File]::AppendAllText($notices, ([Environment]::NewLine + [IO.File]::ReadAllText($source)))
}
$sysroot = & rustc --print sysroot
Copy-Item -LiteralPath (Join-Path $sysroot 'share/doc/rust/COPYRIGHT-library.html') -Destination (Join-Path $payload 'Rust-standard-library.html') -Force

# Smart App Control can block unsigned NSIS plug-ins.
Set-ReleaseSignature (Get-ChildItem -LiteralPath (Join-Path $toolsDir 'nsis-3.13/Plugins/x86-unicode') -Filter *.dll).FullName
$signUninstaller = if ($SigningThumbprint) { "/DSIGN=signtool.exe $($signing -join ' ')" }

$output = Join-Path $dist "AirPhotoPC-$version-x64.exe"
& $nsis /WX /V2 "/DVERSION=$version" "/DPAYLOAD=$payload" "/DHELPER=$helper" "/DID=$id" "/DOUTPUT=$output" $signUninstaller (Join-Path $installer 'setup.nsi')
if ($LASTEXITCODE -ne 0) { throw 'Could not build the installer.' }
Set-ReleaseSignature $output
if ($SigningThumbprint) {
    [IO.File]::WriteAllText((Join-Path $dist 'version.txt'), $version)
    # Version 1.0.1 and earlier read a file named after the certificate that signed them.
    $legacy = 'D016A540857A44205803D3D29EB92B607A408523'
    if ((Get-AuthenticodeSignature -LiteralPath $output).SignerCertificate.Thumbprint -eq $legacy) {
        [IO.File]::WriteAllText((Join-Path $dist "version-$legacy.txt"), $version)
    }
}
# The website links to releases/latest/download/AirPhotoPC-x64.exe.
Copy-Item -LiteralPath $output -Destination (Join-Path $dist 'AirPhotoPC-x64.exe') -Force
Write-Host $output
