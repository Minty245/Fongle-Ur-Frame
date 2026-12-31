use embed_manifest::{embed_manifest, manifest::ExecutionLevel, new_manifest};

fn main() {
    // Ask for administrator rights when the program is opened.
    if std::env::var_os("CARGO_CFG_WINDOWS").is_some() {
        let manifest = new_manifest("FongleUrFrame")
            .requested_execution_level(ExecutionLevel::RequireAdministrator);
        embed_manifest(manifest).expect("could not embed the manifest");
    }
    println!("cargo:rerun-if-changed=build.rs");
}
