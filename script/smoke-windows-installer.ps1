# Run only on the disposable Windows test VM, outside the source checkout.
param([Parameter(Mandatory)][string]$BuildCommit)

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
$version = '1.35.0'
$install = "$env:RUNNER_TEMP\Zed Dev"
$app = "$install\Zed.exe"
$cli = "$install\bin\zed.exe"
$helper = "$install\tools\auto_update_helper.exe"
$profileDir = "$env:RUNNER_TEMP\zed-profile"
$fixture = "$env:RUNNER_TEMP\cross-build-smoke.json"
$remote = "$env:RUNNER_TEMP\remote\remote_server.exe"

function Assert-ZedSignature($path) {
    $signature = Get-AuthenticodeSignature -LiteralPath $path
    Write-Host "$path $($signature.Status) $($signature.SignerCertificate.Subject)"
    if ($signature.Status -ne 'Valid' -or !$signature.TimeStamperCertificate -or
        $signature.SignerCertificate.Subject -notmatch '(^|, )CN=Zed Industries Inc(,|$)') {
        throw "Missing or invalid timestamped Zed signature: $path $($signature.StatusMessage)"
    }
}

function Invoke-Setup($exe, $arguments) {
    $process = Start-Process $exe -ArgumentList $arguments -Wait -PassThru
    if ($process.ExitCode -ne 0) { throw "$exe exited with $($process.ExitCode)" }
}

if (Test-Path $install) { throw "Unexpected existing installation: $install" }
$silent = @('/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART')
Assert-ZedSignature "$target\Zed-$architecture.exe"
Invoke-Setup "$target\Zed-$architecture.exe" ($silent + @("/DIR=`"$install`"", '/TASKS=""'))
Expand-Archive "$target\zed-remote-server-windows-$architecture.zip" "$env:RUNNER_TEMP\remote"

# Windows on ARM can also launch x64 binaries.
$machine = if ($architecture -eq 'aarch64') { 0xaa64 } else { 0x8664 }
foreach ($path in @($app, $cli, $helper, $remote)) {
    Assert-ZedSignature $path
    $reader = [System.IO.BinaryReader]::new([System.IO.File]::OpenRead($path))
    try {
        $reader.BaseStream.Position = 0x3c
        $reader.BaseStream.Position = $reader.ReadUInt32()
        if ($reader.ReadUInt32() -ne 0x4550 -or $reader.ReadUInt16() -ne $machine) {
            throw "Expected $architecture executable: $path"
        }
    } finally {
        $reader.Dispose()
    }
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
    if ($info.ProductName -ne 'Zed Dev' -or $info.ProductVersion -ne "$($info.FileVersion)+dev.$env:BUILD_NUMBER.$BuildCommit") {
        throw "Unexpected Windows version resource: $info"
    }
    if ([Icons]::ExtractIconEx($exe, -1, 0, 0, 0) -ne 1) { throw "Expected an embedded icon: $exe" }
    Write-Host "$exe $($info.ProductVersion)"
}
if ((Get-Item $app).VersionInfo.FileVersion -ne $version) { throw 'Wrong Zed version' }
$cliVersion = & $cli --version
Write-Host $cliVersion
if ($cliVersion -notlike "*$version*$BuildCommit*") { throw 'Wrong CLI version' }
$remoteVersion = & $remote version
Write-Host "Remote server: $remoteVersion"
if ($remoteVersion -ne "$env:BUILD_NUMBER+$BuildCommit") { throw 'Wrong remote server version' }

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
foreach ($file in @($app, $cli, $helper)) {
    if (Test-Path $file) { throw "Uninstall left $file" }
}
Write-Host 'Uninstall verified'
