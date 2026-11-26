//! The per-test shim as its own small binary. nextest starts it once for every
//! test, so it links nothing but the standard library to start as fast as it can.

#[path = "../shim.rs"]
mod shim;

fn main() {
    shim::main(std::env::args_os().skip(1).collect())
}
