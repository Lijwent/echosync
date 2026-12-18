//! Generates the Kotlin bindings from the built library:
//! `cargo run -p echosync-ffi --features bindgen --bin uniffi-bindgen -- generate --library LIB --language kotlin --out-dir DIR`
fn main() {
    uniffi::uniffi_bindgen_main()
}
