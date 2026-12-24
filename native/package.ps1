# Run from Windows PowerShell or pwsh. Produces unsigned artifacts only.
$ErrorActionPreference = 'Stop'
$previous = $env:CARGO_ENCODED_RUSTFLAGS
Push-Location (Split-Path $PSScriptRoot -Parent)
try {
    $toolchain = rustc -vV
    if ($toolchain -notcontains 'host: x86_64-pc-windows-msvc') {
        throw 'Use the x64 MSVC toolchain.'
    }
    # Ship a single EXE that also starts on Windows without the MSVC redist.
    $flags = @("-Ctarget-feature=+crt-static",
               "--remap-path-prefix=$env:USERPROFILE=/user",
               "--remap-path-prefix=$PWD=/src")
    if ($env:CARGO_HOME) { $flags += "--remap-path-prefix=$env:CARGO_HOME=/cargo" }
    $env:CARGO_ENCODED_RUSTFLAGS = $flags -join [char]31
    # An explicit target keeps host proc macros on their default runtime.
    cargo build --release --locked --target x86_64-pc-windows-msvc
    if ($LASTEXITCODE) { throw 'Build failed' }
    $source = 'target\x86_64-pc-windows-msvc\release\codex-reset-manager.exe'
    $bytes = [IO.File]::ReadAllBytes((Resolve-Path $source))
    # Both normal and delayed PE imports name the DLL in ASCII.
    if ([Text.Encoding]::ASCII.GetString($bytes) -match '(?i)(?:vcruntime|msvcp|concrt|vccorlib)\d+[\w-]*\.dll\x00') {
        throw "Unexpected dependency on a redistributable DLL: $($Matches[0])"
    }
    foreach ($enc in @([Text.Encoding]::ASCII, [Text.Encoding]::UTF8, [Text.Encoding]::Unicode)) {
        $text = $enc.GetString($bytes)
        if ($text.Contains($env:USERPROFILE) -or $text.Contains($PWD.Path)) {
            throw 'Local build path in the executable'
        }
    }
    $null = New-Item -ItemType Directory -Force -Path dist
    $name = 'CodexResetManager-x64.exe'
    Copy-Item -LiteralPath $source -Destination "dist\$name"
    $sha = (Get-FileHash -LiteralPath "dist\$name" -Algorithm SHA256).Hash.ToLowerInvariant()
    Set-Content -LiteralPath 'dist\SHA256SUMS.txt' -Encoding ascii -Value "$sha  $name"
    "Built $name ($($bytes.Length) bytes) SHA256: $sha"
} finally {
    $env:CARGO_ENCODED_RUSTFLAGS = $previous
    Pop-Location
}
