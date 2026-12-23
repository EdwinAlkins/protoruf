//! Protobuf wire <-> JSON straight from a precomputed plan, without building a
//! [`DynamicMessage`].
//!
//! This is a fast path, not a second implementation of the JSON mapping: whenever the
//! input is invalid or unusual (a singular field met twice, duplicate map keys, extreme
//! nesting...), it gives up with [`Fallback`] and the caller runs the prost-reflect path
//! of [`crate::core`], which stays the reference for results and error messages.
//! Message types it does not plan (`Any`, `FieldMask`, `Empty`, messages with groups or
//! extensions) go through a [`DynamicMessage`] for their own subtree only.

use super::plan::{NumberIndex, Scalar, scalar};
use super::wire::{
    WIRE_LEN, WIRE_VARINT, close_len, encode_tag, open_len, read_fixed32, read_fixed64, read_len,
    read_tag, read_varint, skip_field, unzigzag32, unzigzag64, write_varint, zigzag32, zigzag64,
};
use super::wkt;
use crate::core;
use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use prost_reflect::prost::Message as _;
use prost_reflect::prost_types::{self, value::Kind as Json};
use prost_reflect::{
    Cardinality, DeserializeOptions, DynamicMessage, EnumDescriptor, FieldDescriptor,
    Kind as ProtoKind, MessageDescriptor,
};
use serde::de::{DeserializeSeed, Deserializer, Error as _, MapAccess, SeqAccess, Visitor};
use std::collections::HashMap;
use std::fmt;
use std::io::Write as _;

/// Messages nested deeper than this take the reference path, which has the real limit.
const MAX_DEPTH: u32 = 64;
/// Same for the JSON values of a `Struct`, each using up to three wire levels.
const MAX_JSON_DEPTH: u32 = 30;

/// The input is not for the fast path.
#[derive(Debug)]
pub struct Fallback;

impl From<String> for Fallback {
    fn from(_: String) -> Self {
        Fallback
    }
}

type Fast<T = ()> = Result<T, Fallback>;

/// What a field, list element or map value holds.
#[derive(Clone, Copy, Debug)]
enum Kind {
    Scalar(Scalar),
    /// Index in [`JsonPlan::messages`].
    Message(usize),
    Timestamp,
    Duration,
    Wrapper(Scalar),
    Struct,
    Value,
    ListValue,
    /// Index in [`JsonPlan::dynamic`].
    Dynamic(usize),
}

#[derive(Clone, Copy, Debug)]
enum Shape {
    Single(Kind),
    List {
        value: Kind,
        packed: bool,
    },
    Map {
        key: Scalar,
        value: Kind,
        /// Whether a default key / value is still written in the entry (proto2).
        key_presence: bool,
        value_presence: bool,
    },
}

#[derive(Debug)]
struct Field {
    number: u32,
    name: String,
    json_name: String,
    /// `"name":`, ready to be written.
    label: Vec<u8>,
    shape: Shape,
    presence: bool,
    /// Bit of the oneof holding the field (0 for none).
    oneof: u64,
}

#[derive(Debug)]
struct MessageType {
    /// Sorted by field number: the order of both the JSON output and the encoding.
    fields: Vec<Field>,
    by_number: NumberIndex,
    /// JSON names, and proto names that are not the JSON name of another field.
    by_name: HashMap<String, usize>,
}

#[derive(Debug)]
struct EnumType {
    /// `google.protobuf.NullValue`: `null` in JSON.
    null: bool,
    default: i32,
    by_name: HashMap<String, i32>,
}

/// The JSON mapping of a message type and of every type it reaches.
#[derive(Debug)]
pub struct JsonPlan {
    messages: Vec<MessageType>,
    enums: Vec<EnumType>,
    dynamic: Vec<MessageDescriptor>,
}

impl JsonPlan {
    /// `None` when the root type itself is one the fast path does not plan.
    pub fn build(root: &MessageDescriptor) -> Option<Self> {
        let mut builder = Builder::default();
        match builder.message(root) {
            Ok(Kind::Message(0)) => Some(Self {
                messages: builder.messages.into_iter().collect::<Option<_>>()?,
                enums: builder.enums,
                dynamic: builder.dynamic,
            }),
            _ => None,
        }
    }

    /// Compact JSON of an encoded message.
    pub fn wire_to_json(&self, data: &[u8], include_default_values: bool) -> Fast<String> {
        let mut writer = Writer {
            plan: self,
            // JSON is typically a few times larger than the wire format.
            out: Vec::with_capacity(data.len().saturating_mul(3).max(128)),
            found: Vec::new(),
            keys: Vec::new(),
            defaults: include_default_values,
        };
        writer.message(0, data, 0)?;
        // SAFETY: only ASCII, field names, checked strings and `serde_json` output (all
        // valid UTF-8) are written.
        Ok(unsafe { String::from_utf8_unchecked(writer.out) })
    }

    /// Wire encoding of a JSON message.
    pub fn json_to_wire(&self, json: &str) -> Fast<Vec<u8>> {
        let mut state = State {
            plan: self,
            out: Vec::with_capacity(json.len()),
            segments: Vec::new(),
        };
        let mut deserializer = serde_json::Deserializer::from_str(json);
        MessageSeed {
            state: &mut state,
            index: 0,
        }
        .deserialize(&mut deserializer)
        .map_err(|_| Fallback)?;
        deserializer.end().map_err(|_| Fallback)?;
        Ok(state.out)
    }
}

/// The names of the declared oneofs, without those standing for `optional` fields.
fn real_oneofs(desc: &MessageDescriptor) -> impl Iterator<Item = String> + '_ {
    desc.oneofs()
        .filter(|oneof| !oneof.is_synthetic())
        .map(|oneof| oneof.name().to_string())
}

#[derive(Default)]
struct Builder {
    /// `None` while the message is being planned.
    messages: Vec<Option<MessageType>>,
    kinds: HashMap<String, Kind>,
    enums: Vec<EnumType>,
    enum_indices: HashMap<String, u32>,
    dynamic: Vec<MessageDescriptor>,
}

