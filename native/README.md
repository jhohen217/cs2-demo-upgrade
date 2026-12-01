# DemoWriter source

The protocol 14201 engine and round trimmer come from [demoparser at `460de52f`](https://github.com/jhohen217/demoparser/commit/460de52f554f8619c7bd69e65e498f14092d5e3f). The original MIT notice is in [LICENSE](LICENSE). The fork CLI combines the code with ChetdeJong's GPL-3.0-or-later engine.

This source snapshot contains DemoWriter's library, its parser and protobuf dependencies, and the small reference and profiles embedded by its build script. The reference and profiles contain CS2 metadata used to build the converter. A normal build uses the checked-in protobuf definitions and requires neither a Steam install nor `protoc`.

When refreshing this snapshot, keep the `DemoWriter` and `src` directory layout for the relative Cargo dependencies. Copy the library sources and the inputs named by `DemoWriter/build.rs`, update the source revision above, and keep the DemoWriter manifest library-only. Verify the checkout with `cargo test --workspace --locked` and `cargo build --release --locked -p cs2-demo-upgrade`.
