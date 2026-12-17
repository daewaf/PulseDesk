# Restore the encrypted snapshot between cases. Only child processes use the diagnostic proxy.
[CmdletBinding()]
param([ValidateSet('all','network','stream','stall')][string]$Case='all')
$ErrorActionPreference='Stop'
$base = Join-Path ([IO.Path]::GetTempPath()) 'PulseDesk-tests'
$profileRoot = Join-Path $env:LOCALAPPDATA 'PulseDesk'
$homePath = Join-Path $base 'codex-link-test\validation-desk'
$vars = 'CARGO_TARGET_DIR','CARGO_BUILD_JOBS','Path','PULSEDESK_HOME','TEST_CODEX_EXE'
$old=@{}
foreach ($name in $vars) { $old[$name]=[Environment]::GetEnvironmentVariable($name,'Process') }
Push-Location -LiteralPath (Split-Path -Parent $PSScriptRoot)
$handle=$null
try {
    $env:CARGO_BUILD_JOBS=6
    $env:CARGO_TARGET_DIR=Join-Path $base 'target'
    $env:TEST_CODEX_EXE=(Get-Command codex.exe).Source
    $env:PULSEDESK_HOME=$homePath
    $null=New-Item -ItemType Directory -Force -Path $homePath
    foreach ($dir in $homePath,(Split-Path -Parent $homePath)) {
        if ((Get-Item -LiteralPath $dir).Attributes -band [IO.FileAttributes]::ReparsePoint) {throw "Unexpected redirect: $dir"}
    }
    $handle=[IO.File]::Open((Join-Path $homePath 'testing.lock'), 'OpenOrCreate', 'ReadWrite', 'None')
    $cases=[ordered]@{network='codex_network_failover';stream='codex_stream_replay';stall='codex_stream_stall'}
    foreach ($item in $cases.GetEnumerator()) {
        if ($Case -ne 'all' -and $Case -ne $item.Key) { continue }
        $owned = @()
        try {
            foreach($file in 'profiles.dpapi','last.json'){
                $inputFile=Join-Path $profileRoot $file
                $outFile=Join-Path $homePath $file
                if ($file -eq 'last.json' -and !(Test-Path -LiteralPath $inputFile)) {continue}
                [IO.File]::Copy($inputFile,$outFile,$false)
                $owned+=$outFile
            }
            cargo test --locked --release $item.Value -- --ignored --nocapture --test-threads=1
            if ($LASTEXITCODE) {throw "Diagnostic failed: $($item.Key)"}
        } finally {
            foreach ($copy in $owned) {
                if ((Split-Path -Parent $copy) -eq $homePath -and (Test-Path -LiteralPath $copy -PathType Leaf)) {
                    Remove-Item -LiteralPath $copy
                }
            }
        }
    }
} finally {
    if ($null -ne $handle) { $handle.Dispose() }
    Pop-Location
    foreach ($name in $vars) {[Environment]::SetEnvironmentVariable($name,$old[$name],'Process')}
}
