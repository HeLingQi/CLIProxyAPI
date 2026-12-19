// include_dir! does not track files on stable; rebuild when the panel output changes.
fn main() {
    println!("cargo:rerun-if-changed=web/dist");
}
