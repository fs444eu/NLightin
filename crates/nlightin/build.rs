use std::collections::HashMap;
use std::path::PathBuf;

fn main() {
    let ui = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../ui");
    let config = slint_build::CompilerConfiguration::new()
        .with_style("fluent".into())
        .with_library_paths(HashMap::from([("scope".to_string(), ui)]));
    slint_build::compile_with_config("ui/app.slint", config).unwrap();
    // RAM and SMBus boards need administrator, so the EXE asks for it on start.
    // NLIGHTIN_NO_ADMIN=1 at build time drops that (self-tests from a normal shell).
    let admin = std::env::var_os("NLIGHTIN_NO_ADMIN").is_none();
    buildkit::windows_resources(&buildkit::Resources {
        product: "NLightin",
        description: "NLightin - RGB lighting control",
        version: env!("CARGO_PKG_VERSION"),
        file_name: "NLightin.exe",
        svg: include_str!("../../assets/logos/nlightin.svg"),
        admin,
    });
    println!("cargo:rerun-if-env-changed=NLIGHTIN_NO_ADMIN");
    println!("cargo:rerun-if-changed=ui");
    println!("cargo:rerun-if-changed=../ui");
    println!("cargo:rerun-if-changed=../../assets");
}
