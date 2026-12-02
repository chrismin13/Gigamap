//! Compiles the Blueprint layouts (`src/*.blp`) into GTK's `.ui` format.

use std::path::PathBuf;
use std::process::Command;

fn main() {
    let out = PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    let blps: Vec<PathBuf> = std::fs::read_dir("src")
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "blp"))
        .collect();
    for blp in &blps {
        println!("cargo:rerun-if-changed={}", blp.display());
    }
    let status = Command::new("blueprint-compiler")
        .arg("batch-compile")
        .arg(&out)
        .arg("src")
        .args(&blps)
        .status()
        .expect("blueprint-compiler not found; build with scripts/gtk.sh");
    assert!(status.success(), "blueprint-compiler failed");
}
