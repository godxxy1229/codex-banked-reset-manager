<#
Runs cargo test for CI and fails unless the expected tests really ran, because
cargo test succeeds when a filter matches nothing.
Suite: default tests. Each -RequireIgnored name must be listed as ignored.
Isolated: exactly one ignored test, by full path, must pass.
#>
param(
    [Parameter(Mandatory)][ValidateSet('Suite', 'Isolated')][string] $Mode,
    [string] $TestName,
    [string[]] $RequireIgnored = @(),
    [int] $MinimumPassed = 1
)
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
