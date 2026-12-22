<#
Runs cargo test for CI and fails unless the expected tests really ran, because
cargo test succeeds when a filter matches nothing.
Suite: default tests. Each -RequireIgnored name must be listed as ignored.
Isolated: exactly one ignored test, by full path, must pass.
Export: builds the test executable, runs nothing and copies it to -Destination.
#>
param(
    [Parameter(Mandatory)][ValidateSet('Suite', 'Isolated', 'Export')][string] $Mode,
    [string] $TestName,
    [string[]] $RequireIgnored = @(),
    [int] $MinimumPassed = 1,
    [string] $Destination
)
if ($Mode -eq 'Export') {
    $ErrorActionPreference = 'Stop'
    $built = @(& cargo test --locked --no-run --message-format=json | ForEach-Object { ConvertFrom-Json $_ } |
        Where-Object { $_.reason -eq 'compiler-artifact' -and $_.profile.test -and $_.executable })
    if ($LASTEXITCODE -ne 0 -or $built.Count -ne 1) {
        throw "Expected 1 test executable, got $($built.Count) (cargo exit $LASTEXITCODE)"
    }
    $null = New-Item -ItemType Directory -Force -Path (Split-Path $Destination)
    Copy-Item -LiteralPath $built[0].executable -Destination $Destination
    $sha = (Get-FileHash -LiteralPath $Destination -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($env:GITHUB_OUTPUT) { Add-Content $env:GITHUB_OUTPUT -Encoding utf8 -Value "sha256=$sha" }
    "Saved $Destination SHA256: $sha"
    exit 0
}
$ErrorActionPreference = 'Continue'
$cargoArgs = if ($Mode -eq 'Suite') { @('test', '--locked') }
             else { @('test', '--locked', '--', '--ignored', '--exact', $TestName, '--test-threads=1') }
$lines = & cargo @cargoArgs 2>&1 | ForEach-Object { "$_" }
$exit = $LASTEXITCODE
$lines | Write-Host

$passed = 0; $failed = 0
foreach ($m in [regex]::Matches(($lines -join "`n"), 'test result: \w+\. (\d+) passed; (\d+) failed')) {
    $passed += [int] $m.Groups[1].Value; $failed += [int] $m.Groups[2].Value
}
$problems = @()
$ignored = @()
if ($exit -ne 0) { $problems += "cargo test exited with $exit" }
if ($failed) { $problems += "$failed test(s) failed" }
if ($Mode -eq 'Suite') {
    if ($passed -lt $MinimumPassed) { $problems += "$passed passed, expected at least $MinimumPassed" }
    foreach ($name in $RequireIgnored) {
        if (-not ($lines -match ('^test ' + [regex]::Escape($name) + ' \.\.\. ignored'))) {
            $problems += "$name was not listed as ignored"
        }
    }
    $title = "Rust tests: $passed passed. COM checks run in separate jobs."
    $ignored = $lines -match '^test .+ \.\.\. ignored' | ForEach-Object { "- $_" }
} else {
    if (-not ($lines -match ('^test ' + [regex]::Escape($TestName) + ' \.\.\. ok'))) { $problems += "$TestName did not pass" }
    if ($passed -ne 1) { $problems += "expected exactly 1 passed test, got $passed" }
    $title = "Isolated COM test $TestName : $passed passed"
}
if ($env:GITHUB_STEP_SUMMARY) {
    Add-Content $env:GITHUB_STEP_SUMMARY -Encoding utf8 -Value (@("### $title") + @($ignored) + ($problems | ForEach-Object { "- $_" }) + '')
}
$problems | ForEach-Object { Write-Host "::error::$_" }
exit [int] [bool] $problems
