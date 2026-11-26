fn main() {
    // The host triple names the Cargo runner variable that `duet run` sets.
    println!("cargo:rustc-env=DUET_TARGET={}", std::env::var("TARGET").unwrap());
}
