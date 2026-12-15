fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        println!("cargo:rerun-if-changed=packaging/freefall.rc");
        println!("cargo:rerun-if-changed=packaging/freefall.ico");
        embed_resource::compile_for(
            "packaging/freefall.rc",
            ["freefall"],
            embed_resource::ParamsIncludeDirs(["packaging"]),
        )
        .manifest_required()
        .expect("embed Freefall's Windows icon");
    }
}
