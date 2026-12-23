//! Node.js native addon (napi-rs) for JSON/Protobuf conversion.
//!
//! Mirrors the Python binding: a thin wrapper translating types & errors around
//! `core::*`. Binary payloads cross the boundary as Node `Buffer`s (which are
//! `Uint8Array`s at runtime). Filesystem access is available, so `compile_proto`
//! works exactly like in Python.

use crate::core;
use crate::descriptor_resolver::DescriptorResolver;
use napi::bindgen_prelude::{Buffer, Error, Result};
use napi_derive::napi;
use std::collections::HashMap;

/// Compile a `.proto` file from disk to a descriptor set.
#[napi]
pub fn compile_proto(proto_path: String, include_paths: Option<Vec<String>>) -> Result<Buffer> {
    core::compile_proto(&proto_path, include_paths)
        .map(Buffer::from)
        .map_err(|e| Error::from_reason(e))
}

/// Compile `.proto` sources provided in memory (no filesystem access).
///
/// `files` maps each file's logical name to its source; `root` is the entry file.
#[napi]
pub fn compile_proto_from_sources(
    files: HashMap<String, String>,
    root: String,
    include_imports: Option<bool>,
) -> Result<Buffer> {
    core::compile_proto_from_sources(files, &root, include_imports.unwrap_or(true))
        .map(Buffer::from)
        .map_err(|e| Error::from_reason(e))
}

/// Convert a JSON string to a Protobuf message.
#[napi]
pub fn json_to_protobuf(
    json_str: String,
    descriptor_bytes: Buffer,
    message_type: String,
) -> Result<Buffer> {
    core::json_to_protobuf_bytes(&json_str, &descriptor_bytes, &message_type)
        .map(Buffer::from)
        .map_err(|e| Error::from_reason(e))
}

/// Convert a Protobuf message to a JSON string.
#[napi]
pub fn protobuf_to_json(
    protobuf_bytes: Buffer,
    descriptor_bytes: Buffer,
    message_type: String,
    pretty: Option<bool>,
) -> Result<String> {
    core::protobuf_to_json_string(
        &protobuf_bytes,
        &descriptor_bytes,
        &message_type,
        pretty.unwrap_or(false),
    )
    .map_err(|e| Error::from_reason(e))
}

/// A reusable, pre-decoded descriptor pool (equivalent of the Python class).
///
/// Holds a decoded pool and memoized message descriptors for repeated conversions.
/// Free functions also reuse pools through a process-wide LRU.
#[napi]
pub struct DescriptorCache {
    resolver: DescriptorResolver,
}

#[napi]
impl DescriptorCache {
    #[napi(constructor)]
    pub fn new(descriptor_bytes: Buffer) -> Result<Self> {
        let resolver = DescriptorResolver::from_descriptor_bytes(&descriptor_bytes)
            .map_err(|e| Error::from_reason(e))?;
        Ok(Self { resolver })
    }

    #[napi]
    pub fn json_to_protobuf(&self, json_str: String, message_type: String) -> Result<Buffer> {
        let codec = self
            .resolver
            .codec(&message_type)
            .map_err(|e| Error::from_reason(e))?;
        codec
            .json_to_protobuf(&json_str)
            .map(Buffer::from)
            .map_err(|e| Error::from_reason(e))
    }

    #[napi]
    pub fn protobuf_to_json(
        &self,
        protobuf_bytes: Buffer,
        message_type: String,
        pretty: Option<bool>,
    ) -> Result<String> {
        let codec = self
            .resolver
            .codec(&message_type)
            .map_err(|e| Error::from_reason(e))?;
        let options = core::JsonOutputOptions {
            pretty: pretty.unwrap_or(false),
            ..Default::default()
        };
        codec
            .protobuf_to_json(&protobuf_bytes, options)
            .map_err(|e| Error::from_reason(e))
    }
}
