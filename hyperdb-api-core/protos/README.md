# `HyperService` Protobuf Definitions

`hyperdb-api-core` vendors pre-generated Rust bindings at
[`../src/client/grpc/generated/salesforce.hyperdb.grpc.v1.rs`](../src/client/grpc/generated/salesforce.hyperdb.grpc.v1.rs)
so consumers and contributors do **not** need `protoc` installed to build the
crate.

## Upstream Sources

The internal source of truth is `hyper-db-emu/hyper-db`. The public mirror
lives in the Salesforce Data Cloud Java JDBC adapter
(`forcedotcom/datacloud-jdbc`):

- `https://github.com/forcedotcom/datacloud-jdbc/blob/main/jdbc-proto/src/main/proto/hyper_service.proto`
- `https://github.com/forcedotcom/datacloud-jdbc/blob/main/jdbc-proto/src/main/proto/error_details.proto`

## Regenerating

When either `.proto` file in this directory changes (or when upgrading
`tonic` / `tonic-prost` / `prost`), regenerate the bindings with `protoc`
installed using `tonic-prost-build` with these exact options:

```rust
let mut config = tonic_prost_build::configure()
    .build_server(false) // client only
    .build_client(true)
    .bytes("."); // decode `bytes` fields directly into `bytes::Bytes`

config = config.type_attribute(
    "salesforce.hyperdb.grpc.v1.TextPosition",
    "#[allow(dead_code)]",
);
config = config.type_attribute(
    "salesforce.hyperdb.grpc.v1.ErrorInfo",
    "#[allow(dead_code)]",
);

config.compile_protos(
    &[
        "protos/salesforce/hyperdb/grpc/v1/hyper_service.proto",
        "protos/salesforce/hyperdb/grpc/v1/error_details.proto",
    ],
    &["protos"],
)?;
```

Then copy the generated `salesforce.hyperdb.grpc.v1.rs` into
`hyperdb-api-core/src/client/grpc/generated/salesforce.hyperdb.grpc.v1.rs`,
add the copyright/SPDX header if stripped, and verify with:

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
RUSTDOCFLAGS="-D warnings" make doc
```
