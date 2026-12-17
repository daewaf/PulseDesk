# Run on Windows x64 with the MSVC Rust toolchain and the Windows SDK.
$ErrorActionPreference = 'Stop'
Push-Location -LiteralPath $PSScriptRoot
try {
    cargo test --locked --release
    if ($LASTEXITCODE) { throw 'Tests failed' }
    cargo build --locked --release
    if ($LASTEXITCODE) { throw 'Build failed' }
    $metadata = cargo metadata --format-version 1 --locked --no-deps | ConvertFrom-Json
    if ($LASTEXITCODE) { throw 'Cannot read Cargo target directory' }
    $binary = Join-Path $metadata.target_directory 'release\pulsedesk.exe'
    Copy-Item -LiteralPath $binary -Destination '.\PulseDesk.exe'
    Get-Item -LiteralPath '.\PulseDesk.exe' | Select-Object FullName,Length,LastWriteTime
} finally {
    Pop-Location
}
