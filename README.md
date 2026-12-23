# shirox-core

The platform-neutral part of [Shirox](https://github.com/xibrox/Shirox), in Rust, with bindings made by
[UniFFI](https://github.com/mozilla/uniffi-rs). [Shirox for Android](https://github.com/xibrox/ShiroxAndroid)
is built on it. The Apple app has its own Swift code and doesn't use it.

- `anilist.rs`: AniList's rows, search, details, lists and sign-in address
- `modules.rs`: runs modules' scripts in QuickJS
- `hls.rs`: reads HLS playlists
- `library.rs`: Continue Watching and Continue Reading
- `skips.rs`: where the opening and credits are
- `tracking.rs`: when and how an AniList entry moves along

## Tests

```sh
cargo test
```

## License

[PolyForm Noncommercial 1.0.0](LICENSE)
