//! JSON <-> protobuf conversion of one message type.

use crate::core::{self, JsonOutputOptions};
use crate::native::json::JsonPlan;
use prost_reflect::MessageDescriptor;
use std::sync::OnceLock;

/// Converts one message type, reusing a plan built on first use.
///
/// Results are those of the `*_with_descriptor` functions of [`crate::core`], several
/// times faster: common input is converted directly between JSON and the wire format,
/// and anything else is handed to those functions, which also make the errors.
pub struct JsonCodec {
    descriptor: MessageDescriptor,
    plan: OnceLock<Option<JsonPlan>>,
}

impl JsonCodec {
    pub fn new(descriptor: MessageDescriptor) -> Self {
        Self {
            descriptor,
            plan: OnceLock::new(),
        }
    }

    pub fn descriptor(&self) -> &MessageDescriptor {
        &self.descriptor
    }

    fn plan(&self) -> Option<&JsonPlan> {
        self.plan
            .get_or_init(|| JsonPlan::build(&self.descriptor))
            .as_ref()
    }

    /// Convert a JSON string to Protobuf bytes.
    pub fn json_to_protobuf(&self, json_str: &str) -> Result<Vec<u8>, String> {
        if let Some(plan) = self.plan()
            && let Ok(bytes) = plan.json_to_wire(json_str)
        {
            return Ok(bytes);
        }
        core::json_to_protobuf_bytes_with_descriptor(json_str, &self.descriptor)
    }

    /// Convert Protobuf bytes to a JSON string.
    pub fn protobuf_to_json(
        &self,
        protobuf_bytes: &[u8],
        output: JsonOutputOptions,
    ) -> Result<String, String> {
        if !output.pretty
            && let Some(plan) = self.plan()
            && let Ok(json) = plan.wire_to_json(protobuf_bytes, output.include_default_values)
        {
            return Ok(json);
        }
        core::protobuf_to_json_string_with_descriptor_options(
            protobuf_bytes,
            self.descriptor.clone(),
            output,
        )
    }
}
