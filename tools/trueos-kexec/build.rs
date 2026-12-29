use std::{env, fs, path::PathBuf, process::Command};

fn run(command: &mut Command, what: &str) {
    let status = command
        .status()
        .unwrap_or_else(|error| panic!("run {what}: {error}"));
    if !status.success() {
        panic!("{what} failed with {status}");
    }
}

fn main() {
    println!("cargo:rerun-if-changed=src/shim.S");
    let output = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR"));
    let object = output.join("trueos-kexec-shim.o");
    let binary = output.join("trueos-kexec-shim.bin");

    run(
        Command::new("cc")
            .args(["-c", "-nostdlib", "-ffreestanding", "-o"])
            .arg(&object)
            .arg("src/shim.S"),
        "assemble the kexec entry shim",
    );
    run(
        Command::new("objcopy")
            .args(["-O", "binary", "--only-section=.text"])
            .arg(&object)
            .arg(&binary),
        "flatten the kexec entry shim",
    );
    if fs::metadata(&binary).is_err() {
        panic!("the flattened kexec shim was not produced");
    }
}