impl Builder {
    fn message(&mut self, desc: &MessageDescriptor) -> Result<Kind, String> {
        if let Some(kind) = self.kinds.get(desc.full_name()) {
            return Ok(*kind);
        }
        let kind = match desc.full_name() {
            "google.protobuf.Timestamp" => Kind::Timestamp,
            "google.protobuf.Duration" => Kind::Duration,
            "google.protobuf.Struct" => Kind::Struct,
            "google.protobuf.Value" => Kind::Value,
            "google.protobuf.ListValue" => Kind::ListValue,
            "google.protobuf.DoubleValue" => Kind::Wrapper(Scalar::Double),
            "google.protobuf.FloatValue" => Kind::Wrapper(Scalar::Float),
            "google.protobuf.Int64Value" => Kind::Wrapper(Scalar::Int64),
            "google.protobuf.UInt64Value" => Kind::Wrapper(Scalar::Uint64),
            "google.protobuf.Int32Value" => Kind::Wrapper(Scalar::Int32),
            "google.protobuf.UInt32Value" => Kind::Wrapper(Scalar::Uint32),
            "google.protobuf.BoolValue" => Kind::Wrapper(Scalar::Bool),
            "google.protobuf.StringValue" => Kind::Wrapper(Scalar::String),
            "google.protobuf.BytesValue" => Kind::Wrapper(Scalar::Bytes),
            name => {
                let dynamic = matches!(
                    name,
                    "google.protobuf.Any" | "google.protobuf.FieldMask" | "google.protobuf.Empty"
                ) || desc.extensions().len() > 0
                    || real_oneofs(desc).count() > 64
                    || desc.fields().any(|field| field.is_group());
                if dynamic {
                    self.dynamic.push(desc.clone());
                    Kind::Dynamic(self.dynamic.len() - 1)
                } else {
                    // Known before its fields are planned: types may be recursive.
                    let index = self.messages.len();
                    let kind = Kind::Message(index);
                    self.messages.push(None);
                    self.kinds.insert(name.to_string(), kind);
                    self.messages[index] = Some(self.message_type(desc)?);
                    return Ok(kind);
                }
            }
        };
        self.kinds.insert(desc.full_name().to_string(), kind);
        Ok(kind)
    }

    fn message_type(&mut self, desc: &MessageDescriptor) -> Result<MessageType, String> {
        let oneofs: Vec<String> = real_oneofs(desc).collect();
        let mut fields = desc
            .fields()
            .map(|field| self.field(&field, &oneofs))
            .collect::<Result<Vec<_>, _>>()?;
        fields.sort_by_key(|field| field.number);
        let numbers: Vec<u32> = fields.iter().map(|field| field.number).collect();
        let mut by_name = HashMap::with_capacity(fields.len() * 2);
        for (i, field) in fields.iter().enumerate() {
            by_name.insert(field.name.clone(), i);
        }
        // The JSON name wins over the proto name of another field.
        for (i, field) in fields.iter().enumerate() {
            by_name.insert(field.json_name.clone(), i);
        }
        Ok(MessageType {
            fields,
            by_number: NumberIndex::new(&numbers),
            by_name,
        })
    }

    fn field(&mut self, field: &FieldDescriptor, oneofs: &[String]) -> Result<Field, String> {
        let shape = if field.is_map() {
            let ProtoKind::Message(entry) = field.kind() else {
                return Err(format!("map field {} has no entry type", field.full_name()));
            };
            let (key, value) = (entry.map_entry_key_field(), entry.map_entry_value_field());
            Shape::Map {
                key: scalar(&key.kind())?,
                value: self.kind(&value.kind())?,
                key_presence: key.supports_presence(),
                value_presence: value.supports_presence(),
            }
        } else if field.cardinality() == Cardinality::Repeated {
            Shape::List {
                value: self.kind(&field.kind())?,
                packed: field.is_packed(),
            }
        } else {
            Shape::Single(self.kind(&field.kind())?)
        };
        let mut label = serde_json::to_vec(field.name()).map_err(|e| e.to_string())?;
        label.push(b':');
        let oneof = field
            .containing_oneof()
            .filter(|oneof| !oneof.is_synthetic())
            .and_then(|oneof| oneofs.iter().position(|name| name == oneof.name()));
        Ok(Field {
            number: field.number(),
            name: field.name().to_string(),
            json_name: field.json_name().to_string(),
            label,
            shape,
            presence: field.supports_presence(),
            oneof: oneof.map_or(0, |i| 1 << i),
        })
    }

    fn kind(&mut self, kind: &ProtoKind) -> Result<Kind, String> {
        Ok(match kind {
            ProtoKind::Message(desc) => self.message(desc)?,
            ProtoKind::Enum(desc) => Kind::Scalar(Scalar::Enum(self.enumeration(desc))),
            other => Kind::Scalar(scalar(other)?),
        })
    }

    fn enumeration(&mut self, desc: &EnumDescriptor) -> u32 {
        if let Some(index) = self.enum_indices.get(desc.full_name()) {
            return *index;
        }
        let index = self.enums.len() as u32;
        self.enums.push(EnumType {
            null: desc.full_name() == "google.protobuf.NullValue",
            default: desc.default_value().number(),
            by_name: desc
                .values()
                .map(|value| (value.name().to_string(), value.number()))
                .collect(),
        });
        self.enum_indices
            .insert(desc.full_name().to_string(), index);
        index
    }
}

/// Whether the given ranges of `buf` all differ.
fn all_distinct(buf: &[u8], ranges: &mut [(usize, usize)]) -> bool {
    let text = |range: &(usize, usize)| &buf[range.0..range.1];
    // Often sorted already, which one pass tells.
    if ranges.windows(2).all(|w| text(&w[0]) < text(&w[1])) {
        return true;
    }
    ranges.sort_unstable_by(|a, b| text(a).cmp(text(b)));
    ranges.windows(2).all(|w| text(&w[0]) != text(&w[1]))
}

// ---------------------------------------------------------------- wire -> JSON

/// One occurrence of a known field in a message.
#[derive(Clone, Copy)]
struct Found {
    field: usize,
    wire_type: u8,
    pos: usize,
}

struct Writer<'p> {
    plan: &'p JsonPlan,
    out: Vec<u8>,
    /// Fields of the messages being written, innermost last.
    found: Vec<Found>,
    /// Keys (as ranges of `out`) of the maps being written, innermost last.
    keys: Vec<(usize, usize)>,
    defaults: bool,
}

