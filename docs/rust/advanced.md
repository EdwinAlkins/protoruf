# Performance & Patterns (Rust)

The cached conversion path, building a reusable cache, and threading.

## The cost model

`json_to_protobuf_bytes` and `protobuf_to_json_string` are convenient one-shots.
They reuse decoded pools through a process-wide, 64-entry LRU, but hash the descriptor
bytes and resolve the message type on every call. For hot loops, resolve the message
type once and reuse its codec.

## The cached path

```rust
use protoruf::core::JsonOutputOptions;
use protoruf::descriptor_resolver::DescriptorResolver;

// 1. Decode the descriptor pool a single time.
let resolver = DescriptorResolver::from_descriptor_bytes(&descriptor)?;

// 2. Resolve each message type once.
let codec = resolver.codec("message.Message")?;

// 3. Reuse the codec in your hot loop.
for json in json_stream {
    let wire = codec.json_to_protobuf(json)?;
    process(&wire);
}

// Round-trip back to JSON.
let restored = codec.protobuf_to_json(&wire, JsonOutputOptions::default())?;
```

A `JsonCodec` converts directly between JSON and the wire format, following a plan of the
message type built on first use. Anything unusual (invalid input, a singular field encoded
twice, pretty printing, ...) goes through `prost-reflect`, so results and errors are those of the
one-shot functions, up to the order of map entries, which is not specified.

This is what each language binding's `DescriptorCache` does internally. `resolver.codec()`
memoizes the codecs, so looking one up by name on every call is cheap too.

If you already hold a `prost_reflect::MessageDescriptor`, `JsonCodec::new(descriptor)` builds a
codec from it. The `core::*_with_descriptor` helpers also take one, but always go through
`prost-reflect`: they are several times slower.

## Threading

`DescriptorResolver` and `JsonCodec` are `Send + Sync`. The resolver uses an `RwLock`, so
concurrent lookups take a shared read lock and run in parallel; the write lock is only taken
the first time each message type is resolved. Share a single cache across threads behind an
`Arc`.

## Other tips

- **Pre-compile descriptors** — compile `.proto` once at build time and load the bytes at
  runtime instead of recompiling.
- **Skip pretty printing** in hot paths (`pretty = false`).
- **Reserve capacity** — the engine already pre-sizes output buffers from the input length.

## Next Steps

- [API Reference](api.md)
