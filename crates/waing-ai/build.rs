fn main() {
    println!("cargo:rerun-if-changed=src/http.c");
    cc::Build::new().file("src/http.c").compile("waing_http");
    println!("cargo:rustc-link-lib=curl");
}
