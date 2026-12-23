//! Arbitrary text -> protobuf (prost-reflect's JSON mapping): no panic; and what encodes
//! decodes back to JSON. The direct conversion gives the same message, or gives up.
#![no_main]

mod schema;

use libfuzzer_sys::fuzz_target;
use protoruf::core::{
    json_to_protobuf_bytes_with_descriptor, protobuf_to_json_string_with_descriptor,
};

fuzz_target!(|data: &[u8]| {
    let Ok(text) = std::str::from_utf8(data) else {
        return;
    };
    let node = schema::node();
    let direct = schema::plan().json_to_wire(text);
    let decode = |bytes: &[u8]| {
        protobuf_to_json_string_with_descriptor(bytes, &node, false)
            .unwrap_or_else(|e| panic!("encoded JSON does not decode: {e}\n{text}"))
    };
    match json_to_protobuf_bytes_with_descriptor(text, &node) {
        Ok(bytes) => {
            let json = decode(&bytes);
            if let Ok(direct) = direct {
                assert_eq!(direct.len(), bytes.len(), "{text}");
                schema::assert_same_json(&decode(&direct), &json);
            }
        }
        Err(e) => assert!(direct.is_err(), "only the direct path accepts: {e}\n{text}"),
    }
});
