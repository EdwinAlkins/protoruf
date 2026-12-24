//! The direct JSON conversion (`native::json`) against the prost-reflect one: whenever
//! the direct path gives a result, it must be the reference one, on random messages and
//! JSON documents, valid or not.
//!
//! `JSON_DIFFERENTIAL_ROUNDS=1000000 cargo test --release --test json_differential`
//! runs it for longer.

use prost_reflect::{Cardinality, Kind, MessageDescriptor};
use protoruf::core::{self, JsonOutputOptions};
use protoruf::json_codec::JsonCodec;
use protoruf::native::json::JsonPlan;
use protoruf::native::wire::{encode_tag, write_varint, zigzag32, zigzag64};
use serde_json::Value as Json;
use std::collections::HashMap;

const PROTO3: &str = r#"
syntax = "proto3"; package t;
import "google/protobuf/any.proto"; import "google/protobuf/duration.proto";
import "google/protobuf/empty.proto"; import "google/protobuf/field_mask.proto";
import "google/protobuf/struct.proto"; import "google/protobuf/timestamp.proto";
import "google/protobuf/wrappers.proto";
enum Color { UNKNOWN = 0; RED = 1; ALSO_RED = 1 [deprecated = true]; BLUE = -5; option allow_alias = true; }
message Scalars {
  double f_double = 1; float f_float = 2; int32 f_int32 = 3; int64 f_int64 = 4;
  uint32 f_uint32 = 5; uint64 f_uint64 = 6; sint32 f_sint32 = 7; sint64 f_sint64 = 8;
  fixed32 f_fixed32 = 9; fixed64 f_fixed64 = 10; sfixed32 f_sfixed32 = 11; sfixed64 f_sfixed64 = 12;
  bool f_bool = 13; string f_string = 14; bytes f_bytes = 15; Color f_color = 16;
  optional double o_double = 17; optional int32 o_int32 = 18; optional string o_string = 19;
  optional bytes o_bytes = 20; optional Color o_color = 21; optional bool o_bool = 2000;
}
message Lists {
  repeated double doubles = 1; repeated float floats = 2; repeated int32 int32s = 3; repeated sint64 sint64s = 4;
  repeated fixed32 fixed32s = 5; repeated bool bools = 6; repeated string strings = 7; repeated bytes blobs = 8;
  repeated Color colors = 9; repeated Scalars messages = 10; repeated int32 unpacked = 11 [packed = false];
  repeated uint64 uint64s = 12; repeated google.protobuf.Timestamp times = 13; repeated google.protobuf.Int64Value wrapped = 14;
}
message Maps {
  map<string, string> strings = 1; map<int32, double> int32s = 2; map<sint64, Scalars> sint64s = 3; map<bool, bytes> bools = 4;
  map<fixed64, Color> fixed64s = 5; map<string, google.protobuf.Timestamp> times = 6; map<uint32, google.protobuf.Value> values = 7;
  map<string, google.protobuf.StringValue> wrapped = 8; map<string, Maps> maps = 9;
}
message Known {
  google.protobuf.Timestamp time = 1; google.protobuf.Duration duration = 2; google.protobuf.Struct struct = 3;
  google.protobuf.Value value = 4; google.protobuf.ListValue list = 5; google.protobuf.DoubleValue w_double = 6;
  google.protobuf.FloatValue w_float = 7; google.protobuf.Int64Value w_int64 = 8; google.protobuf.UInt64Value w_uint64 = 9;
  google.protobuf.Int32Value w_int32 = 10; google.protobuf.UInt32Value w_uint32 = 11; google.protobuf.BoolValue w_bool = 12;
  google.protobuf.StringValue w_string = 13; google.protobuf.BytesValue w_bytes = 14; google.protobuf.NullValue null = 15;
  google.protobuf.Any any = 16; google.protobuf.FieldMask mask = 17; google.protobuf.Empty empty = 18;
  repeated google.protobuf.Value values = 19; repeated google.protobuf.NullValue nulls = 20; map<string, google.protobuf.NullValue> null_map = 21;
}
message Node {
  string id = 5; Node child = 1; repeated Node children = 2; Scalars scalars = 3; Lists lists = 4; Known known = 6;
  oneof choice { string text = 7; int32 number = 8; Node node = 9; google.protobuf.NullValue nothing = 10; google.protobuf.Value any_value = 14; }
  string snake_case_name = 11; string renamed = 12 [json_name = "other"]; string other = 13 [json_name = "renamed"];
}
message Root { Node node = 1; Maps maps = 2; }
"#;

