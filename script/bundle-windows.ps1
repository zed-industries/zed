[CmdletBinding(DefaultParameterSetName='Dev')]
Param(
    [Parameter()][Alias('i')][switch]$Install,
    [Parameter()][Alias('h')][switch]$Help,
    [Parameter()][Alias('a')][string]$Architecture,
    [Parameter(ParameterSetName='Dev')][switch]$PrebuiltDev,
    [Parameter(ParameterSetName='Release', Mandatory)][switch]$PrebuiltRelease,
    [Parameter(ParameterSetName='Release')][switch]$Shadow,
    [Parameter(ParameterSetName='Rehearsal', Mandatory)][switch]$Rehearsal,
    [Parameter()][string]$Name
)

. "$PSScriptRoot/lib/workspace.ps1"

# https://stackoverflow.com/questions/57949031/powershell-script-stops-if-program-fails-like-bash-set-o-errexit
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true

$buildSuccess = $false
$canCodeSign = $false
$prebuilt = $PrebuiltDev -or $PrebuiltRelease -or $Rehearsal
if ($Rehearsal -and ($env:GITHUB_ACTIONS -ne 'true' -or $env:RUNNER_ENVIRONMENT -ne 'github-hosted' -or
    $env:AZURE_CLIENT_SECRET -or $env:SENTRY_AUTH_TOKEN)) {
    throw 'Rehearsals require a disposable hosted runner without release credentials'
}

