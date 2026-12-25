$ErrorActionPreference = 'Stop'
$target = Join-Path (Split-Path $PSScriptRoot) 'vendor'
$crate = 'idevice-0.1.68'
$source = Join-Path $target "$crate-patched.3"
$archiveHash = 'f5d7799c8497cef60ddfd38f7d92e267b9fa5d0b18e7691d31041453007400ca'
$patched = @{
    'src/services/afc/inner_file.rs' = 'cb483bcf235ca7cfc534b1c2eeea0d46f42a78b4747b7a000d5ae0bcec59fe87'
    'src/lib.rs' = '972f403b4d535de2f4c2e1d8ecde70f598f9fefc4eacd111b2782d7aae3089ad'
    'src/sni.rs' = 'a8e9d42fef2073ff4e9daf43eefa53d79d7bfcc00855e335094c23ae0608e2b4'
    'src/services/lockdown.rs' = 'f6b38fd14dc63fdd9aee0f810ec83a3c197fd690165e34b3ce08a3544333ffda'
}

function Confirm-PatchedSource([string]$directory) {
    foreach ($file in $patched.Keys) {
        if ((Get-FileHash -LiteralPath (Join-Path $directory $file)).Hash -ne $patched[$file]) {
            throw "Unexpected source for $crate/$file."
        }
    }
}

if (Test-Path -LiteralPath $source) {
    Confirm-PatchedSource $source
    return
}

$null = New-Item -ItemType Directory -Path $target -Force
$archive = Join-Path $target "$crate.crate"
Invoke-WebRequest -UseBasicParsing "https://static.crates.io/crates/idevice/$crate.crate" -OutFile $archive
if ((Get-FileHash -LiteralPath $archive).Hash -ne $archiveHash) {
    throw "The downloaded $crate archive failed its SHA-256 check."
}
& "$env:SystemRoot\System32\tar.exe" -xzf $archive -C $target
if ($LASTEXITCODE -ne 0) { throw "Could not extract $crate." }
$prepared = Join-Path $target $crate
# Prevent an enclosing checkout from changing git apply's working directory.
git -C $prepared init -q
if ($LASTEXITCODE -ne 0) { throw 'Could not initialize the dependency patch directory.' }
git -C $prepared -c core.autocrlf=false apply --whitespace=nowarn (Join-Path $PSScriptRoot 'idevice-pairing.patch')
if ($LASTEXITCODE -ne 0) { throw "Could not apply the pairing fixes to $crate." }
Remove-Item -LiteralPath (Join-Path $prepared '.git') -Recurse -Force
Confirm-PatchedSource $prepared
[IO.Directory]::Move($prepared, $source)
