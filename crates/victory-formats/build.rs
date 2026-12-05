//! Keep private format tables out of Git while preserving the existing decoder.
use std::{env, fs, path::PathBuf};

fn main() {
    println!("cargo:rerun-if-env-changed=VICTORY_BCPACK_TABLES");
    let source = env::var_os("VICTORY_BCPACK_TABLES").map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap()).join("src/bcpack-tables.bin"));
    assert!(source.is_file(), "Supply your local table with VICTORY_BCPACK_TABLES; private tables are not distributed with this repository");
    println!("cargo:rerun-if-changed={}", source.display());
    let output = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("bcpack-tables.bin");
    fs::copy(source, output).expect("copying local BCPack table into the build output");
}
