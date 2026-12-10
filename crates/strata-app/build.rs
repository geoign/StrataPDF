fn main() {
    println!("cargo:rerun-if-changed=assets/strata.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/strata.ico");
        res.set("ProductName", "StrataPDF");
        res.set("FileDescription", "StrataPDF");
        res.set("LegalCopyright", "AGPL-3.0-or-later");
        if let Err(e) = res.compile() {
            println!("cargo:warning=icon resource not embedded: {e}");
        }
    }
    // The accurate OCR's llama.cpp libraries are loaded on its first use, not at start:
    // StrataPDF starts (and the rest works) where they are missing, and the OCR checks
    // for them before it calls into them.
    if std::env::var_os("CARGO_FEATURE_STOCKMARK").is_some() && std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        for dll in ["llama.dll", "mtmd.dll", "ggml.dll", "ggml-base.dll"] {
            println!("cargo:rustc-link-arg-bins=/DELAYLOAD:{dll}");
        }
        println!("cargo:rustc-link-arg-bins=delayimp.lib");
    }
}
