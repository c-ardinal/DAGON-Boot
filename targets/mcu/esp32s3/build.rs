//! The constants of `dagon-mcu.toml` and the image verification key
//! (`DAGON_PUBKEY`, as for the RP2040 and F401 builds).
fn main() {
    let def = dagon_mcu_build::definition();
    dagon_mcu_build::embed_pubkey();
    // The factory partition's image under stage0: the definition's
    // `bootcore` slot on the stage0 port (`port = "self-boot"`), else its
    // `agent` slot, both at one place (src/under_stage0.rs).
    println!("cargo::rustc-check-cfg=cfg(core_slot_bootcore)");
    if !def.slots("bootcore").is_empty() {
        println!("cargo::rustc-cfg=core_slot_bootcore");
    }
}
