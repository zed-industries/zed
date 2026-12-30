# Run only on the disposable Windows test VM, outside the source checkout.
param(
    [string]$BuildCommit = $env:GITHUB_SHA,
    [string]$BuildNumber = $env:GITHUB_RUN_NUMBER,
    [ValidateSet('dev', 'nightly', 'preview', 'stable')][string]$Channel = 'dev'
)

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
$product = @{ dev = 'Zed Dev'; nightly = 'Zed Nightly'; preview = 'Zed Preview'; stable = 'Zed' }[$Channel]
$packageName = "ZedIndustries.$($product.Replace(' ', '.'))"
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

function Get-Imports($path) {
    $image = [System.Reflection.PortableExecutable.PEReader]::new([IO.File]::OpenRead($path))
    try {
        $headers = $image.PEHeaders
        $expected = if ($architecture -eq 'aarch64') { 'Arm64' } else { 'Amd64' }
        if ($headers.CoffHeader.Machine.ToString() -ne $expected) { throw "Wrong architecture: $path" }
        # Each IMAGE_IMPORT_DESCRIPTOR holds the DLL name RVA at byte 12.
        $directory = $headers.PEHeader.ImportTableDirectory
        $entries = $image.GetSectionData($directory.RelativeVirtualAddress).GetReader()
        for ($offset = 0; $offset + 20 -le $directory.Size; $offset += 20) {
            $entries.Offset = $offset + 12
            $name = $entries.ReadInt32()
            if (!$name) { break }
            $reader = $image.GetSectionData($name).GetReader()
            while ($reader.ReadByte() -ne 0) {}
            $length = $reader.Offset - 1
            $reader.Offset = 0
            $reader.ReadUTF8($length)
        }
    } finally {
        $image.Dispose()
    }
}

function Get-ExplorerPackage {
    powershell.exe -NoProfile -Command "(Get-AppxPackage -Name '$packageName').PackageFullName"
}

function Get-Inventory {
    Get-ChildItem $install -Recurse -File -Include *.exe,*.dll,*.appx |
        ForEach-Object { $_.FullName.Substring($install.Length) }
}

