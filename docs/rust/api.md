# API Reference (Rust core)

The engine lives in the `core` module (`src/core.rs`). All functions return
`Result<_, String>` (the `Err` carries a human-readable message).

## Compilation

```rust
pub fn compile_proto(
    proto_path: &str,
    include_paths: Option<Vec<String>>,
) -> Result<Vec<u8>, String>;
```

Compile a `.proto` file **from disk** to a serialized descriptor set. `include_paths` defaults
to the parent directory of `proto_path`.

```rust
pub fn compile_proto_from_sources(
    files: HashMap<String, String>,
    root: &str,
    include_imports: bool,
) -> Result<Vec<u8>, String>;
```

Compile `.proto` sources **held in memory** — no filesystem access (used by the WASM target).
`files` maps each logical file name to its source; `import`s are resolved by name, and Google
well-known types are provided automatically. `root` is the entry file.

## Conversion (one-shot)

```rust
pub fn json_to_protobuf_bytes(
    json_str: &str,
    descriptor_bytes: &[u8],
    message_type: &str,
) -> Result<Vec<u8>, String>;

pub fn protobuf_to_json_string(
    protobuf_bytes: &[u8],
    descriptor_bytes: &[u8],
    message_type: &str,
    pretty: bool,
) -> Result<String, String>;
```

These reuse decoded pools through a process-wide LRU. Each call still hashes the
descriptor bytes and resolves the message type. For repeated conversions, use the
resolved-descriptor path below.

## Conversion (cached / high-throughput)

```rust
// protoruf::descriptor_resolver
impl DescriptorResolver {
    pub fn from_descriptor_bytes(bytes: &[u8]) -> Result<Self, String>;
    pub fn codec(&self, message_type: &str) -> Result<Arc<JsonCodec>, String>;
}

// protoruf::json_codec
impl JsonCodec {
    pub fn new(descriptor: MessageDescriptor) -> Self;
    pub fn json_to_protobuf(&self, json_str: &str) -> Result<Vec<u8>, String>;
    pub fn protobuf_to_json(
        &self,
        protobuf_bytes: &[u8],
        output: JsonOutputOptions, // protoruf::core: { pretty, include_default_values }
    ) -> Result<String, String>;
}
```

Build one `DescriptorResolver` per descriptor and get the codec of each message type once: this is
what the `DescriptorCache` of each binding does internally.

### From a `MessageDescriptor`

```rust
pub fn load_descriptor_pool(descriptor_bytes: &[u8]) -> Result<DescriptorPool, String>;

pub fn get_message_descriptor(
    pool: &DescriptorPool,
    message_type: &str,
) -> Result<MessageDescriptor, String>;

pub fn json_to_protobuf_bytes_with_descriptor(
    json_str: &str,
    message_descriptor: &MessageDescriptor,
) -> Result<Vec<u8>, String>;

pub fn protobuf_to_json_string_with_descriptor(
    protobuf_bytes: &[u8],
    message_descriptor: &MessageDescriptor,
    pretty: bool,
) -> Result<String, String>;
```

These give the same results through `prost-reflect` alone, several times slower than a
`JsonCodec`.

## JSON shape

Serialization matches protoruf's historical shape: proto field names (snake_case), enums as
**numbers**, and 64-bit integers as JSON **numbers** (not strings). Consumers that need exact
`int64`/`uint64` above 2^53 must parse with a big-integer-aware reader.
