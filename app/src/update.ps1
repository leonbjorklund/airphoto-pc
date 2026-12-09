$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$releases = 'https://github.com/leonbjorklund/airphoto-pc/releases'
$app = $env:AIRPHOTO_APP
try {
    $publisher = Get-AuthenticodeSignature -LiteralPath $app
    if ($publisher.Status -eq 'NotSigned') { return }
    if ($publisher.Status -ne 'Valid') { throw 'Invalid installed app signature.' }

    [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
    $thumbprint = $publisher.SignerCertificate.Thumbprint
    $pointer = "$releases/latest/download/version-$thumbprint.txt"
    $latest = (Invoke-WebRequest -UseBasicParsing -TimeoutSec 30 -Uri $pointer).Content
    # GitHub can serve text assets as application/octet-stream.
    if ($latest -is [byte[]]) { $latest = [Text.Encoding]::ASCII.GetString($latest) }
    $latest = $latest.Trim()
    if ($latest -notmatch '^\d+\.\d+\.\d+$') { throw 'Invalid update version.' }
    if ([version]$latest -le [version](Get-Item -LiteralPath $app).VersionInfo.ProductVersion) { return }

    $package = Join-Path ([IO.Path]::GetTempPath()) ([guid]::NewGuid().ToString() + '.exe')
    $url = "$releases/download/v$latest/AirPhotoPC-$latest-x64.exe"
    Invoke-WebRequest -UseBasicParsing -TimeoutSec 120 -Uri $url -OutFile $package
    # Keep the verified bytes locked until the installer has finished reading them.
    $lock = [IO.File]::OpenRead($package)
    $signature = Get-AuthenticodeSignature -LiteralPath $package
    if ($signature.Status -ne 'Valid' -or
        $signature.SignerCertificate.Thumbprint -ne $thumbprint) {
        throw 'Invalid update signature.'
    }
    if ((Get-Item -LiteralPath $package).VersionInfo.ProductVersion -cne $latest) { throw 'Unexpected update version.' }
    # NSIS requires /D last and unquoted, even for paths with spaces.
    $install = [Diagnostics.ProcessStartInfo]::new($package, '/S /D=' + [IO.Path]::GetDirectoryName($app))
    $install.UseShellExecute = $false
    $setup = [Diagnostics.Process]::Start($install)
    $setup.WaitForExit()
    if ($setup.ExitCode -ne 0) { throw ('Installer returned ' + $setup.ExitCode) }
} catch {
    [Console]::Error.WriteLine($_.Exception.Message)
    exit 1
} finally {
    if ($lock) { $lock.Dispose() }
    if ($package) { [IO.File]::Delete($package) }
}