const PROTO2: &str = r#"
syntax = "proto2"; package t2;
enum Level { HIGH = 3; LOW = 1; }
message Extended { optional int32 id = 1; extensions 100 to 200; }
extend Extended { optional string note = 100; }
message WithGroup { optional group Data = 1 { optional int32 x = 2; } }
message Root {
  optional int32 number = 1 [default = 7]; required string name = 2; optional Level level = 3; repeated int32 list = 4;
  repeated int32 packed = 5 [packed = true]; map<string, Level> levels = 6; map<int32, int32> numbers = 7;
  optional Extended extended = 8; optional WithGroup with_group = 9; repeated Level all = 10; optional Root root = 11;
}
"#;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 7
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    fn chance(&mut self, percent: usize) -> bool {
        self.below(100) < percent
    }
    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len())]
    }
    fn integer(&mut self) -> i64 {
        match self.below(4) {
            0 => *self.pick(&[
                0,
                1,
                -1,
                127,
                128,
                i64::MAX,
                i64::MIN,
                i32::MAX as i64,
                i32::MIN as i64,
                u32::MAX as i64,
            ]),
            1 => self.below(200) as i64,
            _ => self.next() as i64 >> self.below(56),
        }
    }
    fn double(&mut self) -> f64 {
        match self.below(4) {
            0 => *self.pick(&[
                0.0,
                -0.0,
                1.0,
                f64::NAN,
                f64::INFINITY,
                f64::NEG_INFINITY,
                1e300,
                5e-324,
                9.007199254740993e15,
            ]),
            1 => self.below(1000) as f64 / 8.0,
            _ => f64::from_bits(self.next() << 7),
        }
    }
    fn text(&mut self) -> String {
        const PARTS: &[&str] = &[
            "",
            "a",
            "hello world",
            "\"quoted\\\"",
            "é",
            "日本",
            "\n\t\u{1}",
            "😀",
            "k1",
            "foo_bar",
            "1",
            "true",
        ];
        (0..self.below(3)).map(|_| *self.pick(PARTS)).collect()
    }
}

/// How odd the generated input is.
#[derive(Clone, Copy, PartialEq)]
enum Style {
    /// As an ordinary encoder writes it.
    Clean,
    /// Fields repeated, out of order, unknown, of the wrong type or cut short.
    Odd,
}

fn write_scalar(rng: &mut Rng, style: Style, kind: &Kind, out: &mut Vec<u8>) {
    let odd = style == Style::Odd;
    match kind {
        Kind::Double => out.extend(rng.double().to_le_bytes()),
        Kind::Float => out.extend((rng.double() as f32).to_le_bytes()),
        Kind::Int32 if !odd => write_varint(out, rng.integer() as i32 as i64 as u64),
        Kind::Uint32 if !odd => write_varint(out, u64::from(rng.integer() as u32)),
        Kind::Int32 | Kind::Int64 | Kind::Uint32 | Kind::Uint64 => {
            write_varint(out, rng.integer() as u64)
        }
        Kind::Sint32 => write_varint(out, zigzag32(rng.integer() as i32)),
        Kind::Sint64 => write_varint(out, zigzag64(rng.integer())),
        Kind::Fixed32 | Kind::Sfixed32 => out.extend((rng.integer() as i32).to_le_bytes()),
        Kind::Fixed64 | Kind::Sfixed64 => out.extend(rng.integer().to_le_bytes()),
        Kind::Bool => write_varint(
            out,
            if odd {
                rng.below(3) as u64
            } else {
                rng.below(2) as u64
            },
        ),
        Kind::Enum(_) => write_varint(out, *rng.pick(&[0i64, 1, 3, -5, 99]) as u64),
        Kind::String => {
            let mut text = rng.text().into_bytes();
            if odd && rng.chance(3) {
                text.push(0xff);
            }
            write_varint(out, text.len() as u64);
            out.extend(text);
        }
        Kind::Bytes => {
            let bytes: Vec<u8> = (0..rng.below(8)).map(|_| rng.next() as u8).collect();
            write_varint(out, bytes.len() as u64);
            out.extend(bytes);
        }
        Kind::Message(_) => unreachable!(),
    }
}

