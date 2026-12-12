# DemoWriter source

The MIT [DemoWriter library](https://github.com/jhohen217/demoparser/tree/pipeline-upgrades/DemoWriter) supplies trimming, validation and inspection recovery. The parser, protobuf sources and required recovery profiles are included for reproducible builds. See [LICENSE](LICENSE).

The GPL CLI injects its 14155 converter into the trimmer. Standalone MIT consumers invoke a sibling VersionUpgrade executable when conversion is requested. Keep the relative library paths intact when updating this snapshot. The standalone manifest is library-only.
