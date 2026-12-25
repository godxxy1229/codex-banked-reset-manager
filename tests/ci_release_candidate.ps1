# Read only the package downloaded by ID after every platform job passed.
$ErrorActionPreference = 'Stop'
$exe = 'CodexResetManager-x64.exe'
$sums = 'SHA256SUMS.txt'
$id = $env:ARTIFACT_ID
$name = "windows-x64-$env:GITHUB_SHA"
if ($id -cnotmatch '^[1-9][0-9]*$' -or $env:GITHUB_SHA -cnotmatch '^[a-f0-9]{40}$' -or
    $env:ARTIFACT_URL -cne "$env:GITHUB_SERVER_URL/$env:GITHUB_REPOSITORY/actions/runs/$env:GITHUB_RUN_ID/artifacts/$id") {
    throw 'Missing or mismatched package identity'
}
$entries = @(Get-ChildItem -LiteralPath dist -Force)
if ($entries.Count -ne 2 -or $entries.Name -cnotcontains $exe -or $entries.Name -cnotcontains $sums) {
    throw 'Unexpected package contents'
}
$sha = (Get-FileHash -LiteralPath "dist/$exe" -Algorithm SHA256).Hash.ToLowerInvariant()
$listed = Get-Content -LiteralPath "dist/$sums" -Raw
if ($sha -cne $env:EXE_SHA256 -or $listed.TrimEnd("`r", "`n") -cne "$sha  $exe") {
    throw 'Package checksum mismatch'
}
@(
    '### Verified release candidate'
    "[$name]($env:ARTIFACT_URL) (artifact ID $id)"
    ''
    "- Commit $env:GITHUB_SHA"
    "- $exe SHA256 $sha"
    "- $sums"
) >> $env:GITHUB_STEP_SUMMARY
@("artifact-id=$id", "artifact-name=$name", "sha256=$sha") >> $env:GITHUB_OUTPUT