fn write_value(rng: &mut Rng, style: Style, kind: &Kind, depth: u32, out: &mut Vec<u8>) {
    match kind {
        Kind::Message(desc) => {
            let payload = message(rng, style, desc, depth + 1);
            write_varint(out, payload.len() as u64);
            out.extend(payload);
        }
        _ => write_scalar(rng, style, kind, out),
    }
}

/// A random encoded message.
fn message(rng: &mut Rng, style: Style, desc: &MessageDescriptor, depth: u32) -> Vec<u8> {
    let odd = style == Style::Odd;
    match desc.full_name() {
        "google.protobuf.Timestamp" | "google.protobuf.Duration" if !(odd && rng.chance(20)) => {
            let sign = if desc.full_name().ends_with("Duration") && rng.chance(50) {
                -1
            } else {
                1
            };
            let mut out = Vec::new();
            let nanos = *rng.pick(&[0, 1, 500_000_000, 120_000, 999_999_999]);
            for (number, value) in [(1, rng.below(250_000_000_000) as i64), (2, nanos)] {
                if value != 0 {
                    write_varint(&mut out, encode_tag(number, 0));
                    write_varint(&mut out, (value * sign) as u64);
                }
            }
            return out;
        }
        "google.protobuf.Any" if rng.chance(80) => {
            let scalars = desc.parent_pool().get_message_by_name("t.Scalars").unwrap();
            let mut out = vec![10, 21];
            out.extend(b"type.example/t.Scalars".iter().skip(1));
            let payload = message(rng, style, &scalars, depth + 1);
            out.push(18);
            write_varint(&mut out, payload.len() as u64);
            out.extend(payload);
            return out;
        }
        _ => {}
    }
    let mut parts: Vec<Vec<u8>> = Vec::new();
    let mut oneofs: Vec<String> = Vec::new();
    let mut fields: Vec<_> = desc.fields().collect();
    fields.sort_by_key(|field| field.number());
    // A few fields of a large message, most of a small one.
    let share = if depth > 5 {
        3
    } else {
        100 / (1 + fields.len() / 3 + depth as usize)
    };
    for field in &fields {
        if !rng.chance(share.max(4)) {
            continue;
        }
        if let Some(oneof) = field.containing_oneof() {
            if !odd && oneofs.contains(&oneof.name().to_string()) {
                continue;
            }
            oneofs.push(oneof.name().to_string());
        }
        let kind = field.kind();
        let wire_type = |kind: &Kind| kind.wire_type() as u8;
        let mut part = Vec::new();
        if field.is_map() {
            let Kind::Message(entry) = &kind else {
                unreachable!()
            };
            for _ in 0..rng.below(4) {
                let mut body = Vec::new();
                for entry_field in [entry.map_entry_key_field(), entry.map_entry_value_field()] {
                    if odd && rng.chance(10) {
                        continue;
                    }
                    let kind = entry_field.kind();
                    write_varint(
                        &mut body,
                        encode_tag(entry_field.number(), wire_type(&kind)),
                    );
                    write_value(rng, style, &kind, depth, &mut body);
                }
                write_varint(&mut part, encode_tag(field.number(), 2));
                write_varint(&mut part, body.len() as u64);
                part.extend(body);
            }
        } else if field.is_group() {
            write_varint(&mut part, encode_tag(field.number(), 3));
            part.extend([16, rng.below(100) as u8]);
            write_varint(&mut part, encode_tag(field.number(), 4));
        } else if field.cardinality() == Cardinality::Repeated {
            let packed = if odd {
                !matches!(kind, Kind::String | Kind::Bytes | Kind::Message(_)) && rng.chance(50)
            } else {
                field.is_packed()
            };
            let count = rng.below(4);
            if packed {
                let mut body = Vec::new();
                (0..count).for_each(|_| write_scalar(rng, style, &kind, &mut body));
                write_varint(&mut part, encode_tag(field.number(), 2));
                write_varint(&mut part, body.len() as u64);
                part.extend(body);
            } else {
                for _ in 0..count {
                    write_varint(&mut part, encode_tag(field.number(), wire_type(&kind)));
                    write_value(rng, style, &kind, depth, &mut part);
                }
            }
        } else {
            for _ in 0..if odd && rng.chance(5) { 2 } else { 1 } {
                write_varint(&mut part, encode_tag(field.number(), wire_type(&kind)));
                write_value(rng, style, &kind, depth, &mut part);
            }
        }
        parts.push(part);
    }
    if odd {
        if rng.chance(20) {
            parts.push(vec![0xf8, 0x7f, 1]); // unknown field
        }
        if rng.chance(30) && parts.len() > 1 {
            let (a, b) = (rng.below(parts.len()), rng.below(parts.len()));
            parts.swap(a, b);
        }
    }
    let mut out = parts.concat();
    if odd && !out.is_empty() && rng.chance(2) {
        if rng.chance(50) {
            out.truncate(rng.below(out.len()));
        } else {
            let i = rng.below(out.len());
            out[i] = rng.next() as u8;
        }
    }
    out
}

