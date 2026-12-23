fn main() {
    println!("cargo:rerun-if-env-changed=SORO_MUTANTS_BUILD_REVISION");
    println!(
        "cargo:rustc-env=SORO_MUTANTS_TARGET={}",
        std::env::var("TARGET").expect("Cargo provides the build target")
    );
}
