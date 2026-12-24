# Dot-source this to get the project's Rust toolchain in the current shell:  . .\dev.ps1
$env:RUSTUP_HOME = 'D:\Dev\rustup'
$env:CARGO_HOME = 'D:\Dev\cargo'
$env:TEMP = 'D:\Dev\tmp'; $env:TMP = 'D:\Dev\tmp'
if ($env:PATH -notlike '*D:\Dev\cargo\bin*') {
    $env:PATH = "D:\Dev\cargo\bin;D:\Dev\winlibs\mingw64\bin;$env:PATH"
}