/// Rewrite a JSON document the way other producers could have written it.
fn vary(rng: &mut Rng, json: &Json, out: &mut String) {
    match json {
        Json::Object(_) | Json::Array(_) if rng.chance(1) => out.push_str("null"),
        Json::Object(map) => {
            let mut entries: Vec<(String, &Json)> =
                map.iter().map(|(k, v)| (k.clone(), v)).collect();
            if entries.len() > 1 && rng.chance(30) {
                let (a, b) = (rng.below(entries.len()), rng.below(entries.len()));
                entries.swap(a, b);
            }
            if !entries.is_empty() && rng.chance(3) {
                entries.push(rng.pick(&entries).clone());
            }
            if rng.chance(1) {
                entries.push(("unknown".into(), &Json::Null));
            }
            out.push('{');
            for (i, (key, value)) in entries.iter().enumerate() {
                if i > 0 {
                    out.push(if rng.chance(98) { ',' } else { ' ' });
                }
                // camelCase, as the JSON name of a field.
                let key = if rng.chance(40) {
                    let mut camel = String::new();
                    let mut upper = false;
                    for c in key.chars() {
                        if c == '_' {
                            upper = true;
                        } else {
                            camel.push(if upper { c.to_ascii_uppercase() } else { c });
                            upper = false;
                        }
                    }
                    camel
                } else {
                    key.clone()
                };
                out.push_str(&serde_json::to_string(&key).unwrap());
                out.push(':');
                vary(rng, value, out);
            }
            out.push('}');
        }
        Json::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                vary(rng, item, out);
            }
            out.push(']');
        }
        _ if rng.chance(3) => out.push_str(rng.pick(&[
            "null",
            "true",
            "\"\"",
            "0",
            "-0.0",
            "1.0",
            "1.5",
            "1e2",
            "1e400",
            "-1",
            "\"12\"",
            "\"1.0\"",
            "\"-Infinity\"",
            "\"NaN\"",
            "\"nan\"",
            "\"inf\"",
            "\"RED\"",
            "\"ALSO_RED\"",
            "\"LOW\"",
            "\"NULL_VALUE\"",
            "18446744073709551615",
            "9223372036854775808",
            "4294967296",
            "-2147483649",
            "3.5e38",
            "[]",
            "{}",
            "\"_-8=\"",
            "\"+/8\"",
            "\"1.5s\"",
            "\"-3s\"",
            "\"1970-01-01t00:00:00Z\"",
            "\"2024-02-30T00:00:00Z\"",
            "\"2024-02-29T23:59:59.123456789+01:30\"",
            "\"2024-02-29T23:59:60Z\"",
            "\"9999-12-31T23:59:59-10:00\"",
            "\"fooBar,a.bC\"",
        ])),
        Json::Number(number) if rng.chance(10) => out.push_str(&format!("\"{number}\"")),
        Json::Number(number) if number.is_i64() && rng.chance(5) => {
            out.push_str(&format!("{number}.0"))
        }
        other => out.push_str(&other.to_string()),
    }
}

