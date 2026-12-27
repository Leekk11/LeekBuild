fn main() {
    println!("cargo:rerun-if-env-changed=LEEK_SETUP_PAYLOAD_ZIP");
    println!("cargo:rerun-if-env-changed=LEEK_SETUP_VERSION");
    println!("cargo:rerun-if-changed=app.rc");
    if let Ok(path) = std::env::var("LEEK_SETUP_PAYLOAD_ZIP") {
        println!("cargo:rerun-if-changed={path}");
    }
    #[cfg(windows)]
    {
        let _ = embed_resource::compile("app.rc", embed_resource::NONE);
    }
}
