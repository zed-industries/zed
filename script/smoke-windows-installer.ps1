# Run only on the disposable Windows test VM, outside the source checkout.
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true
if ($env:GITHUB_ACTIONS -ne 'true' -or $env:RUNNER_OS -ne 'Windows' -or $env:SMOKE_RUNNER -ne 'github-hosted') {
    throw 'This smoke test needs a clean GitHub-hosted Windows runner'
}

$target = "$env:GITHUB_WORKSPACE\target"
$reference = "$env:GITHUB_WORKSPACE\reference"
$version = (Get-Content "$reference\version.txt" -Raw).Trim()
$install = "$env:RUNNER_TEMP\Zed Dev"
$app = "$install\Zed.exe"
$cli = "$install\bin\zed.exe"
$helper = "$install\tools\auto_update_helper.exe"
$profileDir = "$env:RUNNER_TEMP\zed-profile"
$fixture = "$env:RUNNER_TEMP\cross-build-smoke.txt"
$remote = "$env:RUNNER_TEMP\remote\remote_server.exe"

function Invoke-Setup($exe, $arguments) {
    $process = Start-Process $exe -ArgumentList $arguments -Wait -PassThru
    if ($process.ExitCode -ne 0) { throw "$exe exited with $($process.ExitCode)" }
}

if (Test-Path $install) { throw "Unexpected existing installation: $install" }
$silent = @('/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART')
Invoke-Setup "$target\Zed-x86_64.exe" ($silent + @("/DIR=`"$install`"", '/TASKS=""'))
Expand-Archive "$target\zed-remote-server-windows-x86_64.zip" "$env:RUNNER_TEMP\remote"

$files = @{
    'zed.exe' = $app
    'cli.exe' = $cli
    'auto-update-helper.exe' = $helper
    'remote-server.exe' = $remote
}
$checksums = Get-Content "$reference\SHA256SUMS"
foreach ($name in $files.Keys) {
    $hash = (Get-FileHash $files[$name]).Hash
    if ($checksums -notcontains "$hash  $name") { throw "Unexpected installed bytes: $name" }
    Write-Host "Verified $name $hash"
}
foreach ($file in @("$install\conpty.dll", "$install\x64\OpenConsole.exe", "$install\arm64\OpenConsole.exe")) {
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
    if ($info.ProductName -ne 'Zed Dev' -or !$info.ProductVersion.EndsWith($env:GITHUB_SHA)) {
        throw "Unexpected Windows version resource: $info"
    }
    if ([Icons]::ExtractIconEx($exe, -1, 0, 0, 0) -ne 1) { throw "Expected an embedded icon: $exe" }
    Write-Host "$exe $($info.ProductVersion)"
}
if ((Get-Item $app).VersionInfo.FileVersion -ne $version) { throw 'Wrong Zed version' }
$cliVersion = & $cli --version
Write-Host $cliVersion
if ($cliVersion -notlike "*$version*$env:GITHUB_SHA*") { throw 'Wrong CLI version' }
if ((& $remote version) -ne $env:GITHUB_SHA) { throw 'Wrong remote server version' }

Set-Content $fixture 'Opened by the installed Zed CLI'
try {
    $launcher = Start-Process $cli -ArgumentList @('--user-data-dir', "`"$profileDir`"", "`"$fixture`"") -PassThru
    if (!$launcher.WaitForExit(60000) -or $launcher.ExitCode -ne 0) {
        throw 'Installed CLI did not complete the open request'
    }
    $deadline = (Get-Date).AddSeconds(30)
    do {
        Start-Sleep -Milliseconds 500
        $window = Get-Process -Name Zed -ErrorAction SilentlyContinue |
            Where-Object { $_.Path -eq $app -and $_.MainWindowTitle -like '*cross-build-smoke.txt*' }
    } until ($window -or (Get-Date) -gt $deadline)
    if (!$window -or !$window.Responding) { throw 'No responsive Zed window showing the test file' }
    Write-Host "Opened $($window.MainWindowTitle)"
    if (!$window.CloseMainWindow() -or !$window.WaitForExit(30000)) { throw 'Zed did not close cleanly' }
} catch {
    Get-ChildItem $profileDir -Recurse -Filter Zed.log -ErrorAction SilentlyContinue |
        ForEach-Object { Get-Content $_.FullName }
    throw
}
Invoke-Setup "$install\unins000.exe" $silent
foreach ($file in @($app, $cli, $helper)) {
    if (Test-Path $file) { throw "Uninstall left $file" }
}
