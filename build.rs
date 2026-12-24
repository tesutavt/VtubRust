fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    println!("cargo:rerun-if-changed=assets/VtubeReact.ico");
    let mut resource = winresource::WindowsResource::new();
    resource.set_icon("assets/VtubeReact.ico");
    resource.set("FileDescription", "VtubeReact");
    resource.set("ProductName", "VtubeReact");
    resource.set("OriginalFilename", "VtubeReact.exe");
    resource.set("LegalCopyright", "MIT License");
    resource.compile().expect("failed to embed VtubeReact icon");
}
