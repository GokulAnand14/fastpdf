fn main() {
    println!("cargo:rerun-if-changed=assets/icon.ico");
    if std::env::var_os("CARGO_CFG_WINDOWS").is_some() {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/icon.ico");
        res.set("ProductName", "fastpdf");
        res.set("FileDescription", "Minimal, snappy Rust PDF viewer & annotator");
        if let Err(err) = res.compile() {
            println!("cargo:warning=winresource failed: {err}");
        }
    }
}