$OSArchitecture = switch ([System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture) {
    "X64" { "x86_64" }
    "Arm64" { "aarch64" }
    default { throw "Unsupported architecture" }
}

$Architecture = if ($Architecture) {
    $Architecture
} else {
    $OSArchitecture
}

$CargoOutDir = "./target/$Architecture-pc-windows-msvc/release"

function Get-VSArch {
    param(
        [string]$Arch
    )

    switch ($Arch) {
        "x86_64" { "amd64" }
        "aarch64" { "arm64" }
    }
}

if (-not $prebuilt) {
    Push-Location
    & "C:\Program Files\Microsoft Visual Studio\2022\Community\Common7\Tools\Launch-VsDevShell.ps1" -Arch (Get-VSArch -Arch $Architecture) -HostArch (Get-VSArch -Arch $OSArchitecture)
    Pop-Location
}

$target = "$Architecture-pc-windows-msvc"

if ($Help) {
    Write-Output "Usage: test.ps1 [-Install] [-Help]"
    Write-Output "Build the installer for Windows.\n"
    Write-Output "Options:"
    Write-Output "  -Architecture, -a Which architecture to build (x86_64 or aarch64)"
    Write-Output "  -Install, -i      Run the installer after building."
    Write-Output "  -PrebuiltDev      Package unsigned, prebuilt Zed Dev binaries."
    Write-Output "  -PrebuiltRelease  Package trusted release binaries with Azure signing and Sentry."
    Write-Output "  -Shadow           Use the separate opt-in Nightly installer name."
    Write-Output "  -Rehearsal        Test-sign only the Explorer package; never publish symbols."
    Write-Output "  -Help, -h         Show this help message."
    exit 0
}

Push-Location -Path crates/zed
$channel = Get-Content "RELEASE_CHANNEL"
$env:ZED_RELEASE_CHANNEL = $channel
$env:RELEASE_CHANNEL = $channel
Pop-Location

$appExeName = "Zed"
$appSetupName = if ($Shadow) { "Zed-cross-$Architecture" } else { "Zed-$Architecture" }
switch ($channel) {
    "stable" {
        $appId = "{{2DB0DA96-CA55-49BB-AF4F-64AF36A86712}"
        $appIconName = "app-icon"
        $appName = "Zed"
        $appMutex = "Zed-Stable-Instance-Mutex"
        $regValueName = "Zed"
        $appUserId = "ZedIndustries.Zed"
        $appShellNameShort = "&Zed"
        $explorerCommandClsid = "6a1f6b13-3b82-48a1-9e06-7bb0a6d0bffd"
    }
    "preview" {
        $appId = "{{F70E4811-D0E2-4D88-AC99-D63752799F95}"
        $appIconName = "app-icon-preview"
        $appName = "Zed Preview"
        $appMutex = "Zed-Preview-Instance-Mutex"
        $regValueName = "ZedPreview"
        $appUserId = "ZedIndustries.Zed.Preview"
        $appShellNameShort = "&Zed Preview"
        $explorerCommandClsid = "af8e85ea-fb20-4db2-93cf-56513c1ec697"
    }
    "nightly" {
        $appId = "{{1BDB21D3-14E7-433C-843C-9C97382B2FE0}"
        $appIconName = "app-icon-nightly"
        $appName = "Zed Nightly"
        $appMutex = "Zed-Nightly-Instance-Mutex"
        $regValueName = "ZedNightly"
        $appUserId = "ZedIndustries.Zed.Nightly"
        $appShellNameShort = "&Zed Nightly"
        $explorerCommandClsid = "266f2cfe-1653-42af-b55c-fe3590c83871"
    }
    "dev" {
        $appId = "{{8357632E-24A4-4F32-BA97-E575B4D1FE5D}"
        $appIconName = "app-icon-dev"
        $appName = "Zed Dev"
        $appMutex = "Zed-Dev-Instance-Mutex"
        $regValueName = "ZedDev"
        $appUserId = "ZedIndustries.Zed.Dev"
        $appShellNameShort = "&Zed Dev"
        $explorerCommandClsid = $null
    }
    default { throw "Can't bundle installer for $channel." }
}

function CheckEnvironmentVariables {
    if(-not $env:CI) {
        return
    }

    $requiredVars = @('ZED_WORKSPACE', 'RELEASE_VERSION', 'ZED_RELEASE_CHANNEL')

    foreach ($var in $requiredVars) {
        if ([string]::IsNullOrWhiteSpace([Environment]::GetEnvironmentVariable($var))) {
            Write-Error "$var is not set"
            exit 1
        }
    }

    # On PRs from forks the signing secrets are not populated,
    # so skip code signing instead of failing, like bundle-mac does.
    $signingVars = @(
        'AZURE_TENANT_ID', 'AZURE_CLIENT_ID', 'AZURE_CLIENT_SECRET',
        'ACCOUNT_NAME', 'CERT_PROFILE_NAME', 'ENDPOINT',
        'FILE_DIGEST', 'TIMESTAMP_DIGEST', 'TIMESTAMP_SERVER'
    )

    $missingVars = @($signingVars | Where-Object { [string]::IsNullOrWhiteSpace([Environment]::GetEnvironmentVariable($_)) })
    if ($missingVars.Count -eq 0) {
        $script:canCodeSign = $true
    } else {
        Write-Host "====== WARNING ======"
        Write-Host "One or more of the following variables are missing: $($missingVars -join ', ')"
        Write-Host "This bundle will not be code signed"
        Write-Host "====== WARNING ======"
    }
}

function PrepareForBundle {
    if (Test-Path "$innoDir") {
        Remove-Item -Path "$innoDir" -Recurse -Force
    }
    New-Item -Path "$innoDir" -ItemType Directory -Force
    Copy-Item -Path "$env:ZED_WORKSPACE\crates\zed\resources\windows\*" -Destination "$innoDir" -Recurse -Force
    New-Item -Path "$innoDir\bin" -ItemType Directory -Force
    New-Item -Path "$innoDir\tools" -ItemType Directory -Force

    if (-not $prebuilt) {
        rustup target add $target
    }
}

function GenerateLicenses {
    . $PSScriptRoot/generate-licenses.ps1
}

function BuildZedAndItsFriends {
    Write-Output "Building Zed and its friends, for channel: $channel"
    # Build zed.exe, cli.exe and auto-update-helper.exe
    if (-not $prebuilt) {
        cargo --config .cargo/bundle-config.toml build --release --package zed --package cli --package auto_update_helper --target $target
    }
    Copy-Item -Path ".\$CargoOutDir\zed.exe" -Destination "$innoDir\Zed.exe" -Force
    Copy-Item -Path ".\$CargoOutDir\cli.exe" -Destination "$innoDir\cli.exe" -Force
    Copy-Item -Path ".\$CargoOutDir\auto-update-helper.exe" -Destination "$innoDir\auto_update_helper.exe" -Force
}

function Assert-ReleaseSignature([string]$Path) {
    $signature = Get-AuthenticodeSignature -LiteralPath $Path
    if ($signature.Status -ne 'Valid' -or !$signature.TimeStamperCertificate -or
        $signature.SignerCertificate.Subject -notmatch '(^|, )CN=Zed Industries Inc(,|$)') {
        throw "Missing or invalid timestamped Zed signature on $Path ($($signature.Status))"
    }
}

function BuildRemoteServer {
    Write-Output "Building remote_server for $target"
    if (-not $prebuilt) {
        cargo --config .cargo/bundle-config.toml build --release --package remote_server --target $target
    }

    # SSH clients expect remote_server.exe inside the archive.
    Copy-Item -Path ".\$CargoOutDir\remote-server.exe" -Destination "$innoDir\remote_server.exe" -Force
    $remoteServerSrc = (Resolve-Path "$innoDir\remote_server.exe").Path

    if ($canCodeSign) {
        Write-Output "Code signing remote_server.exe"
        & "$innoDir\sign.ps1" $remoteServerSrc
        if ($PrebuiltRelease) { Assert-ReleaseSignature $remoteServerSrc }
    }

    $remoteServerDst = "$env:ZED_WORKSPACE\target\zed-remote-server-windows-$Architecture.zip"
    Write-Output "Compressing remote_server to $remoteServerDst"
    Compress-Archive -Path $remoteServerSrc -DestinationPath $remoteServerDst -Force
    Remove-Item -Path $remoteServerSrc -Force

    Write-Output "Remote server compressed successfully"
}

function ZipZedAndItsFriendsDebug {
    $items = @(
        ".\$CargoOutDir\zed.pdb",
        ".\$CargoOutDir\cli.pdb",
        ".\$CargoOutDir\auto_update_helper.pdb",
        ".\$CargoOutDir\remote_server.pdb"
    )
    if ($explorerCommandClsid) {
        $items += ".\$CargoOutDir\explorer_command.pdb"
    }

    Compress-Archive -Path $items -DestinationPath ".\$CargoOutDir\zed-$env:RELEASE_VERSION-$env:ZED_RELEASE_CHANNEL.dbg.zip" -Force
}


function UploadToSentry {
    if (-not (Get-Command "sentry-cli" -ErrorAction SilentlyContinue)) {
        Write-Output "sentry-cli not found. skipping sentry upload."
        Write-Output "install with: 'winget install -e --id=Sentry.sentry-cli'"
        return
    }
    if ([string]::IsNullOrWhiteSpace($env:SENTRY_AUTH_TOKEN)) {
        Write-Output "missing SENTRY_AUTH_TOKEN. skipping sentry upload."
        return
    }
    Write-Output "Uploading zed debug symbols to sentry..."
    for ($i = 1; $i -le 3; $i++) {
        try {
            sentry-cli debug-files upload --include-sources --wait -p zed -o zed-dev $CargoOutDir
            break
        }
        catch {
            Write-Output "Sentry upload attempt $i failed: $_"
            if ($i -eq 3) {
                Write-Output "All sentry upload attempts failed"
                throw
            }
            Start-Sleep -Seconds 2
        }
    }
}

function MakeAppx {
    New-Item -Path "$innoDir\make_appx" -ItemType Directory -Force
    New-Item -Path "$innoDir\appx" -ItemType Directory -Force
    Copy-Item -Path "$env:ZED_WORKSPACE\crates\zed\resources\$appIconName.png" -Destination "$innoDir\appx\Logo.png"

    $values = @{
        PackageName = $appUserId
        ApplicationId = $regValueName
        DisplayName = $appName
        ExplorerCommandClsid = $explorerCommandClsid
    }
    $manifest = Get-Content -Raw -LiteralPath "$innoDir\AppxManifest.xml.in"
    foreach ($key in $values.Keys) {
        $manifest = $manifest.Replace("@$key@", $values[$key])
    }
    Set-Content -LiteralPath "$innoDir\make_appx\AppxManifest.xml" -Value $manifest -Encoding utf8

    # Sparse package files resolve against the external install directory, not the archive.
    $sdk = "C:\Program Files (x86)\Windows Kits\10\bin\10.0.26100.0\x64"
    & "$sdk\makeappx.exe" pack /d "$innoDir\make_appx" /p "$innoDir\appx\Zed.appx" /nv
    if ($Rehearsal) {
        # Windows requires the certificate subject to match the sparse package publisher.
        $certificate = New-SelfSignedCertificate -Type CodeSigningCert -Subject ([xml]$manifest).Package.Identity.Publisher `
            -CertStoreLocation Cert:\CurrentUser\My -KeyExportPolicy NonExportable -NotAfter (Get-Date).AddDays(1)
        try {
            & "$sdk\signtool.exe" sign /fd SHA256 /sha1 $certificate.Thumbprint "$innoDir\appx\Zed.appx"
            Export-Certificate -Cert $certificate -FilePath "$env:ZED_WORKSPACE\target\test-appx.cer" | Out-Null
        } finally {
            Remove-Item "Cert:\CurrentUser\My\$($certificate.Thumbprint)" -DeleteKey
        }
    }
}

function SignZedAndItsFriends {
    if (-not $canCodeSign) {
        return
    }

    $files = "$innoDir\Zed.exe,$innoDir\cli.exe,$innoDir\auto_update_helper.exe"
    if ($explorerCommandClsid) {
        $files += ",$innoDir\appx\explorer_command.dll,$innoDir\appx\Zed.appx"
    }
    & "$innoDir\sign.ps1" $files
    if ($PrebuiltRelease) {
        foreach ($file in $files.Split(',')) { Assert-ReleaseSignature $file }
    }
}

function DownloadConpty {
    $url = "https://github.com/microsoft/terminal/releases/download/v1.25.3131.0/Microsoft.Windows.Console.ConPTY.1.25.261109001.nupkg"
    $zipPath = ".\Microsoft.Windows.Console.ConPTY.1.25.261109001.nupkg"
    Invoke-WebRequest -Uri $url -OutFile $zipPath
    if ((Get-FileHash $zipPath).Hash -ne '2d4f846e9b59ab85977d4d15022c696b36e5400f6320608be1c75d3d0195fee7') {
        throw 'ConPTY package checksum mismatch'
    }
    Expand-Archive -Path $zipPath -DestinationPath ".\conpty" -Force
}

function CollectFiles {
    Move-Item -Path "$innoDir\cli.exe" -Destination "$innoDir\bin\zed.exe" -Force
    Move-Item -Path "$innoDir\zed.sh" -Destination "$innoDir\bin\zed" -Force
    Move-Item -Path "$innoDir\auto_update_helper.exe" -Destination "$innoDir\tools\auto_update_helper.exe" -Force
    if($Architecture -eq "aarch64") {
        New-Item -Type Directory -Path "$innoDir\arm64" -Force
        Move-Item -Path ".\conpty\build\native\runtimes\arm64\OpenConsole.exe" -Destination "$innoDir\arm64\OpenConsole.exe" -Force
        Move-Item -Path ".\conpty\runtimes\win-arm64\native\conpty.dll" -Destination "$innoDir\conpty.dll" -Force
    }
    else {
        New-Item -Type Directory -Path "$innoDir\x64" -Force
        New-Item -Type Directory -Path "$innoDir\arm64" -Force
        Move-Item -Path ".\conpty\build\native\runtimes\x64\OpenConsole.exe" -Destination "$innoDir\x64\OpenConsole.exe" -Force
        Move-Item -Path ".\conpty\build\native\runtimes\arm64\OpenConsole.exe" -Destination "$innoDir\arm64\OpenConsole.exe" -Force
        Move-Item -Path ".\conpty\runtimes\win-x64\native\conpty.dll" -Destination "$innoDir\conpty.dll" -Force
    }
}

function BuildInstaller {
    $issFilePath = "$innoDir\zed.iss"

    # Windows runner 2022 default has iscc in PATH, https://github.com/actions/runner-images/blob/main/images/windows/Windows2022-Readme.md
    # Currently, we are using Windows 2022 runner.
    # Windows runner 2025 doesn't have iscc in PATH for now, https://github.com/actions/runner-images/issues/11228
    $innoSetupPath = "C:\Program Files (x86)\Inno Setup 6\ISCC.exe"

    $definitions = @{
        "AppId"          = $appId
        "AppIconName"    = $appIconName
        "OutputDir"      = "$env:ZED_WORKSPACE\target"
        "AppSetupName"   = $appSetupName
        "AppName"        = $appName
        "AppDisplayName" = $appName
        "RegValueName"   = $regValueName
        "AppMutex"       = $appMutex
        "AppExeName"     = $appExeName
        "ResourcesDir"   = "$innoDir"
        "ShellNameShort" = $appShellNameShort
        "AppUserId"      = $appUserId
        "Version"        = "$env:RELEASE_VERSION"
        "SourceDir"      = "$env:ZED_WORKSPACE"
    }

    $defs = @()
    if ($explorerCommandClsid) {
        $defs += "/dWithExplorerExtension"
    }
    foreach ($key in $definitions.Keys) {
        $defs += "/d$key=`"$($definitions[$key])`""
    }

    $innoArgs = @($issFilePath) + $defs
    if($canCodeSign) {
        # Checked by zed.iss to decide whether to sign the installer.
        $env:ZED_SIGN_BUNDLE = "1"
        $signTool = "powershell.exe -ExecutionPolicy Bypass -File $innoDir\sign.ps1 `$f"
        $innoArgs += "/sDefaultsign=`"$signTool`""
    }

    # Execute Inno Setup
    Write-Host "🚀 Running Inno Setup: $innoSetupPath $innoArgs"
    $process = Start-Process -FilePath $innoSetupPath -ArgumentList $innoArgs -NoNewWindow -Wait -PassThru

    if ($process.ExitCode -eq 0) {
        Write-Host "✅ Inno Setup successfully compiled the installer"
        Write-Output "SETUP_PATH=target/$appSetupName.exe" >> $env:GITHUB_ENV
        $script:buildSuccess = $true
    }
    else {
        Write-Host "❌ Inno Setup failed: $($process.ExitCode)"
        $script:buildSuccess = $false
    }
}

function Assert-ReleaseSource {
    if ($channel -eq 'nightly') {
        $ref = 'refs/heads/main'
        $workflow = 'release_nightly.yml'
        if ($env:GITHUB_EVENT_NAME -notin @('workflow_dispatch', 'schedule')) {
            throw 'Expected a scheduled or manual Nightly run'
        }
    } else {
        if ($Shadow -or $env:GITHUB_EVENT_NAME -ne 'push' -or $env:GITHUB_REF_PROTECTED -ne 'true') {
            throw 'Expected a protected release tag push'
        }
        $ref = "refs/tags/v$env:RELEASE_VERSION"
        if ($channel -eq 'preview') { $ref += '-pre' }
        $workflow = 'release.yml'
    }
    if ($env:GITHUB_REF -cne $ref -or
        $env:GITHUB_WORKFLOW_REF -cne "zed-industries/zed/.github/workflows/$workflow@$ref" -or
        $env:GITHUB_SHA -cnotmatch '^[0-9a-f]{40}$' -or $env:GITHUB_RUN_NUMBER -notmatch '^\d+$' -or
        (git rev-parse HEAD) -cne $env:GITHUB_SHA) {
        throw "Expected a trusted $channel build from $ref"
    }
}

if ($prebuilt) {
    if ($PrebuiltDev -ne ($channel -eq 'dev') -or $env:ZED_SIGN_BUNDLE) {
        throw "Unexpected prebuilt packaging environment for $channel"
    }
    $env:ZED_WORKSPACE = (Resolve-Path "$PSScriptRoot/..").Path
    $env:RELEASE_VERSION = (Get-Content "$CargoOutDir/version.txt" -Raw).Trim()
    if ($env:RELEASE_VERSION -notmatch '^\d+\.\d+\.\d+$' -or
        !(Select-String -Quiet -Path crates/zed/Cargo.toml -Pattern ('^version = "' + [regex]::Escape($env:RELEASE_VERSION) + '"$'))) {
        throw 'Prebuilt version does not match the Zed checkout'
    }
} else {
    ParseZedWorkspace
}
$innoDir = "$env:ZED_WORKSPACE\inno\$Architecture"
$debugArchive = "$CargoOutDir\zed-$env:RELEASE_VERSION-$env:ZED_RELEASE_CHANNEL.dbg.zip"
$debugStoreKey = "$env:ZED_RELEASE_CHANNEL/zed-$env:RELEASE_VERSION-$env:ZED_RELEASE_CHANNEL.dbg.zip"

if (-not $PrebuiltDev -and -not $Rehearsal) {
    CheckEnvironmentVariables
    if ($PrebuiltRelease -and (!$canCodeSign -or [string]::IsNullOrWhiteSpace($env:SENTRY_AUTH_TOKEN) -or
        !(Get-Command sentry-cli -ErrorAction SilentlyContinue) -or !(Get-Command Invoke-TrustedSigning -ErrorAction SilentlyContinue))) {
        throw 'Prebuilt releases require Azure signing and Sentry credentials and tools'
    }
    if ($PrebuiltRelease) {
        Assert-ReleaseSource
        $expected = "$env:RELEASE_VERSION+$channel.$env:GITHUB_RUN_NUMBER.$env:GITHUB_SHA"
        if ((Get-Item "$CargoOutDir/zed.exe").VersionInfo.ProductVersion -ne $expected) {
            throw "Expected a $channel build of $expected"
        }
    }
}
PrepareForBundle
if (-not $prebuilt) {
    GenerateLicenses
}
BuildZedAndItsFriends
BuildRemoteServer
if ($explorerCommandClsid) {
    if (-not $prebuilt) {
        cargo --config .cargo/bundle-config.toml build --release --features $channel --no-default-features --package explorer_command --target $target
    }
    MakeAppx
    Copy-Item -Path ".\$CargoOutDir\explorer_command.dll" -Destination "$innoDir\appx\explorer_command.dll" -Force
}
SignZedAndItsFriends
if (-not $PrebuiltDev) {
    ZipZedAndItsFriendsDebug
}
DownloadConpty
CollectFiles
BuildInstaller

if ($PrebuiltRelease) {
    if (!$buildSuccess) { throw 'Release installer assembly failed' }
    Assert-ReleaseSignature "$env:ZED_WORKSPACE\target\$appSetupName.exe"
}
if($env:CI -and -not $PrebuiltDev -and -not $Rehearsal) {
    UploadToSentry
}

if ($buildSuccess) {
    Write-Output "Build successful"
    if ($Install) {
        Write-Output "Installing Zed..."
        Start-Process -FilePath "$env:ZED_WORKSPACE/target/ZedEditorUserSetup-x64-$env:RELEASE_VERSION.exe"
    }
    exit 0
}
else {
    Write-Output "Build failed"
    exit 1
}
