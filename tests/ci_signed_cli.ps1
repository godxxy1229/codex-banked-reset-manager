# Run native discovery, WinVerifyTrust, --version, schema and initialization on
# a pinned npm build. The only live messages are initialize and initialized.
# -Version All checks each pin in a fresh profile. -Offline only reads the
# Windows npm content cache and fails if the requested archive is missing.
# Windows 11 ARM64 CI sets CODEX_RESET_TEST_X64_ON_ARM64=1 to repeat the
# requested ARM64 versions with x64 packages under emulation.
[CmdletBinding()]
param(
    [Parameter(Mandatory)][ValidateSet('x64','arm64')][string]$Architecture,
    [string]$Executable = 'dist\CodexResetManager-x64.exe',
    [ValidateSet('0.178.0','0.144.1','0.180.0','All')][string]$Version = '0.178.0',
    [switch]$Offline,
    [switch]$InspectOnly
)
$ErrorActionPreference = 'Stop'
$Architecture = $Architecture.ToLowerInvariant()
# SHA-512 from @openai/codex/<version>-win32-<architecture> dist.integrity.
# Keep the release baseline first and never resolve a moving npm tag in CI.
$integrity = [ordered]@{
    '0.178.0' = @{
        x64 = '/U9I4O4fMDw6NHxvFhgtWnE0LVnQHIOz/dE8ktVFCH/K6dE/3AeDTa2/02KJ9/Itle7zxIyTjYepypJJmLnzAg=='
        arm64 = 'Jjm78BUZa0emHO1MzFsmj/8M+rsmyUWcBvBJwILosu0CIqCZ894YyxEAI7Z/8a7Eebd1RgUgLJ8yNPoKOhfxCA=='
    }
    '0.144.1' = @{
        x64 = 'qv2HOp6v/nVP31p5I5GxYyL0wa79PMzim1+W9CKSV0UldjFV9AMbualA8PeXcYhbvvh9Y1UASXxwjuQdlyfAvw=='
        arm64 = 'L4aDVEh9o1u7WYoxpSyv3un9Bz26YZYocOFqE2oHdEQDL2s6/LdtutLQc3oUZruLlEbkNsjSU0HI1OKsP0+Ctg=='
    }
    '0.180.0' = @{
        x64 = 'd2lvL89PG2IqUOoF66EeGOUP9swhXcXDrjcEUqf0oEwa6jUWbGGpi6pnZWugr4UsqsHNcPgMlA5JnHINRH6g0Q=='
        arm64 = 'Xgm/yL/aXoyP3AGMPKCGf7n0MK6svAjEr9KZCjodbGnhESTLEpxgw13Qotc4swycbqmRVLOTMvArq/jrVOFbcw=='
    }
}
function Get-CliArchitectures([string]$HostArch, [bool]$Windows11, [string]$Requested, [bool]$IncludeX64) {
    $emulation = $HostArch -eq 'Arm64' -and $Windows11
    if ($HostArch -ne $Requested -and !($emulation -and $Requested -eq 'x64')) {
        throw "Cannot run $Requested CLI on $HostArch Windows"
    }
    if ($IncludeX64) {
        if (!$emulation -or $Requested -ne 'arm64') { throw 'Both CLI builds require Windows 11 ARM64' }
        return 'arm64', 'x64'
    }
    $Requested
}

# On Windows ARM64 the emulated image can remain locked briefly after exit.
# Retry only this temporary file, never the CLI checks or the whole directory.
function Remove-TestCliImage([string]$Path) {
    $delays = @(100, 200, 400, 800, 1600, 3200)
    for ($i = 0; ; $i++) {
        try {
            Remove-Item -LiteralPath $Path -ErrorAction Stop
            return
        } catch [System.IO.IOException], [System.UnauthorizedAccessException] {
            if ($i -ge $delays.Count) { throw }
            Start-Sleep -Milliseconds $delays[$i]
        }
    }
}

function Confirm-CliContract($Result, [int]$ExitCode, [string]$CliVersion, [string]$Publisher, [string]$PlatformVersion, [string]$CliPath) {
    $expected = @{status='ok'; cli="codex-cli $CliVersion"; publisher=$Publisher; contract='exact-credit-v1'}
    if ($ExitCode -or $Result -isnot [Collections.IDictionary] -or $Result.Count -ne $expected.Count -or
        $expected.Keys.Where({ ![object]::Equals($Result[$_], $expected[$_]) })) {
        throw "Signed CLI check failed for $PlatformVersion ($($Result.error))"
    }
    $report = @(& python -I -B "$PSScriptRoot/ci_cli_contract.py" $CliPath $PlatformVersion 2>&1)
    if ($LASTEXITCODE -or $report.Count -ne 1 -or $report[0] -cne "CLI_OK $PlatformVersion initialized empty single") {
        throw "CLI contract failed for $PlatformVersion ($report)"
    }
    $report
}