impl Writer<'_> {
    fn json<T: serde::Serialize + ?Sized>(&mut self, value: &T) -> Fast {
        serde_json::to_writer(&mut self.out, value).map_err(|_| Fallback)
    }

    fn message(&mut self, index: usize, data: &[u8], depth: u32) -> Fast {
        if depth > MAX_DEPTH {
            return Err(Fallback);
        }
        let plan = self.plan;
        let message = &plan.messages[index];
        let base = self.found.len();
        let (mut pos, mut last, mut sorted) = (0, 0, true);
        while pos < data.len() {
            let (number, wire_type) = read_tag(data, &mut pos)?;
            let start = pos;
            skip_field(data, &mut pos, wire_type)?;
            if let Some(field) = message.by_number.get(number) {
                sorted &= field >= last;
                last = field;
                self.found.push(Found {
                    field,
                    wire_type,
                    pos: start,
                });
            }
        }
        if !sorted {
            // Stable: the elements of a repeated field keep their order.
            self.found[base..].sort_by_key(|found| found.field);
        }

        self.out.push(b'{');
        let (body, end) = (self.out.len(), self.found.len());
        let (mut next, mut index, mut oneofs) = (base, 0, 0u64);
        loop {
            if self.defaults {
                if index == message.fields.len() {
                    break;
                }
            } else if next == end {
                break;
            } else {
                index = self.found[next].field;
            }
            let from = next;
            while next < end && self.found[next].field == index {
                next += 1;
            }
            let field = &message.fields[index];
            if next > from {
                if oneofs & field.oneof != 0 {
                    return Err(Fallback); // several members: the last one wins
                }
                oneofs |= field.oneof;
            }
            let mark = self.out.len();
            if mark > body {
                self.out.push(b',');
            }
            self.out.extend_from_slice(&field.label);
            if !self.field(field, data, from, next, depth)? {
                self.out.truncate(mark);
            }
            index += 1;
        }
        self.found.truncate(base);
        self.out.push(b'}');
        Ok(())
    }

    /// Write the value of a field found at `self.found[from..to]`. False if the field is
    /// to be left out.
    fn field(
        &mut self,
        field: &Field,
        data: &[u8],
        from: usize,
        to: usize,
        depth: u32,
    ) -> Fast<bool> {
        match field.shape {
            Shape::Single(kind) => match to - from {
                0 if field.presence => Ok(false),
                0 => self.default_value(kind, depth).map(|()| true),
                1 => {
                    let found = self.found[from];
                    let mut pos = found.pos;
                    let default = self.value(kind, found.wire_type, data, &mut pos, depth)?;
                    Ok(field.presence || self.defaults || !default)
                }
                _ => Err(Fallback), // merged, or the last one wins
            },
            Shape::List { value, .. } => {
                self.out.push(b'[');
                let start = self.out.len();
                for i in from..to {
                    let found = self.found[i];
                    let mut pos = found.pos;
                    match value {
                        Kind::Scalar(scalar)
                            if found.wire_type == WIRE_LEN && scalar.packable() =>
                        {
                            let packed = read_len(data, &mut pos)?;
                            let mut p = 0;
                            while p < packed.len() {
                                self.comma(start);
                                self.scalar(scalar, packed, &mut p)?;
                            }
                        }
                        _ => {
                            self.comma(start);
                            self.value(value, found.wire_type, data, &mut pos, depth)?;
                        }
                    }
                }
                let empty = self.out.len() == start;
                self.out.push(b']');
                Ok(!empty || self.defaults)
            }
            Shape::Map { key, value, .. } => {
                self.out.push(b'{');
                let start = self.out.len();
                let base = self.keys.len();
                for i in from..to {
                    let found = self.found[i];
                    if found.wire_type != WIRE_LEN {
                        return Err(Fallback);
                    }
                    let mut pos = found.pos;
                    let entry = read_len(data, &mut pos)?;
                    self.comma(start);
                    self.map_entry(key, value, entry, depth)?;
                }
                if !all_distinct(&self.out, &mut self.keys[base..]) {
                    return Err(Fallback);
                }
                self.keys.truncate(base);
                self.out.push(b'}');
                Ok(true)
            }
        }
    }

    #[inline]
    fn comma(&mut self, start: usize) {
        if self.out.len() > start {
            self.out.push(b',');
        }
    }

    fn map_entry(&mut self, key: Scalar, value: Kind, entry: &[u8], depth: u32) -> Fast {
        // Where the key and the value are, each expected once.
        let mut parts: [Option<(u8, usize)>; 2] = [None; 2];
        let mut pos = 0;
        while pos < entry.len() {
            let (number, wire_type) = read_tag(entry, &mut pos)?;
            if let 1 | 2 = number
                && parts[number as usize - 1]
                    .replace((wire_type, pos))
                    .is_some()
            {
                return Err(Fallback);
            }
            skip_field(entry, &mut pos, wire_type)?;
        }
        let start = self.out.len();
        let quoted = key != Scalar::String;
        if quoted {
            self.out.push(b'"');
        }
        match parts[0] {
            Some((wire_type, _)) if wire_type != key.wire_type() => return Err(Fallback),
            Some((_, mut pos)) => {
                self.scalar(key, entry, &mut pos)?;
            }
            None => self.default_scalar(key)?,
        }
        if quoted {
            self.out.push(b'"');
        }
        self.keys.push((start, self.out.len()));
        self.out.push(b':');
        match parts[1] {
            Some((wire_type, mut pos)) => self
                .value(value, wire_type, entry, &mut pos, depth)
                .map(|_| ()),
            None => self.default_value(value, depth),
        }
    }

    /// Write a value; whether it is the default one (for a scalar).
    fn value(
        &mut self,
        kind: Kind,
        wire_type: u8,
        data: &[u8],
        pos: &mut usize,
        depth: u32,
    ) -> Fast<bool> {
        if let Kind::Scalar(scalar) = kind {
            if wire_type != scalar.wire_type() {
                return Err(Fallback);
            }
            return self.scalar(scalar, data, pos);
        }
        if wire_type != WIRE_LEN {
            return Err(Fallback);
        }
        let payload = read_len(data, pos)?;
        self.payload(kind, payload, depth + 1)?;
        Ok(false)
    }

    fn default_value(&mut self, kind: Kind, depth: u32) -> Fast {
        match kind {
            Kind::Scalar(scalar) => self.default_scalar(scalar),
            _ => self.payload(kind, &[], depth + 1),
        }
    }

    fn default_scalar(&mut self, scalar: Scalar) -> Fast {
        let text: &[u8] = match scalar {
            Scalar::Double | Scalar::Float => b"0.0",
            Scalar::Bool => b"false",
            Scalar::String | Scalar::Bytes => b"\"\"",
            Scalar::Enum(index) => {
                let default = self.plan.enums[index as usize].default;
                return self.enum_number(index, default).map(|_| ());
            }
            _ => b"0",
        };
        self.out.extend_from_slice(text);
        Ok(())
    }

    fn enum_number(&mut self, index: u32, number: i32) -> Fast<bool> {
        let plan = &self.plan.enums[index as usize];
        if plan.null {
            self.out.extend_from_slice(b"null");
        } else {
            self.json(&number)?;
        }
        Ok(number == plan.default)
    }

    fn scalar(&mut self, scalar: Scalar, data: &[u8], pos: &mut usize) -> Fast<bool> {
        macro_rules! integer {
            ($value:expr) => {{
                let value = $value;
                self.json(&value)?;
                Ok(value == 0)
            }};
        }
        macro_rules! float {
            ($value:expr) => {{
                let value = $value;
                if value.is_finite() {
                    self.json(&value)?;
                } else if value.is_nan() {
                    self.out.extend_from_slice(b"\"NaN\"");
                } else if value > 0.0 {
                    self.out.extend_from_slice(b"\"Infinity\"");
                } else {
                    self.out.extend_from_slice(b"\"-Infinity\"");
                }
                Ok(value == 0.0)
            }};
        }
        match scalar {
            Scalar::Double => float!(f64::from_bits(read_fixed64(data, pos)?)),
            Scalar::Float => float!(f32::from_bits(read_fixed32(data, pos)?)),
            Scalar::Int32 => integer!(read_varint(data, pos)? as i32),
            Scalar::Int64 => integer!(read_varint(data, pos)? as i64),
            Scalar::Uint32 => integer!(read_varint(data, pos)? as u32),
            Scalar::Uint64 => integer!(read_varint(data, pos)?),
            Scalar::Sint32 => integer!(unzigzag32(read_varint(data, pos)?)),
            Scalar::Sint64 => integer!(unzigzag64(read_varint(data, pos)?)),
            Scalar::Fixed32 => integer!(read_fixed32(data, pos)?),
            Scalar::Fixed64 => integer!(read_fixed64(data, pos)?),
            Scalar::Sfixed32 => integer!(read_fixed32(data, pos)? as i32),
            Scalar::Sfixed64 => integer!(read_fixed64(data, pos)? as i64),
            Scalar::Bool => {
                let value = read_varint(data, pos)? != 0;
                self.json(&value)?;
                Ok(!value)
            }
            Scalar::String => {
                let text = std::str::from_utf8(read_len(data, pos)?).map_err(|_| Fallback)?;
                self.json(text)?;
                Ok(text.is_empty())
            }
            Scalar::Bytes => {
                let bytes = read_len(data, pos)?;
                self.out.push(b'"');
                let start = self.out.len();
                self.out.resize(start + bytes.len().div_ceil(3) * 4, 0);
                BASE64_STANDARD
                    .encode_slice(bytes, &mut self.out[start..])
                    .map_err(|_| Fallback)?;
                self.out.push(b'"');
                Ok(bytes.is_empty())
            }
            Scalar::Enum(index) => {
                let number = read_varint(data, pos)? as i32;
                self.enum_number(index, number)
            }
        }
    }

    /// Write a message or well-known type from its payload.
    fn payload(&mut self, kind: Kind, payload: &[u8], depth: u32) -> Fast {
        if depth > MAX_DEPTH {
            return Err(Fallback);
        }
        match kind {
            Kind::Scalar(_) => unreachable!("scalars have no payload"),
            Kind::Message(index) => self.message(index, payload, depth),
            Kind::Timestamp => {
                let (seconds, nanos) = read_seconds_nanos(payload)?;
                wkt::check_timestamp(seconds, nanos)?;
                let c = wkt::timestamp_to_civil(seconds);
                self.out.push(b'"');
                for (value, separator) in [
                    ((c.year / 100) as u8, None),
                    ((c.year % 100) as u8, Some(b'-')),
                    (c.month, Some(b'-')),
                    (c.day, Some(b'T')),
                    (c.hour, Some(b':')),
                    (c.minute, Some(b':')),
                    (c.second, None),
                ] {
                    self.out.extend([b'0' + value / 10, b'0' + value % 10]);
                    self.out.extend(separator);
                }
                // Nothing, milliseconds, microseconds or nanoseconds.
                let written = match nanos {
                    0 => Ok(()),
                    n if n % 1_000_000 == 0 => write!(self.out, ".{:03}", n / 1_000_000),
                    n if n % 1_000 == 0 => write!(self.out, ".{:06}", n / 1_000),
                    n => write!(self.out, ".{n:09}"),
                };
                written.map_err(|_| Fallback)?;
                self.out.extend_from_slice(b"Z\"");
                Ok(())
            }
            Kind::Duration => {
                let (seconds, nanos) = read_seconds_nanos(payload)?;
                wkt::check_duration(seconds, nanos)?;
                let duration = prost_types::Duration { seconds, nanos };
                write!(self.out, "\"{duration}\"").map_err(|_| Fallback)
            }
            Kind::Wrapper(scalar) => {
                let mut found = None;
                let mut pos = 0;
                while pos < payload.len() {
                    let (number, wire_type) = read_tag(payload, &mut pos)?;
                    if number == 1
                        && (wire_type != scalar.wire_type() || found.replace(pos).is_some())
                    {
                        return Err(Fallback);
                    }
                    skip_field(payload, &mut pos, wire_type)?;
                }
                let start = self.out.len();
                let default = match found {
                    None => true,
                    Some(mut pos) => self.scalar(scalar, payload, &mut pos)?,
                };
                if default {
                    // -0.0 is written 0.0: prost drops a wrapped zero, whatever its sign.
                    self.out.truncate(start);
                    self.default_scalar(scalar)?;
                }
                // Unlike a plain field, a wrapped NaN or infinity is `null`.
                if matches!(scalar, Scalar::Double | Scalar::Float) && self.out[start] == b'"' {
                    self.out.truncate(start);
                    self.out.extend_from_slice(b"null");
                }
                Ok(())
            }
            Kind::Struct => {
                let value = prost_types::Struct::decode(payload).map_err(|_| Fallback)?;
                self.json_struct(&value, depth, 0)
            }
            Kind::ListValue => {
                let value = prost_types::ListValue::decode(payload).map_err(|_| Fallback)?;
                self.json_list(&value, depth, 0)
            }
            Kind::Value => {
                let value = prost_types::Value::decode(payload).map_err(|_| Fallback)?;
                self.json_value(&value, depth, 0)
            }
            Kind::Dynamic(index) => {
                let message = DynamicMessage::decode(self.plan.dynamic[index].clone(), payload)
                    .map_err(|_| Fallback)?;
                message
                    .serialize_with_options(
                        &mut serde_json::Serializer::new(&mut self.out),
                        &core::serialize_options(self.defaults),
                    )
                    .map_err(|_| Fallback)
            }
        }
    }

    fn json_struct(&mut self, value: &prost_types::Struct, depth: u32, level: u32) -> Fast {
        self.out.push(b'{');
        let start = self.out.len();
        for (key, value) in &value.fields {
            self.comma(start);
            self.json(key)?;
            self.out.push(b':');
            self.json_value(value, depth, level + 1)?;
        }
        self.out.push(b'}');
        Ok(())
    }

    fn json_list(&mut self, value: &prost_types::ListValue, depth: u32, level: u32) -> Fast {
        self.out.push(b'[');
        let start = self.out.len();
        for value in &value.values {
            self.comma(start);
            self.json_value(value, depth, level + 1)?;
        }
        self.out.push(b']');
        Ok(())
    }

    fn json_value(&mut self, value: &prost_types::Value, depth: u32, level: u32) -> Fast {
        // The reference path counts these levels on top of those of the message.
        if depth + 3 * level > 3 * MAX_JSON_DEPTH {
            return Err(Fallback);
        }
        match &value.kind {
            None | Some(Json::NullValue(_)) => {
                self.out.extend_from_slice(b"null");
                Ok(())
            }
            Some(Json::BoolValue(value)) => self.json(value),
            Some(Json::NumberValue(value)) if value.is_finite() => self.json(value),
            Some(Json::NumberValue(_)) => Err(Fallback),
            Some(Json::StringValue(value)) => self.json(value),
            Some(Json::ListValue(value)) => self.json_list(value, depth, level),
            Some(Json::StructValue(value)) => self.json_struct(value, depth, level),
        }
    }
}

