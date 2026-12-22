//! Tells the linker where the firmware goes: see ../layout.x.
use std::path::PathBuf;

const PLACE: &str = "
MEMORY {
  FLASH : ORIGIN = 0x10007000, LENGTH = 96K
  RAM   : ORIGIN = 0x20000000, LENGTH = 264K
}
";

fn main() {
    let out = PathBuf::from(std::env::var_os("OUT_DIR").expect("set by cargo"));
    let shared = std::fs::read_to_string("../layout.x").expect("../layout.x");
    assert!(shared.contains("_active = 0x10007000;\n_active_size = 96K;"), "the two places differ");
    std::fs::write(out.join("memory.x"), format!("{PLACE}{shared}")).expect("OUT_DIR can be written");
    println!("cargo:rustc-link-search={}", out.display());
    println!("cargo:rerun-if-changed=../layout.x");
    println!("cargo:rerun-if-changed=build.rs");
}