fn rounds() -> usize {
    std::env::var("JSON_DIFFERENTIAL_ROUNDS").map_or(20_000, |n| n.parse().unwrap())
}

fn descriptors() -> Vec<MessageDescriptor> {
    [(PROTO3, "t"), (PROTO2, "t2")]
        .iter()
        .flat_map(|(source, package)| {
            let files = HashMap::from([("t.proto".to_string(), source.to_string())]);
            let bytes = core::compile_proto_from_sources(files, "t.proto", true).unwrap();
            let pool = core::load_descriptor_pool(&bytes).unwrap();
            pool.all_messages()
                .filter(|m| m.package_name() == *package && !m.is_map_entry())
                .collect::<Vec<_>>()
        })
        .filter(|desc| JsonPlan::build(desc).is_some())
        .collect()
}

fn options(include_default_values: bool) -> JsonOutputOptions {
    JsonOutputOptions {
        pretty: false,
        include_default_values,
    }
}

/// The same document, but for the order of map entries, which prost-reflect does not fix.
fn assert_same_json(direct: &str, reference: &str, context: &dyn Fn() -> String) {
    assert_eq!(
        direct.len(),
        reference.len(),
        "{direct}\n{reference}\n{}",
        context()
    );
    let parse = |text: &str| serde_json::from_str::<Json>(text).unwrap();
    assert_eq!(parse(direct), parse(reference), "{}", context());
}

fn has_map(desc: &MessageDescriptor) -> bool {
    !matches!(desc.name(), "Scalars" | "Lists")
}

#[test]
fn wire_to_json_matches_prost_reflect() {
    let descriptors = descriptors();
    let plans: Vec<_> = descriptors
        .iter()
        .map(|d| JsonPlan::build(d).unwrap())
        .collect();
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let (mut direct_clean, mut clean, mut direct_odd, mut odd) = (0, 0, 0, 0);
    for round in 0..rounds() {
        let i = rng.below(plans.len());
        let style = if round % 2 == 0 {
            Style::Clean
        } else {
            Style::Odd
        };
        let wire = message(&mut rng, style, &descriptors[i], 0);
        let defaults = rng.chance(30);
        let reference = core::protobuf_to_json_string_with_descriptor_options(
            &wire,
            descriptors[i].clone(),
            options(defaults),
        );
        let direct = plans[i].wire_to_json(&wire, defaults);
        let context = || {
            format!(
                "{} {wire:02x?} -> {reference:?}",
                descriptors[i].full_name()
            )
        };
        if let Ok(direct) = &direct {
            let reference = reference
                .as_ref()
                .unwrap_or_else(|_| panic!("only direct: {}", context()));
            if has_map(&descriptors[i]) {
                assert_same_json(direct, reference, &context);
            } else {
                assert_eq!(direct, reference, "{}", context());
            }
        }
        if reference.is_ok() {
            let (hits, total) = match style {
                Style::Clean => (&mut direct_clean, &mut clean),
                Style::Odd => (&mut direct_odd, &mut odd),
            };
            *hits += usize::from(direct.is_ok());
            *total += 1;
        }
    }
    println!("direct: {direct_clean}/{clean} clean, {direct_odd}/{odd} odd");
    // The fast path is not a way to always give up.
    assert!(direct_clean * 100 >= clean * 90, "{direct_clean}/{clean}");
}

