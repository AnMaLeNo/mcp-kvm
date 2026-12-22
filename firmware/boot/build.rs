//! Tells the linker where the loader goes: see ../layout.x.
use std::path::PathBuf;

const PLACE: &str = "
MEMORY {
  BOOT2 : ORIGIN = 0x10000000, LENGTH = 0x100
  FLASH : ORIGIN = 0x10000100, LENGTH = 24K - 0x100
  RAM   : ORIGIN = 0x20000000, LENGTH = 264K
}
";

fn main() {
    let out = PathBuf::from(std::env::var_os("OUT_DIR").expect("set by cargo"));
    let shared = std::fs::read_to_string("../layout.x").expect("../layout.x");
    std::fs::write(out.join("memory.x"), format!("{PLACE}{shared}")).expect("OUT_DIR can be written");
    println!("cargo:rustc-link-search={}", out.display());
    println!("cargo:rustc-link-arg-bins=-Tlink-rp.x");
    println!("cargo:rerun-if-changed=../layout.x");
    println!("cargo:rerun-if-changed=build.rs");
}
