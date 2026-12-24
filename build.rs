//! Puts the icon, the version and the manifest (for the modern look of
//! buttons and lists) into the program, with windres from MinGW-w64.

use std::{env, fs, path::Path, process::Command};

fn run(tool: &str, args: &[&str]) {
    let done = Command::new(tool).args(args).status();
    assert!(done.is_ok_and(|s| s.success()), "{tool} failed; it comes with MinGW-w64, which must be on PATH");
}

fn main() {
    println!("cargo:rerun-if-changed=assets");
    println!("cargo:rerun-if-changed=build.rs");
    let assets = Path::new(&env::var("CARGO_MANIFEST_DIR").unwrap()).join("assets").display().to_string().replace('\\', "/");
    let out = env::var("OUT_DIR").unwrap();
    let version = env::var("CARGO_PKG_VERSION").unwrap();
    let numbers = version.split(['.', '-']).take(3).collect::<Vec<_>>().join(",");
    let rc = format!(
        r#"1 ICON "{assets}/craftsec.ico"
1 24 "{assets}/craftsec.manifest"
1 VERSIONINFO
FILEVERSION {numbers},0
PRODUCTVERSION {numbers},0
FILEOS 0x40004
FILETYPE 1
BEGIN
  BLOCK "StringFileInfo"
  BEGIN
    BLOCK "040904B0"
    BEGIN
      VALUE "FileDescription", "craftsec"
      VALUE "ProductName", "craftsec"
      VALUE "FileVersion", "{version}"
      VALUE "ProductVersion", "{version}"
      VALUE "LegalCopyright", "MIT License"
    END
  END
  BLOCK "VarFileInfo"
  BEGIN
    VALUE "Translation", 0x409, 1200
  END
END
"#
    );
    let (src, obj) = (format!("{out}/craftsec.rc"), format!("{out}/craftsec-res.o"));
    fs::write(&src, rc).unwrap();
    run("windres", &["-O", "coff", "-i", &src, "-o", &obj]);
    println!("cargo:rustc-link-arg-bins={obj}");

    // GCC may add a manifest of its own, and Windows wants just one. It looks
    // in this folder first, and finds an empty file by that name.
    let (none, empty) = (format!("{out}/empty.c"), format!("{out}/default-manifest.o"));
    fs::write(&none, "").unwrap();
    run("gcc", &["-c", &none, "-o", &empty]);
    println!("cargo:rustc-link-arg-bins=-B{}/", out.replace('\\', "/"));
}
