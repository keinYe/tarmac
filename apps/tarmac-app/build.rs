fn main() {
    println!("cargo:rerun-if-changed=tarmac.rc");
    println!("cargo:rerun-if-changed=assets/tarmac.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        embed_resource::compile("tarmac.rc", embed_resource::NONE)
            .manifest_required()
            .unwrap();
    }
}