if (Test-Path $install) { throw "Unexpected existing installation: $install" }
$silent = @('/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART')
$candidate = "$target\Zed-$architecture.exe"
$files = @{
    'zed.exe' = $app
    'cli.exe' = $cli
    'auto-update-helper.exe' = $helper
    'remote-server.exe' = $remote
}
if ($Channel -eq 'dev') {
    Invoke-Setup $candidate ($silent + @("/DIR=`"$install`"", '/TASKS=""'))
} else {
    $baseline = "$env:RUNNER_TEMP\published.exe"
    $release = Invoke-RestMethod "https://cloud.zed.dev/releases/$Channel/latest/asset?asset=zed&os=windows&arch=$architecture"
    $origin = if ($Channel -eq 'nightly') {
        'https://zed-nightly-host.nyc3.digitaloceanspaces.com'
    } else {
        'https://github.com/zed-industries/zed/releases/download'
    }
    if ($release.url -notlike "$origin/*/Zed-$architecture.exe") { throw 'Unexpected download location' }
    Invoke-WebRequest $release.url -OutFile $baseline
    $signature = Get-AuthenticodeSignature $baseline
    if ($signature.Status -ne 'Valid' -or !$signature.TimeStamperCertificate -or
        $signature.SignerCertificate.Subject -notmatch '(^|, )CN=Zed Industries Inc(,|$)') {
        throw "Unexpected published installer signature: $($signature.Status)"
    }
    Invoke-Setup $baseline ($silent + @("/DIR=`"$install`"", '/TASKS=addcontextmenufiles'))
    $previous = (Get-FileHash $app).Hash
    $native = (Get-Item $app).VersionInfo
    if ($native.ProductName -ne $product) { throw "Wrong baseline: $native" }
    Write-Host "Installed $product $($native.ProductVersion)"
    $files['explorer_command.dll'] = "$install\appx\explorer_command.dll"
    # Before the Explorer helper migration, Stable shipped the injector under different names.
    $inventory = Get-Inventory
    $legacyExplorer = "$install\appx\zed_explorer_command_injector.dll"
    if (Test-Path $legacyExplorer) {
        $inventory = $inventory.Replace('\appx\zed_explorer_command_injector.dll', '\appx\explorer_command.dll').
            Replace('\appx\zed_explorer_command_injector.appx', '\appx\Zed.appx')
    }
    $imports = @{}
    foreach ($path in $files.Values) {
        if ($path -eq $remote) { continue }
        $source = if ($path -eq $files['explorer_command.dll'] -and (Test-Path $legacyExplorer)) {
            $legacyExplorer
        } else { $path }
        $imports[$path] = @(Get-Imports $source)
    }

    # Only the short-lived leaf is trusted, on this disposable VM.
    $certificate = Import-Certificate -FilePath "$target\test-appx.cer" -CertStoreLocation Cert:\LocalMachine\TrustedPeople
    try {
        # The updater creates this directory before Setup writes updates\versions.txt.
        New-Item -ItemType Directory -Path "$install\updates" -Force | Out-Null
        Copy-Item $candidate "$install\updates\Zed.exe"
        Invoke-Setup "$install\updates\Zed.exe" ($silent + @('/update=true', '/MERGETASKS=!desktopicon'))
        if (!(Test-Path "$install\updates\versions.txt") -or (Get-FileHash $app).Hash -ne $previous) {
            throw 'Update did not stage alongside the native editor'
        }
        $staged = (Get-FileHash "$install\install\Zed.exe").Hash
        if ($staged -eq $previous) { throw 'Update staged the old editor' }
        Invoke-Setup $helper @('--launch', 'false')
        if ((Get-FileHash $app).Hash -ne $staged -or (Test-Path "$install\updates\versions.txt")) {
            throw 'Update helper did not activate the staged build'
        }
        $package = Get-ExplorerPackage
        if ($package -notlike "${packageName}_*_neutral__japxn1gcva8rg" -or
            (Get-AuthenticodeSignature "$install\appx\Zed.appx").SignerCertificate.Thumbprint -ne $certificate.Thumbprint) {
            throw "Explorer package was not replaced: $package"
        }
        Write-Host "Upgrade and Explorer registration verified: $package"
    } finally {
        Remove-Item "Cert:\LocalMachine\TrustedPeople\$($certificate.Thumbprint)"
    }
    $difference = Compare-Object $inventory (Get-Inventory)
    if ($difference) { throw "Distribution changed: $($difference | Out-String)" }
    foreach ($path in $imports.Keys) {
        # A different linker can legitimately produce a different import table.
        $difference = Compare-Object $imports[$path] @(Get-Imports $path)
        if ($difference) { Write-Host "DLL import changes in $path`n$($difference | Out-String)" }
    }
}
Expand-Archive "$target\zed-remote-server-windows-$architecture.zip" "$env:RUNNER_TEMP\remote"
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
    $suffix = if ($Channel -eq 'dev') { $BuildCommit } else { "+$Channel.$BuildNumber.$BuildCommit" }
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
$expectedRemote = switch ($Channel) {
    'dev' { $BuildCommit }
    'nightly' { "$BuildNumber+$BuildCommit" }
    default { $version }
}
if ((& $remote version) -ne $expectedRemote) { throw "Expected remote server version $expectedRemote" }

function Wait-ForEditor {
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
    return $window
}

function Test-EditorLaunch($baseKeymap) {
    Write-Host "Launching the installed editor with the $baseKeymap keymap"
    $settings = @{
        base_keymap = $baseKeymap
        auto_update = $false
        telemetry = @{ metrics = $false; diagnostics = $false }
    }
    $settings | ConvertTo-Json | Set-Content "$profileDir\config\settings.json"
    $launcher = Start-Process $cli -ArgumentList @('--user-data-dir', "`"$profileDir`"", "`"$fixture`"") -PassThru
    if (!$launcher.WaitForExit(60000) -or $launcher.ExitCode -ne 0) {
        throw 'Installed CLI did not complete the open request'
    }
    $window = Wait-ForEditor
    if (!$window.CloseMainWindow()) { throw 'Could not send close request to Zed' }
    if (!$window.WaitForExit(30000)) { throw 'Zed did not exit within 30 seconds of close request' }
    Write-Host "Zed exit code: $($window.ExitCode) (0x$('{0:X8}' -f $window.ExitCode))"
    if ($window.ExitCode -ne 0) { throw 'Unexpected Zed exit code' }
}

# Use a built-in grammar so the editor initializes Tree-sitter's Wasm store (#38460).
Set-Content $fixture '{"message":"Opened by the installed Zed CLI"}'
New-Item -ItemType Directory -Path "$profileDir\config" -Force | Out-Null
try {
    Test-EditorLaunch 'Zed'
    # Unlike the default, this requires a keymap embedded from a subdirectory.
    Test-EditorLaunch 'VSCode'
} catch {
    Get-ChildItem $profileDir -Recurse -Filter Zed.log -ErrorAction SilentlyContinue |
        ForEach-Object { Get-Content $_.FullName }
    throw
}
if ($Channel -ne 'dev') {
    if (Test-Path "$env:LOCALAPPDATA\Zed\logs\*.dmp") { throw 'Unexpected pre-existing minidump' }
    $trigger = "$env:RUNNER_TEMP\trigger-rehearsal-panic"
    Start-Process $app -ArgumentList "`"$fixture`"" -Environment @{ ZED_WINDOWS_CRASH_TRIGGER = $trigger }
    $window = Wait-ForEditor
    New-Item -ItemType File -Path $trigger | Out-Null
    if (!$window.WaitForExit(60000) -or $window.ExitCode -eq 0) {
        throw 'Installed Zed did not crash as expected'
    }
    & "$PSScriptRoot\test-windows-symbolication.ps1" -Editor $app
}
Invoke-Setup "$install\unins000.exe" $silent
if ($Channel -ne 'dev' -and (Get-ExplorerPackage)) { throw 'Explorer package still registered' }
foreach ($file in @($app, $cli, $helper)) {
    if (Test-Path $file) { throw "Uninstall left $file" }
}
Write-Host 'Uninstall verified'
