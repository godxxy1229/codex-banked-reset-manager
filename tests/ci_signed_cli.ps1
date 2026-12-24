# Run native discovery, WinVerifyTrust, --version and schema generation on a
# pinned npm build, with no account, installed app, task or live RPC involved.
[CmdletBinding()]
param(
    [Parameter(Mandatory)][ValidateSet('x64','arm64')][string]$Architecture,
    [string]$Executable = 'dist\CodexResetManager-x64.exe',
    [switch]$InspectOnly
)
$ErrorActionPreference = 'Stop'
$version = '0.178.0'
$integrity = @{
    x64 = '/U9I4O4fMDw6NHxvFhgtWnE0LVnQHIOz/dE8ktVFCH/K6dE/3AeDTa2/02KJ9/Itle7zxIyTjYepypJJmLnzAg=='
    arm64 = 'Jjm78BUZa0emHO1MzFsmj/8M+rsmyUWcBvBJwILosu0CIqCZ894YyxEAI7Z/8a7Eebd1RgUgLJ8yNPoKOhfxCA=='
}
$hostArch = [Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString()
if (!$InspectOnly -and $hostArch -ne $Architecture) { throw "Expected $Architecture Windows, found $hostArch" }
if ($InspectOnly -and $env:GITHUB_ACTIONS) { throw 'CI requires schema execution' }
$exe = (Resolve-Path -LiteralPath $Executable).Path
$expected = (Get-Content -LiteralPath (Join-Path (Split-Path $exe) 'SHA256SUMS.txt') -Raw).Trim()
$sha = (Get-FileHash -LiteralPath $exe).Hash.ToLowerInvariant()
if ($expected -cne "$sha  $(Split-Path $exe -Leaf)") { throw 'Manager checksum mismatch' }
$temp = (Get-Item -LiteralPath ([IO.Path]::GetTempPath())).FullName
$name = "codex-reset-cli-$([guid]::NewGuid().ToString('N'))"
$root = Join-Path $temp $name
$null = New-Item -ItemType Directory -Path $root
try {
    $tgz = Join-Path $root 'platform.tgz'
    $platformVersion = "$version-win32-$Architecture"
    $url = "https://registry.npmjs.org/@openai/codex/-/codex-$platformVersion.tgz"
    Invoke-WebRequest -Uri $url -OutFile $tgz -MaximumRetryCount 2 -TimeoutSec 120
    $actual = (Get-FileHash -LiteralPath $tgz -Algorithm SHA512).Hash
    if ([Convert]::ToBase64String([Convert]::FromHexString($actual)) -cne $integrity[$Architecture]) {
        throw 'Unexpected npm archive digest'
    }
    $triple = if ($Architecture -eq 'arm64') { 'aarch64' } else { 'x86_64' }
    $package = Join-Path $root 'roaming\npm\node_modules\@openai\codex'
    $vendor = Join-Path $package "node_modules\@openai\codex-win32-$Architecture"
    $null = New-Item -ItemType Directory -Path $vendor -Force
    @{name='@openai/codex'; version=$version} | ConvertTo-Json | Set-Content (Join-Path $package 'package.json') -Encoding utf8NoBOM
    $bin = "vendor/$triple-pc-windows-msvc/bin/codex.exe"
    & tar.exe -xf $tgz -C $vendor --strip-components 1 package/package.json "package/$bin"
    if ($LASTEXITCODE) { throw 'Platform package extraction failed' }
    $cli = Join-Path $vendor $bin
    $stream = [IO.BinaryReader]::new([IO.File]::OpenRead($cli))
    try {
        $stream.BaseStream.Position = 0x3c
        $stream.BaseStream.Position = $stream.ReadUInt32()
        $machine = if ($Architecture -eq 'arm64') { 0xaa64 } else { 0x8664 }
        if ($stream.ReadUInt32() -ne 0x4550 -or $stream.ReadUInt16() -ne $machine) { throw 'Wrong CLI PE architecture' }
    } finally { $stream.Dispose() }
    $sig = Get-AuthenticodeSignature -LiteralPath $cli
    if ($sig.Status -ne 'Valid' -or $sig.SignerCertificate.GetNameInfo('SimpleName',$false) -notin 'OpenAI OpCo, LLC','OpenAI, L.L.C.') {
        throw "Invalid OpenAI CLI signature ($($sig.Status))"
    }
    "Verified $platformVersion npm integrity, PE machine and publisher"
    if ($InspectOnly) { return }
    $start = [Diagnostics.ProcessStartInfo]::new($exe,'check-cli')
    $start.UseShellExecute = $false
    $start.CreateNoWindow = $true
    $start.RedirectStandardOutput = $true
    $start.WorkingDirectory = $root
    foreach ($item in @{APPDATA='roaming'; LOCALAPPDATA='local'; USERPROFILE='profile'; CODEX_HOME='codex'; TEMP='temp'; TMP='temp'}.GetEnumerator()) {
        $path = Join-Path $root $item.Value
        $null = New-Item -ItemType Directory -Path $path -Force
        $start.Environment[$item.Key] = $path
    }
    $process = [Diagnostics.Process]::Start($start)
    try {
        if (!$process.WaitForExit(120000)) { $process.Kill($true); throw 'CLI check timed out' }
        $result = $process.StandardOutput.ReadToEnd() | ConvertFrom-Json
        if ($process.ExitCode -or $result.status -ne 'ok' -or $result.cli -ne "codex-cli $version" -or $result.contract -ne 'exact-credit-v1') {
            throw "Signed CLI check failed ($($result.error))"
        }
    } finally { $process.Dispose() }
    if (Test-Path -LiteralPath "$root\local\CodexResetCredit") { throw 'Unexpected installation' }
    "Verified manager CLI discovery, version and reset schema on $hostArch"
} finally {
    $dir = Get-Item -LiteralPath $root
    if ($dir.LinkType -or $dir.Parent.FullName -ne $temp.TrimEnd('\') -or $dir.Name -ne $name) {
        throw 'Unexpected fixture directory'
    }
    Remove-Item -LiteralPath $dir.FullName -Recurse -Force
}
