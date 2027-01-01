# Gives the build on GitHub its version: the one in Cargo.toml, or the next
# free patch number if that is released already. Needs the tags. Changes
# Cargo.toml and Cargo.lock in place, which are not committed.
$ErrorActionPreference = 'Stop'
Push-Location $PSScriptRoot
try {
    $number = { if ($_ -match '^v(\d+\.\d+\.\d+)$') { [version]$Matches[1] } }
    $toml = [IO.File]::ReadAllText("$PSScriptRoot\Cargo.toml")
    $own = [regex]'(?m)(?<=^version = ")\d+\.\d+\.\d+(?=")'
    $old = [version]$own.Match($toml).Value

    # A run that is repeated after its release must not make another one.
    $new = git tag --points-at HEAD | ForEach-Object $number | Sort-Object | Select-Object -Last 1
    if (-not $new) {
        $last = git tag | ForEach-Object $number | Where-Object { $_.Major -eq $old.Major -and $_.Minor -eq $old.Minor } |
            Sort-Object | Select-Object -Last 1
        $new = if ($last -and $last -ge $old) { [version]"$($old.Major).$($old.Minor).$($last.Build + 1)" } else { $old }
    }

    [IO.File]::WriteAllText("$PSScriptRoot\Cargo.toml", $own.Replace($toml, "$new", 1))
    $lock = [IO.File]::ReadAllText("$PSScriptRoot\Cargo.lock")
    $entry = [regex]'(?<=name = "craftsec"\r?\nversion = ")[^"]+'
    if (-not $entry.IsMatch($lock)) { throw 'craftsec is missing in Cargo.lock' }
    [IO.File]::WriteAllText("$PSScriptRoot\Cargo.lock", $entry.Replace($lock, "$new", 1))
    Write-Host "Version $new (Cargo.toml: $old)"
} finally { Pop-Location }