$hostArch = [Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString()
if ($InspectOnly -and $env:GITHUB_ACTIONS) { throw 'CI requires schema execution' }
$architectures = if ($InspectOnly) {
    $Architecture
} else {
    Get-CliArchitectures $hostArch ([OperatingSystem]::IsWindowsVersionAtLeast(10, 0, 22000)) `
        $Architecture ($env:CODEX_RESET_TEST_X64_ON_ARM64 -eq '1')
}
$exe = (Resolve-Path -LiteralPath $Executable).Path
$expected = (Get-Content -LiteralPath (Join-Path (Split-Path $exe) 'SHA256SUMS.txt') -Raw).Trim()
$sha = (Get-FileHash -LiteralPath $exe).Hash.ToLowerInvariant()
if ($expected -cne "$sha  $(Split-Path $exe -Leaf)") { throw 'Manager checksum mismatch' }

function Test-SignedCli([string]$CliVersion, [string]$Root, [string]$Architecture) {
    $platformVersion = "$CliVersion-win32-$Architecture"
    $digest = [Convert]::ToHexString([Convert]::FromBase64String($integrity[$CliVersion][$Architecture]))
    $tgz = Join-Path $Root 'platform.tgz'
    if ($Offline) {
        $cache = Join-Path $env:LOCALAPPDATA 'npm-cache\_cacache\content-v2\sha512'
        $key = $digest.ToLowerInvariant()
        $source = Join-Path $cache $key.Substring(0,2) $key.Substring(2,2) $key.Substring(4)
        if (!(Test-Path -LiteralPath $source -PathType Leaf)) { throw "Not in npm cache: $platformVersion" }
        Copy-Item -LiteralPath $source -Destination $tgz
    } else {
        $url = "https://registry.npmjs.org/@openai/codex/-/codex-$platformVersion.tgz"
        Invoke-WebRequest -Uri $url -OutFile $tgz -MaximumRetryCount 2 -TimeoutSec 120
    }
    if ((Get-FileHash -LiteralPath $tgz -Algorithm SHA512).Hash -cne $digest) {
        throw "Unexpected npm archive digest for $platformVersion"
    }
    $triple = if ($Architecture -eq 'arm64') { 'aarch64' } else { 'x86_64' }
    $package = Join-Path $Root 'roaming\npm\node_modules\@openai\codex'
    $vendor = Join-Path $package "node_modules\@openai\codex-win32-$Architecture"
    $null = New-Item -ItemType Directory -Path $vendor -Force
    @{name='@openai/codex'; version=$CliVersion} | ConvertTo-Json | Set-Content (Join-Path $package 'package.json') -Encoding utf8NoBOM
    $bin = "vendor/$triple-pc-windows-msvc/bin/codex.exe"
    & tar.exe -xf $tgz -C $vendor --strip-components 1 package/package.json "package/$bin"
    if ($LASTEXITCODE) { throw 'Platform package extraction failed' }
    $manifest = Get-Content -LiteralPath (Join-Path $vendor 'package.json') -Raw | ConvertFrom-Json
    if ($manifest.name -cne '@openai/codex' -or $manifest.version -cne $platformVersion) {
        throw "Wrong npm package for $platformVersion"
    }
    $cli = Join-Path $vendor $bin
    $stream = [IO.BinaryReader]::new([IO.File]::OpenRead($cli))
    try {
        $stream.BaseStream.Position = 0x3c
        $stream.BaseStream.Position = $stream.ReadUInt32()
        $machine = if ($Architecture -eq 'arm64') { 0xaa64 } else { 0x8664 }
        if ($stream.ReadUInt32() -ne 0x4550 -or $stream.ReadUInt16() -ne $machine) { throw 'Wrong CLI PE architecture' }
    } finally { $stream.Dispose() }
    $sig = Get-AuthenticodeSignature -LiteralPath $cli
    $publisher = $sig.SignerCertificate?.GetNameInfo('SimpleName',$false)
    if ($sig.Status -ne 'Valid' -or $publisher -cnotin 'OpenAI OpCo, LLC','OpenAI, L.L.C.') {
        throw "Invalid OpenAI CLI signature ($($sig.Status))"
    }
    "Verified $platformVersion npm integrity, PE machine and publisher"
    if ($InspectOnly) { return }
    Test-CliProfile $Root $CliVersion $publisher $platformVersion $cli
    if ($CliVersion -eq '0.178.0' -and $cli.Length -lt 260) {
        # Run the same already verified package past MAX_PATH. No signing
        # exceptions or changes to the system's long-path policy.
        $longRoot = Join-Path $Root ('p' * (269 - $cli.Length))
        $longPackage = Join-Path $longRoot 'roaming\npm\node_modules\@openai\codex'
        $longVendor = Join-Path $longPackage "node_modules\@openai\codex-win32-$Architecture"
        $longCli = Join-Path $longVendor $bin
        if ($longCli.Length -ne 270) { throw 'Long-path fixture length changed' }
        $null = New-Item -ItemType Directory -Path (Split-Path $longCli -Parent) -Force
        Copy-Item -LiteralPath (Join-Path $package 'package.json') -Destination $longPackage
        Copy-Item -LiteralPath (Join-Path $vendor 'package.json') -Destination $longVendor
        Copy-Item -LiteralPath $cli -Destination $longCli
        Test-CliProfile $longRoot $CliVersion $publisher "$platformVersion (270 UTF-16 units)" $longCli
        Remove-TestCliImage $longCli
    }
    Remove-TestCliImage $cli
}

function Test-CliProfile([string]$Root, [string]$CliVersion, [string]$Publisher, [string]$PlatformVersion, [string]$CliPath) {
    $start = [Diagnostics.ProcessStartInfo]::new($exe,'check-cli')
    $start.UseShellExecute = $false
    $start.CreateNoWindow = $true
    $start.RedirectStandardOutput = $true
    $start.WorkingDirectory = $Root
    # Do not pass API keys, login state or the user's PATH to check-cli.
    $start.Environment.Clear()
    $start.Environment['SystemRoot'] = $env:SystemRoot
    $start.Environment['WINDIR'] = $env:SystemRoot
    $start.Environment['PATH'] = Join-Path $env:SystemRoot 'System32'
    foreach ($item in @{APPDATA='roaming'; LOCALAPPDATA='local'; USERPROFILE='profile'; CODEX_HOME='codex'; TEMP='temp'; TMP='temp'}.GetEnumerator()) {
        $path = Join-Path $Root $item.Value
        $null = New-Item -ItemType Directory -Path $path -Force
        $start.Environment[$item.Key] = $path
    }
    $process = [Diagnostics.Process]::Start($start)
    try {
        if (!$process.WaitForExit(120000)) { $process.Kill($true); $process.WaitForExit(); throw 'CLI check timed out' }
        $result = $process.StandardOutput.ReadToEnd() | ConvertFrom-Json -AsHashtable -NoEnumerate
        Confirm-CliContract $result $process.ExitCode $CliVersion $Publisher $PlatformVersion $CliPath
    } finally { $process.Dispose() }
    if (Test-Path -LiteralPath "$Root\local\CodexResetCredit") { throw 'Unexpected installation' }
    "Verified manager CLI discovery, version and reset schema for $platformVersion on $hostArch"
}

function Test-FreshProfile([string]$CliVersion, [string]$CliArch) {
    $name = "codex-reset-cli-$([guid]::NewGuid().ToString('N'))"
    $root = Join-Path $temp $name
    $null = New-Item -ItemType Directory -Path $root
    try {
        Test-SignedCli $CliVersion $root $CliArch
    } finally {
        $dir = Get-Item -LiteralPath $root
        if ($dir.LinkType -or $dir.Parent.FullName -ne $temp.TrimEnd('\') -or $dir.Name -ne $name) {
            throw 'Unexpected fixture directory'
        }
        Remove-Item -LiteralPath $dir.FullName -Recurse -Force
    }
}

$temp = (Get-Item -LiteralPath ([IO.Path]::GetTempPath())).FullName
$versions = if ($Version -eq 'All') { $integrity.Keys } else { $Version }
foreach ($cliArch in $architectures) {
    foreach ($itemVersion in $versions) {
        Test-FreshProfile $itemVersion $cliArch
    }
}