/// The `seconds` (1) and `nanos` (2) of a Timestamp or Duration, each expected once.
fn read_seconds_nanos(payload: &[u8]) -> Fast<(i64, i32)> {
    let mut parts: [Option<u64>; 2] = [None; 2];
    let mut pos = 0;
    while pos < payload.len() {
        let (number, wire_type) = read_tag(payload, &mut pos)?;
        if let 1 | 2 = number {
            if wire_type != WIRE_VARINT {
                return Err(Fallback);
            }
            let value = read_varint(payload, &mut pos)?;
            if parts[number as usize - 1].replace(value).is_some() {
                return Err(Fallback);
            }
        } else {
            skip_field(payload, &mut pos, wire_type)?;
        }
    }
    Ok((parts[0].unwrap_or(0) as i64, parts[1].unwrap_or(0) as i32))
}

// ---------------------------------------------------------------- JSON -> wire

struct State<'p> {
    plan: &'p JsonPlan,
    out: Vec<u8>,
    /// `(field number, start in out)` of the fields of the messages being read,
    /// innermost last.
    segments: Vec<(u32, usize)>,
}

impl State<'_> {
    /// Put the fields of the message whose segments start at `base` in field-number
    /// order, the canonical encoding. False if a field is there twice.
    fn sort_fields(&mut self, base: usize) -> bool {
        let Some(&(_, first)) = self.segments.get(base) else {
            return true;
        };
        let mut fields: Vec<(u32, usize, usize)> = Vec::with_capacity(self.segments.len() - base);
        for (i, &(number, start)) in self.segments.iter().enumerate().skip(base) {
            let end = self.segments.get(i + 1).map_or(self.out.len(), |s| s.1);
            fields.push((number, start, end));
        }
        fields.sort_unstable();
        let mut sorted = Vec::with_capacity(self.out.len() - first);
        for &(_, start, end) in &fields {
            sorted.extend_from_slice(&self.out[start..end]);
        }
        self.out[first..].copy_from_slice(&sorted);
        fields.windows(2).all(|w| w[0].0 != w[1].0)
    }
}

