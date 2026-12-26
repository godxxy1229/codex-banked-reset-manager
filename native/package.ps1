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
    # Resolve the artifact emitted by this build, including a configured target-dir.
    $artifacts = @(& cargo build --release --locked --target x86_64-pc-windows-msvc `
        --bin codex-reset-manager --message-format=json-render-diagnostics |
        ForEach-Object { ConvertFrom-Json -InputObject $_ } |
        Where-Object { $_.reason -eq 'compiler-artifact' -and
            $_.target.name -ceq 'codex-reset-manager' -and $_.target.kind -contains 'bin' -and
            !$_.profile.test -and $_.executable })
    if ($LASTEXITCODE) { throw 'Build failed' }
    if ($artifacts.Count -ne 1) { throw 'Expected one manager executable from Cargo' }
    $source = $artifacts[0].executable
    $metadata = & cargo metadata --format-version 1 --no-deps --locked | ConvertFrom-Json
    if ($LASTEXITCODE) { throw 'Cargo package lookup failed' }
    $pkg = @($metadata.packages | Where-Object { $_.id -ceq $artifacts[0].package_id })
    if ($pkg.Count -ne 1) { throw 'Cannot identify the built manager package' }
    $bytes = [IO.File]::ReadAllBytes((Resolve-Path -LiteralPath $source))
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
    $built = (Get-FileHash -LiteralPath $source -Algorithm SHA256).Hash
    Copy-Item -LiteralPath $source -Destination "dist\$name"
    $sha = (Get-FileHash -LiteralPath "dist\$name" -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($built -ine $sha) { throw 'Packaged file differs from the build output' }
    $version = & ".\dist\$name" --version | ConvertFrom-Json
    if ($LASTEXITCODE -or $version.version -cne $pkg[0].version) {
        throw 'Packaged version differs from the Cargo package'
    }
    Set-Content -LiteralPath 'dist\SHA256SUMS.txt' -Encoding ascii -Value "$sha  $name"
    "Built $name ($($bytes.Length) bytes) SHA256: $sha"
} finally {
    $env:CARGO_ENCODED_RUSTFLAGS = $previous
    Pop-Location
}