#[test]
fn json_to_wire_matches_prost_reflect() {
    let descriptors = descriptors();
    let plans: Vec<_> = descriptors
        .iter()
        .map(|d| JsonPlan::build(d).unwrap())
        .collect();
    let mut rng = Rng(0xD1B5_4A32_D192_ED03);
    let (mut hits, mut total) = (0, 0);
    for _ in 0..rounds() {
        let i = rng.below(plans.len());
        let desc = &descriptors[i];
        let wire = message(&mut rng, Style::Clean, desc, 0);
        let Ok(json) = core::protobuf_to_json_string_with_descriptor_options(
            &wire,
            desc.clone(),
            options(rng.chance(30)),
        ) else {
            continue;
        };
        let mut text = String::new();
        vary(&mut rng, &serde_json::from_str(&json).unwrap(), &mut text);
        // In debug builds, prost-reflect panics on a null list of `Value` or `NullValue`.
        let reference =
            std::panic::catch_unwind(|| core::json_to_protobuf_bytes_with_descriptor(&text, desc));
        let Ok(reference) = reference else { continue };
        let direct = plans[i].json_to_wire(&text);
        if let Ok(direct) = &direct {
            let context = || format!("{} {text}", desc.full_name());
            let reference = reference
                .as_ref()
                .unwrap_or_else(|e| panic!("only direct ({e}): {}", context()));
            if has_map(desc) {
                assert_eq!(direct.len(), reference.len(), "{}", context());
                let decode = |bytes: &[u8]| {
                    core::protobuf_to_json_string_with_descriptor(bytes, desc, false)
                };
                match (decode(direct), decode(reference)) {
                    (Ok(a), Ok(b)) => assert_same_json(&a, &b, &context),
                    (a, b) => assert_eq!(a, b, "{}", context()),
                }
            } else {
                assert_eq!(direct, reference, "{}", context());
            }
        }
        if reference.is_ok() {
            hits += usize::from(direct.is_ok());
            total += 1;
        }
    }
    println!("direct: {hits}/{total}");
    assert!(hits * 100 >= total * 85, "{hits}/{total}");
}

#[test]
fn errors_and_unusual_input_come_from_the_reference_path() {
    let desc = descriptors()
        .into_iter()
        .find(|d| d.full_name() == "t.Node")
        .unwrap();
    let codec = JsonCodec::new(desc.clone());
    for json in [
        "",
        "{",
        "[]",
        "{} x",
        r#"{"nope":1}"#,
        r#"{"id":1}"#,
        r#"{"number":"x"}"#,
        r#"{"text":"a","number":1}"#,
        r#"{"id":"a","id":"b"}"#,
        r#"{"known":{"time":"yesterday"}}"#,
        r#"{"other":"json name wins","renamed":"r"}"#,
        r#"{"id":null,"child":null}"#,
    ] {
        assert_eq!(
            codec.json_to_protobuf(json),
            core::json_to_protobuf_bytes_with_descriptor(json, &desc),
            "{json}"
        );
    }
    for wire in [
        &[0x0a][..],
        &[0x2a, 1, 0xff],
        &[0x2a, 1, b'a', 0x2a, 1, b'b'],
        &[0x40, 1, 0x3a, 1, b'a'],
        &[0x28, 1],
    ] {
        for pretty in [false, true] {
            let options = JsonOutputOptions {
                pretty,
                ..Default::default()
            };
            assert_eq!(
                codec.protobuf_to_json(wire, options),
                core::protobuf_to_json_string_with_descriptor_options(wire, desc.clone(), options),
                "{wire:02x?}"
            );
        }
    }
}

#[test]
fn nesting_beyond_the_fast_path_still_works() {
    let desc = descriptors()
        .into_iter()
        .find(|d| d.full_name() == "t.Node")
        .unwrap();
    let codec = JsonCodec::new(desc.clone());
    for depth in [1, 63, 64, 65, 90, 99, 100, 101, 126, 140] {
        let json = format!(
            "{}{}",
            r#"{"child":"#.repeat(depth) + "{}",
            "}".repeat(depth)
        );
        let reference = core::json_to_protobuf_bytes_with_descriptor(&json, &desc);
        assert_eq!(codec.json_to_protobuf(&json), reference, "{depth}");
        if let Ok(wire) = reference {
            assert_eq!(
                codec.protobuf_to_json(&wire, JsonOutputOptions::default()),
                core::protobuf_to_json_string_with_descriptor(&wire, &desc, false),
                "{depth}"
            );
        }
        let json = format!(
            r#"{{"known":{{"value":{}1{}}}}}"#,
            "[".repeat(depth),
            "]".repeat(depth)
        );
        assert_eq!(
            codec.json_to_protobuf(&json),
            core::json_to_protobuf_bytes_with_descriptor(&json, &desc),
            "{depth}"
        );
    }
}
