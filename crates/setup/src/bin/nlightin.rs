//! setup.exe of the NLightin installer folder (see lib.rs).

#![windows_subsystem = "windows"]

static APP: setup::App = setup::App {
    name: "NLightin",
    description: "RGB lighting control",
    openrgb: true,
    lang: &[
        ("en", include_str!("../../lang/nlightin/en.json")),
        ("ru", include_str!("../../lang/nlightin/ru.json")),
        ("uk", include_str!("../../lang/nlightin/uk.json")),
        ("es", include_str!("../../lang/nlightin/es.json")),
        ("zh", include_str!("../../lang/nlightin/zh.json")),
    ],
    manifest: setup::NLIGHTIN_MANIFEST,
    logo: include_bytes!("../../../../assets/logos/nlightin.svg"),
};

fn main() {
    std::process::exit(setup::run(&APP));
}
