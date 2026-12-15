//! Compiles the vendored WinUHid user-mode SDK + Xbox One/PS4/PS5 presets statically into the exe.

fn main() {
    let root = "vendor/winuhid";
    println!("cargo:rerun-if-changed={root}");

    // Both sources define DllMain for their DLL builds; rename each so they don't clash.
    for (lib, file, dllmain) in [
        ("winuhid_core", "WinUHid/WinUHid.cpp", "WinUHidCore_DllMain"),
        ("winuhid_devs", "WinUHidDevs/WinUHidDevs.cpp", "WinUHidDevs_DllMain"),
    ] {
        let mut b = base(root);
        b.file(format!("{root}/{file}")).define("DllMain", dllmain);
        if lib == "winuhid_devs" {
            for preset in ["WinUHidXOne", "WinUHidPS4", "WinUHidPS5"] {
                b.file(format!("{root}/WinUHidDevs/{preset}.cpp"));
            }
        }
        b.compile(lib);
    }
}

fn base(root: &str) -> cc::Build {
    let mut b = cc::Build::new();
    b.cpp(true)
        .std("c++20")
        .define("WINUHID_STATIC", None)
        .define("UNICODE", None)
        .define("_UNICODE", None)
        .include(format!("{root}/WinUHid"))
        .include(format!("{root}/WinUHidDevs"))
        .flag_if_supported("/EHsc")
        .warnings(false);
    b
}