/// The cause does not matter: the reference path makes the error message.
fn give_up<T, E: serde::de::Error>() -> Result<T, E> {
    Err(E::custom("fallback"))
}

struct MessageSeed<'a, 'p> {
    state: &'a mut State<'p>,
    index: usize,
}

impl<'de> DeserializeSeed<'de> for MessageSeed<'_, '_> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        deserializer.deserialize_map(self)
    }
}

impl<'de> Visitor<'de> for MessageSeed<'_, '_> {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a map")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        let state = self.state;
        let message = &state.plan.messages[self.index];
        let base = state.segments.len();
        let (mut expected, mut last, mut sorted, mut oneofs) = (0, 0, true, 0u64);
        while let Some(index) = map.next_key_seed(NameSeed { message, expected })? {
            let field = &message.fields[index];
            let start = state.out.len();
            if map.next_value_seed(FieldSeed {
                state: &mut *state,
                field,
            })? {
                if oneofs & field.oneof != 0 {
                    return give_up();
                }
                oneofs |= field.oneof;
                sorted &= field.number > last;
                last = field.number;
                state.segments.push((field.number, start));
            }
            expected = index + 1;
        }
        if !sorted && !state.sort_fields(base) {
            return give_up();
        }
        state.segments.truncate(base);
        Ok(())
    }
}

/// A key: the index of its field. Keys often come in field order, so the field after
/// the previous one is tried first.
struct NameSeed<'a> {
    message: &'a MessageType,
    expected: usize,
}

impl<'de> DeserializeSeed<'de> for NameSeed<'_> {
    type Value = usize;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<usize, D::Error> {
        deserializer.deserialize_str(self)
    }
}

impl Visitor<'_> for NameSeed<'_> {
    type Value = usize;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a field name")
    }

    fn visit_str<E: serde::de::Error>(self, name: &str) -> Result<usize, E> {
        // Only the JSON name: a proto name may be the JSON name of another field.
        if let Some(field) = self.message.fields.get(self.expected)
            && field.json_name == name
        {
            return Ok(self.expected);
        }
        match self.message.by_name.get(name) {
            Some(index) => Ok(*index),
            None => give_up(),
        }
    }
}

/// The value of a field, written with its tag. False when it is left unset (`null`).
struct FieldSeed<'a, 'p> {
    state: &'a mut State<'p>,
    field: &'p Field,
}

impl<'de> DeserializeSeed<'de> for FieldSeed<'_, '_> {
    type Value = bool;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<bool, D::Error> {
        deserializer.deserialize_option(self)
    }
}

