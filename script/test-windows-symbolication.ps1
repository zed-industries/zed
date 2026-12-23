param([Parameter(Mandatory)][string]$Editor)

$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true
if ($env:SMOKE_RUNNER -ne 'github-hosted' -or $env:RUNNER_OS -ne 'Windows') {
    throw 'Run only on a disposable Windows rehearsal VM'
}

$release = 'https://github.com/getsentry/symbolicator/releases/download/26.12.2'
$tools = @{
    symsorter = '3a07a03cdc7968df4ccc5027f8e84cd59db732f12433b1f1c179c0613e3b0a3d'
    symbolicli = '05b2c8aa42052c087794a4fe9cadb7b03d757bcbf0a47e06273bc10433a27746'
}
foreach ($tool in $tools.Keys) {
    $path = "$env:RUNNER_TEMP\$tool.exe"
    Invoke-WebRequest "$release/$tool-Windows-x86_64.exe" -OutFile $path -MaximumRetryCount 3
    if ((Get-FileHash $path).Hash -ne $tools[$tool]) { throw "Unexpected hash for $tool" }
}

# The crash handler runs as a separate process using the default logs directory.
# Do not restart Zed after the panic: it processes previous dumps at startup.
$logs = "$env:LOCALAPPDATA\Zed\logs"
if (Test-Path "$logs\*.dmp") { throw 'Unexpected pre-existing minidump' }
$process = Start-Process $Editor -Environment @{ ZED_WINDOWS_CRASH_REHEARSAL = '1' } -PassThru
if (!$process.WaitForExit(60000) -or $process.ExitCode -eq 0) {
    throw 'Installed Zed did not crash as expected'
}
$dumps = @(Get-ChildItem $logs -Filter '*.dmp')
if ($dumps.Count -ne 1) { throw "Expected one minidump, got $($dumps.Count)" }
$metadata = Get-Content "$logs\$($dumps[0].BaseName).json" -Raw | ConvertFrom-Json
if ($metadata.minidump_error -or $metadata.panic.message -ne 'Windows symbolication rehearsal') {
    throw "Unexpected crash: $($metadata.panic.span) $($metadata.minidump_error)"
}

$dump = "$env:RUNNER_TEMP\rehearsal.dmp"
$symbols = "$env:RUNNER_TEMP\local-symbols"
zstd -d $dumps[0].FullName -o $dump
& "$env:RUNNER_TEMP\symsorter.exe" -o $symbols $Editor "$env:GITHUB_WORKSPACE\symbols\zed.pdb"
$report = & "$env:RUNNER_TEMP\symbolicli.exe" --offline --symbols $symbols $dump | ConvertFrom-Json
$thread = $report.stacktraces | Where-Object is_requesting
$source = "$env:GITHUB_WORKSPACE\crates\crashes\src\crashes.rs"
$line = (Select-String -Path $source -SimpleMatch 'panic!("Windows symbolication rehearsal")').LineNumber
$frame = $thread.frames | Where-Object {
    $_.status -eq 'symbolicated' -and $_.package -like '*\Zed.exe' -and
    $_.function -match 'crashes::panic_for_windows_rehearsal' -and
    $_.abs_path -match 'crates[\\/]crashes[\\/]src[\\/]crashes\.rs$' -and $_.lineno -eq $line
}
if (!$report.crashed -or !$line -or !$frame) {
    $thread.frames | Select-Object -First 20 status, function, filename, lineno, trust | Format-Table
    throw "Missing rehearsal frame at crashes.rs:$line on the crashing thread"
}
Write-Host "Symbolicated $($frame.function) at $($frame.abs_path):$($frame.lineno)"
