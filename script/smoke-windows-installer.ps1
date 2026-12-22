# Run only on the disposable Windows test VM, outside the source checkout.
param([string]$BuildCommit = $env:GITHUB_SHA, [string]$BuildNumber = $env:GITHUB_RUN_NUMBER, [switch]$Nightly)

$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true
if ($env:GITHUB_ACTIONS -ne 'true' -or $env:RUNNER_OS -ne 'Windows' -or $env:SMOKE_RUNNER -ne 'github-hosted') {
    throw 'This smoke test needs a clean GitHub-hosted Windows runner'
}

$architecture = switch ([System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture) {
    'Arm64' { 'aarch64' }
    'X64' { 'x86_64' }
    default { throw 'Unsupported Windows test runner' }
}
if ($architecture -ne $env:ARCH) { throw "Expected $env:ARCH, got $architecture" }
Write-Host "Testing on native Windows $architecture"

$target = "$env:GITHUB_WORKSPACE\target"
$reference = "$env:GITHUB_WORKSPACE\reference"
$version = (Get-Content "$reference\version.txt" -Raw).Trim()
$product = if ($Nightly) { 'Zed Nightly' } else { 'Zed Dev' }
$install = "$env:RUNNER_TEMP\$product"
$app = "$install\Zed.exe"
$cli = "$install\bin\zed.exe"
$helper = "$install\tools\auto_update_helper.exe"
$profileDir = "$env:RUNNER_TEMP\zed-profile"
$fixture = "$env:RUNNER_TEMP\cross-build-smoke.json"
$remote = "$env:RUNNER_TEMP\remote\remote_server.exe"

function Invoke-Setup($exe, $arguments) {
    $process = Start-Process $exe -ArgumentList $arguments -Wait -PassThru
    if ($process.ExitCode -ne 0) { throw "$exe exited with $($process.ExitCode)" }
}

function Start-UpdateFeed($listener, $candidate, $releaseVersion, $architecture) {
    Start-ThreadJob -ArgumentList $listener, $candidate, $releaseVersion, $architecture -ScriptBlock {
        param($listener, $candidate, $releaseVersion, $architecture)
        $ErrorActionPreference = 'Stop'
        $advertised = $false
        while ($listener.IsListening) {
            $context = $listener.GetContext()
            $request = $context.Request
            $response = $context.Response
            try {
                if ($request.Url.AbsolutePath -eq '/releases/nightly/latest/asset' -and
                    $request.QueryString['asset'] -eq 'zed' -and $request.QueryString['os'] -eq 'windows' -and
                    $request.QueryString['arch'] -eq $architecture) {
                    $release = @{ version = $releaseVersion; url = "$($listener.Prefixes | Select-Object -First 1)candidate.exe" }
                    $body = [Text.Encoding]::UTF8.GetBytes(($release | ConvertTo-Json))
                    $response.ContentType = 'application/json'
                    $advertised = $true
                } elseif ($advertised -and $request.Url.AbsolutePath -eq '/candidate.exe') {
                    $body = [IO.File]::ReadAllBytes($candidate)
                    $response.ContentType = 'application/octet-stream'
                } else {
                    $response.StatusCode = 404
                    continue
                }
                $response.ContentLength64 = $body.Length
                $response.OutputStream.Write($body, 0, $body.Length)
                if ($response.ContentType -eq 'application/octet-stream') {
                    Write-Output "Served $releaseVersion to the installed Windows $architecture updater"
                    return
                }
            } finally {
                $response.Close()
            }
        }
    }
}

if (Test-Path $install) { throw "Unexpected existing installation: $install" }
$silent = @('/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART')
$candidate = "$target\Zed-$architecture.exe"
if ($Nightly) {
    $baseline = "$env:RUNNER_TEMP\published-nightly.exe"
    $release = Invoke-RestMethod "https://cloud.zed.dev/releases/nightly/latest/asset?asset=zed&os=windows&arch=$architecture"
    if ($release.url -notlike "https://zed-nightly-host.nyc3.digitaloceanspaces.com/*/Zed-$architecture.exe") {
        throw 'Unexpected Nightly download location'
    }
    Invoke-WebRequest $release.url -OutFile $baseline
    $signature = Get-AuthenticodeSignature $baseline
    if ($signature.Status -ne 'Valid' -or $signature.SignerCertificate.Subject -notmatch 'CN=Zed Industries Inc,') {
        throw "Unexpected Nightly signature: $($signature.Status) $($signature.SignerCertificate.Subject)"
    }
    Invoke-Setup $baseline ($silent + @("/DIR=`"$install`"", '/TASKS=addcontextmenufiles'))
    $previous = (Get-FileHash $app).Hash
    Write-Host "Installed published Nightly $((Get-Item $app).VersionInfo.ProductVersion)"

    # Trust only the short-lived leaf, not a root. The private key never leaves packaging.
    $certificate = Import-Certificate -FilePath "$target\test-appx.cer" -CertStoreLocation Cert:\LocalMachine\TrustedPeople
    $listener = [Net.HttpListener]::new()
    $feed = $null
    try {
        $server = 'http://127.0.0.1:31762'
        $listener.Prefixes.Add("$server/")
        $listener.Start()
        $feed = Start-UpdateFeed $listener $candidate "$version+nightly.$BuildNumber.$BuildCommit" $architecture
        New-Item -ItemType Directory -Path "$profileDir\config" -Force | Out-Null
        Set-Content "$profileDir\config\settings.json" '{"auto_update":true,"telemetry":{"metrics":false,"diagnostics":false}}'
        Set-Content $fixture '{"message":"Opened by published Nightly"}'
        $running = Start-Process $app -Environment @{ ZED_SERVER_URL = $server } -PassThru `
            -ArgumentList @('--user-data-dir', "`"$profileDir`"", "`"$fixture`"")
        if (!(Wait-Job $feed -Timeout 90)) { throw 'Nightly did not request the candidate installer' }
        Receive-Job $feed
        $listener.Stop()
        $deadline = (Get-Date).AddSeconds(90)
        while (!(Test-Path "$install\updates\versions.txt") -and (Get-Date) -lt $deadline) {
            if ($running.WaitForExit(500)) { throw "Nightly quit before staging: $($running.ExitCode)" }
        }
        if (!(Test-Path "$install\updates\versions.txt") -or (Get-FileHash $app).Hash -ne $previous) {
            throw 'Update did not stage alongside the live editor'
        }
        $staged = (Get-FileHash "$install\install\Zed.exe").Hash
        if ($staged -eq $previous) { throw 'Update staged the old editor' }
        $running.Refresh()
        if (!$running.CloseMainWindow() -or !$running.WaitForExit(30000) -or $running.ExitCode -ne 0) {
            throw 'Published Nightly did not exit cleanly after staging'
        }
        $deadline = (Get-Date).AddSeconds(30)
        while ((Test-Path "$install\updates\versions.txt") -and (Get-Date) -lt $deadline) {
            Start-Sleep -Milliseconds 250
        }
        if ((Get-FileHash $app).Hash -ne $staged -or (Test-Path "$install\updates\versions.txt")) {
            throw 'Update helper did not activate the staged build'
        }
        Write-Host 'Staged update and helper replacement verified'
        $package = powershell.exe -NoProfile -Command '(Get-AppxPackage -Name ZedIndustries.Zed.Nightly).PackageFullName'
        if ($package -ne 'ZedIndustries.Zed.Nightly_1.0.0.0_neutral__japxn1gcva8rg') {
            Get-Content "$install\tools\auto_update_helper.log"
            throw "Explorer package not registered: $package"
        }
        if ((Get-AuthenticodeSignature "$install\appx\Zed.appx").SignerCertificate.Thumbprint -ne $certificate.Thumbprint) {
            throw 'Expected the newly signed Explorer package'
        }
        Write-Host "Explorer registration verified: $package"
    } catch {
        Get-ChildItem $profileDir -Recurse -Filter Zed.log -ErrorAction SilentlyContinue |
            ForEach-Object { Get-Content $_.FullName | Select-String 'Auto Update|update failed|installer' }
        throw
    } finally {
        $listener.Close()
        if ($feed) { Remove-Job $feed -Force }
        Remove-Item "Cert:\LocalMachine\TrustedPeople\$($certificate.Thumbprint)"
    }
} else {
    Invoke-Setup $candidate ($silent + @("/DIR=`"$install`"", '/TASKS=""'))
}
Expand-Archive "$target\zed-remote-server-windows-$architecture.zip" "$env:RUNNER_TEMP\remote"

$files = @{
    'zed.exe' = $app
    'cli.exe' = $cli
    'auto-update-helper.exe' = $helper
    'remote-server.exe' = $remote
}
if ($Nightly) { $files['explorer_command.dll'] = "$install\appx\explorer_command.dll" }
$checksums = Get-Content "$reference\SHA256SUMS"
foreach ($name in $files.Keys) {
    $hash = (Get-FileHash $files[$name]).Hash
    if ($checksums -notcontains "$hash  $name") { throw "Unexpected installed bytes: $name" }
    Write-Host "Verified $name $hash"
}
$terminalFiles = @("$install\conpty.dll", "$install\arm64\OpenConsole.exe")
if ($architecture -eq 'x86_64') { $terminalFiles += "$install\x64\OpenConsole.exe" }
foreach ($file in $terminalFiles) {
    if (!(Test-Path $file -PathType Leaf)) { throw "Missing $file" }
}

Add-Type -TypeDefinition @'
using System.Runtime.InteropServices;
public static class Icons {
    [DllImport("shell32.dll", CharSet=CharSet.Unicode)]
    public static extern uint ExtractIconEx(string file, int index, nint large, nint small, uint count);
}
'@
foreach ($exe in @($app, $cli, $helper)) {
    $info = (Get-Item $exe).VersionInfo
    $suffix = if ($Nightly) { "+nightly.$BuildNumber.$BuildCommit" } else { $BuildCommit }
    if ($info.ProductName -ne $product -or !$info.ProductVersion.EndsWith($suffix)) {
        throw "Unexpected Windows version resource: $info"
    }
    if ([Icons]::ExtractIconEx($exe, -1, 0, 0, 0) -ne 1) { throw "Expected an embedded icon: $exe" }
    Write-Host "$exe $($info.ProductVersion)"
}
if ((Get-Item $app).VersionInfo.FileVersion -ne $version) { throw 'Wrong Zed version' }
$cliVersion = & $cli --version
Write-Host $cliVersion
if ($cliVersion -notlike "*$version*$BuildCommit*") { throw 'Wrong CLI version' }
$remoteVersion = if ($Nightly) { "$BuildNumber+$BuildCommit" } else { $BuildCommit }
if ((& $remote version) -ne $remoteVersion) { throw 'Wrong remote server version' }
if ($Nightly) {
    if ($cliVersion -notlike '*nightly*') { throw 'Wrong CLI channel' }
    Set-Content "$profileDir\config\settings.json" '{"auto_update":false,"telemetry":{"metrics":false,"diagnostics":false}}'
}

# Use a built-in grammar so the editor initializes Tree-sitter's Wasm store (#38460).
Set-Content $fixture '{"message":"Opened by the installed Zed CLI"}'
try {
    $launcher = Start-Process $cli -ArgumentList @('--user-data-dir', "`"$profileDir`"", "`"$fixture`"") -PassThru
    if (!$launcher.WaitForExit(60000) -or $launcher.ExitCode -ne 0) {
        throw 'Installed CLI did not complete the open request'
    }
    $deadline = (Get-Date).AddSeconds(30)
    do {
        Start-Sleep -Milliseconds 500
        $window = Get-Process -Name Zed -ErrorAction SilentlyContinue |
            Where-Object { $_.Path -eq $app -and $_.MainWindowTitle -like '*cross-build-smoke.json*' }
    } until ($window -or (Get-Date) -gt $deadline)
    if (!$window -or !$window.Responding) { throw 'No responsive Zed window showing the test file' }
    Write-Host "Opened $($window.MainWindowTitle)"
    # Get-Process attaches to an existing process. Keep its handle open to read the exit code after it exits.
    $null = $window.Handle
    if ($window.WaitForExit(15000)) { throw "Zed exited during language initialization: $($window.ExitCode)" }
    $window.Refresh()
    if (!$window.Responding) { throw 'Window stopped responding after language initialization' }
    if (!$window.CloseMainWindow()) { throw 'Could not send close request to Zed' }
    if (!$window.WaitForExit(30000)) { throw 'Zed did not exit within 30 seconds of close request' }
    Write-Host "Zed exit code: $($window.ExitCode) (0x$('{0:X8}' -f $window.ExitCode))"
    if ($window.ExitCode -ne 0) { throw 'Unexpected Zed exit code' }
} catch {
    Get-ChildItem $profileDir -Recurse -Filter Zed.log -ErrorAction SilentlyContinue |
        ForEach-Object { Get-Content $_.FullName }
    throw
}
Invoke-Setup "$install\unins000.exe" $silent
if ($Nightly -and (powershell.exe -NoProfile -Command '(Get-AppxPackage -Name ZedIndustries.Zed.Nightly).PackageFullName')) {
    throw 'Uninstall left the Explorer package registered'
}
foreach ($file in @($app, $cli, $helper)) {
    if (Test-Path $file) { throw "Uninstall left $file" }
}
Write-Host 'Uninstall verified'