impl<'de> Visitor<'de> for FieldSeed<'_, '_> {
    type Value = bool;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a field value")
    }

    fn visit_none<E: serde::de::Error>(self) -> Result<bool, E> {
        let out = &mut self.state.out;
        match self.field.shape {
            // A set `Value` holding null.
            Shape::Single(Kind::Value) => {
                write_varint(out, encode_tag(self.field.number, WIRE_LEN));
                out.extend_from_slice(&[2, 8, 0]);
                Ok(true)
            }
            Shape::Single(Kind::Scalar(Scalar::Enum(index)))
                if self.state.plan.enums[index as usize].null =>
            {
                if self.field.presence {
                    write_varint(out, encode_tag(self.field.number, WIRE_VARINT));
                    out.push(0);
                }
                Ok(true)
            }
            // The reference path reads a null list of these as `[null]`.
            Shape::List {
                value: Kind::Value, ..
            } => give_up(),
            Shape::List {
                value: Kind::Scalar(Scalar::Enum(index)),
                ..
            } if self.state.plan.enums[index as usize].null => give_up(),
            _ => Ok(false),
        }
    }

    fn visit_unit<E: serde::de::Error>(self) -> Result<bool, E> {
        self.visit_none()
    }

    fn visit_some<D: Deserializer<'de>>(self, deserializer: D) -> Result<bool, D::Error> {
        let FieldSeed { state, field } = self;
        let number = field.number;
        match field.shape {
            Shape::Single(kind) => ValueSeed {
                state,
                kind,
                number,
                keep_default: field.presence,
            }
            .deserialize(deserializer)?,
            Shape::List { value, packed } => deserializer.deserialize_seq(ListVisitor {
                state,
                kind: value,
                number,
                packed,
            })?,
            Shape::Map {
                key,
                value,
                key_presence,
                value_presence,
            } => deserializer.deserialize_map(MapVisitor {
                state,
                number,
                key,
                value,
                key_presence,
                value_presence,
            })?,
        }
        Ok(true)
    }
}

/// A value with its tag, or without one when `number` is 0 (in a packed list).
struct ValueSeed<'a, 'p> {
    state: &'a mut State<'p>,
    kind: Kind,
    number: u32,
    /// Write the value even if it is the default of a scalar.
    keep_default: bool,
}

impl<'de> DeserializeSeed<'de> for ValueSeed<'_, '_> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        let ValueSeed {
            state,
            kind,
            number,
            keep_default,
        } = self;
        if let Kind::Scalar(scalar) = kind {
            return deserializer.deserialize_any(ScalarVisitor {
                state,
                scalar,
                number,
                keep_default,
            });
        }
        write_varint(&mut state.out, encode_tag(number, WIRE_LEN));
        let start = open_len(&mut state.out);
        match kind {
            Kind::Scalar(_) => unreachable!("handled above"),
            Kind::Message(index) => deserializer.deserialize_map(MessageSeed {
                state: &mut *state,
                index,
            })?,
            Kind::Timestamp => deserializer.deserialize_str(TimeVisitor {
                out: &mut state.out,
                duration: false,
            })?,
            Kind::Duration => deserializer.deserialize_str(TimeVisitor {
                out: &mut state.out,
                duration: true,
            })?,
            Kind::Wrapper(scalar) => deserializer.deserialize_any(ScalarVisitor {
                state: &mut *state,
                scalar,
                number: 1,
                keep_default: false,
            })?,
            Kind::Struct | Kind::ListValue | Kind::Value => {
                let value = deserializer.deserialize_any(JsonVisitor { level: 0 })?;
                let encoded = match (kind, value.kind) {
                    (Kind::Struct, Some(Json::StructValue(value))) => value.encode(&mut state.out),
                    (Kind::ListValue, Some(Json::ListValue(value))) => value.encode(&mut state.out),
                    (Kind::Value, kind) => prost_types::Value { kind }.encode(&mut state.out),
                    _ => return give_up(),
                };
                encoded.map_err(D::Error::custom)?;
            }
            Kind::Dynamic(index) => DynamicMessage::deserialize_with_options(
                state.plan.dynamic[index].clone(),
                deserializer,
                &DeserializeOptions::new(),
            )?
            .encode(&mut state.out)
            .map_err(D::Error::custom)?,
        }
        close_len(&mut state.out, start);
        Ok(())
    }
}

struct ListVisitor<'a, 'p> {
    state: &'a mut State<'p>,
    kind: Kind,
    number: u32,
    packed: bool,
}

impl<'de> Visitor<'de> for ListVisitor<'_, '_> {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a list")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
        let ListVisitor {
            state,
            kind,
            number,
            packed,
        } = self;
        let begin = state.out.len();
        let mut start = 0;
        if packed {
            write_varint(&mut state.out, encode_tag(number, WIRE_LEN));
            start = open_len(&mut state.out);
        }
        let mut empty = true;
        while seq
            .next_element_seed(ValueSeed {
                state: &mut *state,
                kind,
                number: if packed { 0 } else { number },
                keep_default: true,
            })?
            .is_some()
        {
            empty = false;
        }
        if packed {
            if empty {
                state.out.truncate(begin);
            } else {
                close_len(&mut state.out, start);
            }
        }
        Ok(())
    }
}

struct MapVisitor<'a, 'p> {
    state: &'a mut State<'p>,
    number: u32,
    key: Scalar,
    value: Kind,
    key_presence: bool,
    value_presence: bool,
}

impl<'de> Visitor<'de> for MapVisitor<'_, '_> {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a map")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        let state = self.state;
        let begin = state.out.len();
        while let Some(start) = map.next_key_seed(KeySeed {
            out: &mut state.out,
            number: self.number,
            key: self.key,
            keep_default: self.key_presence,
        })? {
            map.next_value_seed(ValueSeed {
                state: &mut *state,
                kind: self.value,
                number: 2,
                keep_default: self.value_presence,
            })?;
            close_len(&mut state.out, start);
        }
        if distinct_keys(&state.out[begin..]) {
            Ok(())
        } else {
            give_up() // the last one wins
        }
    }
}

/// Whether the map entries just written to `entries` all have different keys.
fn distinct_keys(entries: &[u8]) -> bool {
    let mut keys = Vec::new();
    let mut pos = 0;
    while pos < entries.len() {
        let Ok(payload) = read_tag(entries, &mut pos).and_then(|_| read_len(entries, &mut pos))
        else {
            return false;
        };
        let start = pos - payload.len();
        // The key comes first; a default one is left out (an empty range).
        let mut p = 0;
        let key = match read_tag(payload, &mut p) {
            Ok((1, wire_type)) if skip_field(payload, &mut p, wire_type).is_ok() => p,
            _ => 0,
        };
        keys.push((start, start + key));
    }
    all_distinct(entries, &mut keys)
}

/// Open a map entry with its key; the position to give to [`close_len`].
struct KeySeed<'a> {
    out: &'a mut Vec<u8>,
    number: u32,
    key: Scalar,
    keep_default: bool,
}

impl<'de> DeserializeSeed<'de> for KeySeed<'_> {
    type Value = usize;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<usize, D::Error> {
        deserializer.deserialize_str(self)
    }
}

