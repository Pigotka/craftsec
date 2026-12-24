# Builds the program into dist\, the only folder to run it from or copy to other PCs.
. "$PSScriptRoot\dev.ps1"
Push-Location $PSScriptRoot
cargo build --release
if ($?) {
    New-Item -ItemType Directory -Force dist | Out-Null
    Copy-Item target\release\craftsec.exe dist\
    'Ready: ' + (Resolve-Path dist)
}
Pop-Location
