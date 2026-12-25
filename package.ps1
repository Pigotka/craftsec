# Packs target\release\craftsec.exe for download: the program, its guide and
# the licences of everything compiled into it. Never a key.
$ErrorActionPreference = 'Stop'
if (Test-Path "$PSScriptRoot\dev.local.ps1") { . "$PSScriptRoot\dev.local.ps1" }
Push-Location $PSScriptRoot
try {
    $target = 'x86_64-pc-windows-gnu'
    $meta = cargo metadata --format-version 1 --locked --filter-platform $target | Out-String | ConvertFrom-Json
    $version = ($meta.packages | Where-Object name -eq 'craftsec').version
    $used = cargo tree -e normal --prefix none -f '{p}' --target $target --locked |
        ForEach-Object { ($_ -split ' ')[0, 1] -join ' ' } | Sort-Object -Unique

    $text = New-Object Text.StringBuilder
    [void]$text.AppendLine("craftsec contains these components. The Rust standard library is covered by RUST-LICENSES.html.`r`n")
    $add = {
        param($name, $files)
        [void]$text.AppendLine(('=' * 78) + "`r`n$name`r`n" + ('=' * 78))
        foreach ($f in $files) { [void]$text.AppendLine([IO.File]::ReadAllText($f.FullName).Trim() + "`r`n") }
    }
    & $add 'NVENC bindings from nvidia-video-codec-sdk 0.4.0 (MIT)' @(Get-Item src\nv\LICENSE-nvidia-video-codec-sdk)
    & $add 'AMD Advanced Media Framework headers 1.5.3 (MIT)' @(Get-Item src\amd\LICENSE-amf)
    foreach ($p in $meta.packages | Sort-Object name, version) {
        if ($p.name -eq 'craftsec' -or $used -notcontains "$($p.name) v$($p.version)") { continue }
        $files = @(Get-ChildItem (Split-Path $p.manifest_path) -File | Where-Object Name -match '^(licen[cs]e|copying|copyright|notice|unlicense)')
        if (-not $files) { throw "$($p.name) $($p.version) has no licence file" }
        & $add "$($p.name) $($p.version) ($($p.license))" $files
    }

    $name = "craftsec-v$version-windows-x64"
    $dir = "target\package\$name"
    if (Test-Path target\package) { Remove-Item -Recurse -Force target\package }
    New-Item -ItemType Directory -Force $dir | Out-Null
    Copy-Item target\release\craftsec.exe, README.md, LICENSE $dir
    # The pictures in README.md.
    New-Item -ItemType Directory "$dir\docs" | Out-Null
    Copy-Item docs\*.svg, docs\*.png "$dir\docs" -Exclude social.png
    Copy-Item "$(rustc --print sysroot)\share\doc\rust\COPYRIGHT-library.html" "$dir\RUST-LICENSES.html"
    [IO.File]::WriteAllText("$PSScriptRoot\$dir\THIRD-PARTY-LICENSES.txt", $text.ToString())
    Compress-Archive $dir "target\package\$name.zip"
    Write-Host "Ready: target\package\$name.zip"
    if ($env:GITHUB_OUTPUT) { "version=$version" | Out-File -Append -Encoding utf8 $env:GITHUB_OUTPUT }
} finally { Pop-Location }