impl Visitor<'_> for KeySeed<'_> {
    type Value = usize;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a map key")
    }

    fn visit_str<E: serde::de::Error>(self, text: &str) -> Result<usize, E> {
        let KeySeed {
            out,
            number,
            key,
            keep_default,
        } = self;
        write_varint(out, encode_tag(number, WIRE_LEN));
        let start = open_len(out);
        let value = match key {
            Scalar::String => Encoded::Len(text.as_bytes()),
            Scalar::Bool => Encoded::Varint(u64::from(text.parse::<bool>().map_err(E::custom)?)),
            _ => match Encoded::integer_from_str(key, text) {
                Some(value) => value,
                None => return give_up(),
            },
        };
        if keep_default || !value.is_zero() {
            value.write(out, 1, key);
        }
        Ok(start)
    }
}

/// An encoded scalar.
enum Encoded<'a> {
    Varint(u64),
    I32(u32),
    I64(u64),
    Len(&'a [u8]),
}

/// Call `$make` with the integer type of a scalar (enums excluded).
macro_rules! by_integer_type {
    ($scalar:expr, $make:ident) => {
        match $scalar {
            Scalar::Int32 => $make!(i32, |v| Encoded::Varint(v as i64 as u64)),
            Scalar::Int64 => $make!(i64, |v| Encoded::Varint(v as u64)),
            Scalar::Uint32 => $make!(u32, |v| Encoded::Varint(u64::from(v))),
            Scalar::Uint64 => $make!(u64, |v| Encoded::Varint(v)),
            Scalar::Sint32 => $make!(i32, |v| Encoded::Varint(zigzag32(v))),
            Scalar::Sint64 => $make!(i64, |v| Encoded::Varint(zigzag64(v))),
            Scalar::Fixed32 => $make!(u32, |v| Encoded::I32(v)),
            Scalar::Fixed64 => $make!(u64, |v| Encoded::I64(v)),
            Scalar::Sfixed32 => $make!(i32, |v| Encoded::I32(v as u32)),
            Scalar::Sfixed64 => $make!(i64, |v| Encoded::I64(v as u64)),
            _ => None,
        }
    };
}

impl<'a> Encoded<'a> {
    fn integer_from_str(scalar: Scalar, text: &str) -> Option<Self> {
        macro_rules! make {
            ($ty:ty, |$v:ident| $encode:expr) => {
                text.parse::<$ty>().ok().map(|$v| $encode)
            };
        }
        by_integer_type!(scalar, make)
    }

    fn integer_from<T>(scalar: Scalar, value: T) -> Option<Self>
    where
        i32: TryFrom<T>,
        i64: TryFrom<T>,
        u32: TryFrom<T>,
        u64: TryFrom<T>,
    {
        macro_rules! make {
            ($ty:ty, |$v:ident| $encode:expr) => {
                <$ty>::try_from(value).ok().map(|$v| $encode)
            };
        }
        by_integer_type!(scalar, make)
    }

    /// A number such as `1.0` or `1e3`, as long as it is an integer in range.
    fn integer_from_f64(scalar: Scalar, value: f64) -> Option<Self> {
        if value.fract() != 0.0 {
            return None;
        }
        macro_rules! make {
            ($ty:ty, |$v:ident| $encode:expr) => {
                (value >= <$ty>::MIN as f64 && value <= <$ty>::MAX as f64).then(|| {
                    let $v = value as $ty;
                    $encode
                })
            };
        }
        by_integer_type!(scalar, make)
    }

    fn is_zero(&self) -> bool {
        match self {
            Encoded::Varint(v) | Encoded::I64(v) => *v == 0,
            Encoded::I32(v) => *v == 0,
            Encoded::Len(bytes) => bytes.is_empty(),
        }
    }

    fn write(&self, out: &mut Vec<u8>, number: u32, scalar: Scalar) {
        if number != 0 {
            write_varint(out, encode_tag(number, scalar.wire_type()));
        }
        match self {
            Encoded::Varint(v) => write_varint(out, *v),
            Encoded::I32(v) => out.extend_from_slice(&v.to_le_bytes()),
            Encoded::I64(v) => out.extend_from_slice(&v.to_le_bytes()),
            Encoded::Len(bytes) => {
                write_varint(out, bytes.len() as u64);
                out.extend_from_slice(bytes);
            }
        }
    }
}

struct ScalarVisitor<'a, 'p> {
    state: &'a mut State<'p>,
    scalar: Scalar,
    number: u32,
    keep_default: bool,
}

impl ScalarVisitor<'_, '_> {
    fn put<E: serde::de::Error>(self, value: Option<Encoded<'_>>, default: bool) -> Result<(), E> {
        let Some(value) = value else {
            return give_up();
        };
        if self.keep_default || !default {
            value.write(&mut self.state.out, self.number, self.scalar);
        }
        Ok(())
    }

    fn integer<E: serde::de::Error>(self, value: Option<Encoded<'_>>) -> Result<(), E> {
        let default = value.as_ref().is_some_and(Encoded::is_zero);
        self.put(value, default)
    }

    fn enum_number<E: serde::de::Error>(self, index: u32, number: Option<i32>) -> Result<(), E> {
        let plan = &self.state.plan.enums[index as usize];
        let (null, default) = (plan.null, number == Some(plan.default));
        let number = number.filter(|_| !null);
        self.put(number.map(|n| Encoded::Varint(n as i64 as u64)), default)
    }

    fn double<E: serde::de::Error>(self, value: f64) -> Result<(), E> {
        // -0.0 is a default value too.
        self.put(Some(Encoded::I64(value.to_bits())), value == 0.0)
    }

    fn float<E: serde::de::Error>(self, value: f32) -> Result<(), E> {
        self.put(Some(Encoded::I32(value.to_bits())), value == 0.0)
    }
}

