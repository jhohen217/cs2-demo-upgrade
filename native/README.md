# DemoWriter source

The protocol 14201 engine and round trimmer come from [demoparser at `de36a3a8`](https://github.com/jhohen217/demoparser/commit/de36a3a87c9d5a2ea22c68ad029030ecb58473f2). The original MIT notice is in [LICENSE](LICENSE). The fork CLI combines the code with ChetdeJong's GPL-3.0-or-later engine.

This source snapshot contains DemoWriter's library, its parser and protobuf dependencies, and the small reference and profiles embedded by its build script. A normal build uses the checked-in protobuf definitions and embeds the bundled CS2 metadata.

When refreshing this snapshot, keep the `DemoWriter` and `src` directory layout for the relative Cargo dependencies. Copy the library sources and the inputs named by `DemoWriter/build.rs`, update the source revision above, and keep the DemoWriter manifest library-only. Verify the checkout with `cargo test --workspace --locked` and `cargo build --release --locked -p cs2-demo-upgrade`.
