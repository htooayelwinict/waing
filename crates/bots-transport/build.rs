fn main() {
    println!("cargo:rerun-if-changed=src/http.c");
    cc::Build::new().file("src/http.c").compile("bots_http");
    println!("cargo:rustc-link-lib=curl");
}
