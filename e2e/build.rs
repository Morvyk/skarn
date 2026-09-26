fn main() {
    // wayland-scanner reads the vendored XML inside a proc macro, which cargo does not track:
    // without this line an edited XML does not rebuild the bindings.
    println!("cargo:rerun-if-changed=protocols");
}
