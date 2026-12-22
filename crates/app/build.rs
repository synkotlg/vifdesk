fn main() {
    println!("cargo:rerun-if-changed=assets/vifdesk.ico");
    #[cfg(windows)]
    resources();
    #[cfg(not(windows))]
    if std::env::var("CARGO_CFG_WINDOWS").is_ok() {
        resources();
    }
}

fn resources() {
    let mut r = winresource::WindowsResource::new();
    r.set_icon("assets/vifdesk.ico");
    r.set("ProductName", "Vifdesk");
    r.set("FileDescription", "Vifdesk, contrôle à distance");
    if let Err(e) = r.compile() {
        println!("cargo:warning=icône non intégrée : {e}");
    }
}