impl Visitor<'_> for ScalarVisitor<'_, '_> {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a scalar")
    }

    fn visit_bool<E: serde::de::Error>(self, value: bool) -> Result<(), E> {
        match self.scalar {
            Scalar::Bool => self.put(Some(Encoded::Varint(u64::from(value))), !value),
            _ => give_up(),
        }
    }

    #[inline]
    fn visit_i64<E: serde::de::Error>(self, value: i64) -> Result<(), E> {
        match self.scalar {
            Scalar::Double => self.double(value as f64),
            Scalar::Float => self.float(value as f32),
            Scalar::Enum(index) => self.enum_number(index, i32::try_from(value).ok()),
            scalar => self.integer(Encoded::integer_from(scalar, value)),
        }
    }

    #[inline]
    fn visit_u64<E: serde::de::Error>(self, value: u64) -> Result<(), E> {
        match self.scalar {
            Scalar::Double => self.double(value as f64),
            Scalar::Float => self.float(value as f32),
            Scalar::Enum(index) => self.enum_number(index, i32::try_from(value).ok()),
            scalar => self.integer(Encoded::integer_from(scalar, value)),
        }
    }

    #[inline]
    fn visit_f64<E: serde::de::Error>(self, value: f64) -> Result<(), E> {
        match self.scalar {
            Scalar::Double => self.double(value),
            Scalar::Float if value >= f64::from(f32::MIN) && value <= f64::from(f32::MAX) => {
                self.float(value as f32)
            }
            Scalar::Float | Scalar::Enum(_) => give_up(),
            scalar => self.integer(Encoded::integer_from_f64(scalar, value)),
        }
    }

    fn visit_str<E: serde::de::Error>(self, text: &str) -> Result<(), E> {
        match self.scalar {
            Scalar::String => self.put(Some(Encoded::Len(text.as_bytes())), text.is_empty()),
            Scalar::Bytes => match decode_base64(text) {
                Some(bytes) => self.put(Some(Encoded::Len(&bytes)), bytes.is_empty()),
                None => give_up(),
            },
            // `parse` also reads "Infinity", "-Infinity" and "NaN".
            Scalar::Double => match text.parse() {
                Ok(value) => self.double(value),
                Err(_) => give_up(),
            },
            Scalar::Float => match text.parse() {
                Ok(value) => self.float(value),
                Err(_) => give_up(),
            },
            Scalar::Enum(index) => {
                let plan = &self.state.plan.enums[index as usize];
                let number = plan.by_name.get(text).copied();
                self.enum_number(index, number)
            }
            scalar => self.integer(Encoded::integer_from_str(scalar, text)),
        }
    }

    /// Only for a `NullValue` in a list or a map.
    fn visit_unit<E: serde::de::Error>(self) -> Result<(), E> {
        match self.scalar {
            Scalar::Enum(index) if self.state.plan.enums[index as usize].null => {
                self.put(Some(Encoded::Varint(0)), true)
            }
            _ => give_up(),
        }
    }
}

/// Standard or URL-safe base64, padded or not.
fn decode_base64(text: &str) -> Option<Vec<u8>> {
    use base64::alphabet;
    use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
    const CONFIG: GeneralPurposeConfig = GeneralPurposeConfig::new()
        .with_decode_allow_trailing_bits(true)
        .with_decode_padding_mode(DecodePaddingMode::Indifferent);
    const STANDARD: GeneralPurpose = GeneralPurpose::new(&alphabet::STANDARD, CONFIG);
    const URL_SAFE: GeneralPurpose = GeneralPurpose::new(&alphabet::URL_SAFE, CONFIG);
    STANDARD
        .decode(text)
        .or_else(|_| URL_SAFE.decode(text))
        .ok()
}

/// A Timestamp or Duration string.
struct TimeVisitor<'a> {
    out: &'a mut Vec<u8>,
    duration: bool,
}

impl Visitor<'_> for TimeVisitor<'_> {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a timestamp or duration string")
    }

    fn visit_str<E: serde::de::Error>(self, text: &str) -> Result<(), E> {
        let (seconds, nanos) = if self.duration {
            let value: prost_types::Duration = text.parse().map_err(E::custom)?;
            wkt::check_duration(value.seconds, value.nanos).map_err(E::custom)?;
            (value.seconds, value.nanos)
        } else {
            if !is_strict_rfc3339(text.as_bytes()) {
                return give_up();
            }
            let value: prost_types::Timestamp = text.parse().map_err(E::custom)?;
            wkt::check_timestamp(value.seconds, value.nanos).map_err(E::custom)?;
            (value.seconds, value.nanos)
        };
        for (number, value) in [(1, seconds), (2, i64::from(nanos))] {
            if value != 0 {
                Encoded::Varint(value as u64).write(self.out, number, Scalar::Int64);
            }
        }
        Ok(())
    }
}

/// `YYYY-MM-DDTHH:MM:SS[.fraction](Z|+HH:MM|-HH:MM)`, upper case only: the parser of
/// prost-types accepts more than the JSON mapping allows.
fn is_strict_rfc3339(text: &[u8]) -> bool {
    let matches = |text: &[u8], pattern: &[u8]| {
        text.len() == pattern.len()
            && text
                .iter()
                .zip(pattern)
                .all(|(byte, expected)| match expected {
                    b'0' => byte.is_ascii_digit(),
                    _ => byte == expected,
                })
    };
    let Some((date_time, mut rest)) = text.split_at_checked(19) else {
        return false;
    };
    if let [b'.', fraction @ ..] = rest {
        let digits = fraction.iter().take_while(|b| b.is_ascii_digit()).count();
        if digits == 0 {
            return false;
        }
        rest = &fraction[digits..];
    }
    matches(date_time, b"0000-00-00T00:00:00")
        && (rest == b"Z" || matches(rest, b"+00:00") || matches(rest, b"-00:00"))
}

/// Any JSON value, as a `google.protobuf.Value`.
struct JsonVisitor {
    level: u32,
}

impl<'de> DeserializeSeed<'de> for JsonVisitor {
    type Value = prost_types::Value;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        if self.level > MAX_JSON_DEPTH {
            return give_up();
        }
        deserializer.deserialize_any(self)
    }
}

fn json(kind: Json) -> prost_types::Value {
    prost_types::Value { kind: Some(kind) }
}

impl<'de> Visitor<'de> for JsonVisitor {
    type Value = prost_types::Value;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a value")
    }

    fn visit_bool<E>(self, value: bool) -> Result<Self::Value, E> {
        Ok(json(Json::BoolValue(value)))
    }

    fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E> {
        Ok(json(Json::NumberValue(value as f64)))
    }

    fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E> {
        Ok(json(Json::NumberValue(value as f64)))
    }

    fn visit_f64<E>(self, value: f64) -> Result<Self::Value, E> {
        Ok(json(Json::NumberValue(value)))
    }

    fn visit_str<E>(self, value: &str) -> Result<Self::Value, E> {
        Ok(json(Json::StringValue(value.to_owned())))
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(json(Json::NullValue(0)))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let level = self.level + 1;
        let mut values = Vec::new();
        while let Some(value) = seq.next_element_seed(JsonVisitor { level })? {
            values.push(value);
        }
        Ok(json(Json::ListValue(prost_types::ListValue { values })))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let level = self.level + 1;
        let mut fields = std::collections::BTreeMap::new();
        while let Some(key) = map.next_key::<String>()? {
            fields.insert(key, map.next_value_seed(JsonVisitor { level })?);
        }
        Ok(json(Json::StructValue(prost_types::Struct { fields })))
    }
}
