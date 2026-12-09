//! Bounded proto2 wire reader supporting wire types 0, 1, 2, 3/4 (groups), and 5.

use crate::error::{GehiError, Result};

/// Hard size limit for any single protobuf payload (32 MiB).
pub const MAX_PROTO_SIZE: usize = 32 * 1024 * 1024;
/// Maximum nested proto2 group depth.
pub const MAX_GROUP_DEPTH: usize = 16;
/// Maximum total fields decoded per message (prevents quadratic/OOM DoS).
pub const MAX_FIELD_COUNT: usize = 100_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value<'a> {
    Int(u64),
    Fixed64(u64),
    Bytes(&'a [u8]),
    Group(Vec<Field<'a>>),
    Fixed32(u32),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Field<'a> {
    pub number: u32,
    pub value: Value<'a>,
}

/// Decodes a base-128 protobuf varint starting at `*at`, advancing `*at`.
pub fn varint(data: &[u8], at: &mut usize) -> Result<u64> {
    let mut out: u64 = 0;
    let mut shift: u32 = 0;
    loop {
        if *at >= data.len() {
            return Err(GehiError::protocol("Truncated proto2 varint"));
        }
        let b = data[*at];
        *at += 1;
        if shift == 63 && b > 1 {
            return Err(GehiError::protocol("Proto2 varint overflow (> 64 bits)"));
        }
        out |= u64::from(b & 0x7f) << shift;
        if (b & 0x80) == 0 {
            return Ok(out);
        }
        shift += 7;
        if shift >= 64 {
            return Err(GehiError::protocol("Proto2 varint exceeds 10 bytes"));
        }
    }
}

/// Parses a bounded proto2 message (including proto2 groups wire 3..4).
pub fn parse(data: &[u8]) -> Result<Vec<Field<'_>>> {
    if data.len() > MAX_PROTO_SIZE {
        return Err(GehiError::budget_exceeded(format!(
            "Proto2 payload size {} exceeds {} byte limit",
            data.len(),
            MAX_PROTO_SIZE
        )));
    }
    let mut at = 0usize;
    let mut count = 0usize;
    read_fields(data, &mut at, None, 0, &mut count)
}

fn read_fields<'a>(
    data: &'a [u8],
    at: &mut usize,
    end_group: Option<u32>,
    depth: usize,
    count: &mut usize,
) -> Result<Vec<Field<'a>>> {
    if depth > MAX_GROUP_DEPTH {
        return Err(GehiError::protocol(format!(
            "Proto2 group nesting depth exceeds limit ({MAX_GROUP_DEPTH})"
        )));
    }
    let mut fields = Vec::new();
    while *at < data.len() {
        let tag = varint(data, at)?;
        let field_num = u32::try_from(tag >> 3)
            .map_err(|_| GehiError::protocol("Proto2 field number overflow"))?;
        if field_num == 0 || field_num > 0x1fff_ffff {
            return Err(GehiError::protocol(format!(
                "Invalid proto2 field number: {field_num}"
            )));
        }
        let wire_type = tag & 7;
        if wire_type == 4 {
            return if end_group == Some(field_num) {
                Ok(fields)
            } else {
                Err(GehiError::protocol(format!(
                    "Mismatched proto2 end-group tag for field {field_num} (expected {:?})",
                    end_group
                )))
            };
        }

        *count += 1;
        if *count > MAX_FIELD_COUNT {
            return Err(GehiError::budget_exceeded(format!(
                "Proto2 field count exceeds limit ({MAX_FIELD_COUNT})"
            )));
        }

        let value = match wire_type {
            0 => Value::Int(varint(data, at)?),
            1 => {
                let slice = take_slice(data, at, 8)?;
                Value::Fixed64(u64::from_le_bytes(slice.try_into().expect("8 bytes")))
            }
            2 => {
                let len = usize::try_from(varint(data, at)?)
                    .map_err(|_| GehiError::protocol("Proto2 length-delimited size overflow"))?;
                let slice = take_slice(data, at, len)?;
                Value::Bytes(slice)
            }
            3 => {
                let group = read_fields(data, at, Some(field_num), depth + 1, count)?;
                Value::Group(group)
            }
            5 => {
                let slice = take_slice(data, at, 4)?;
                Value::Fixed32(u32::from_le_bytes(slice.try_into().expect("4 bytes")))
            }
            _ => {
                return Err(GehiError::protocol(format!(
                    "Unsupported proto2 wire type {wire_type} on field {field_num}"
                )));
            }
        };

        fields.push(Field {
            number: field_num,
            value,
        });
    }

    if let Some(expected) = end_group {
        return Err(GehiError::protocol(format!(
            "Unterminated proto2 group for field {expected}"
        )));
    }
    Ok(fields)
}

fn take_slice<'a>(data: &'a [u8], at: &mut usize, len: usize) -> Result<&'a [u8]> {
    let next = at
        .checked_add(len)
        .filter(|&end| end <= data.len())
        .ok_or_else(|| GehiError::protocol("Truncated proto2 field payload"))?;
    let slice = &data[*at..next];
    *at = next;
    Ok(slice)
}

/// Returns the last `u32` (varint or fixed32) value for field `number`.
pub fn int(fields: &[Field<'_>], number: u32) -> Option<u32> {
    fields.iter().rev().find_map(|f| {
        if f.number != number {
            return None;
        }
        match f.value {
            Value::Int(v) => u32::try_from(v).ok(),
            Value::Fixed32(v) => Some(v),
            _ => None,
        }
    })
}

/// Returns the last `u64` (varint, fixed64, or fixed32) value for field `number`.
pub fn u64_val(fields: &[Field<'_>], number: u32) -> Option<u64> {
    fields.iter().rev().find_map(|f| {
        if f.number != number {
            return None;
        }
        match f.value {
            Value::Int(v) | Value::Fixed64(v) => Some(v),
            Value::Fixed32(v) => Some(u64::from(v)),
            _ => None,
        }
    })
}

/// Returns the last length-delimited byte slice for field `number`.
pub fn bytes<'a>(fields: &[Field<'a>], number: u32) -> Option<&'a [u8]> {
    fields.iter().rev().find_map(|f| match f.value {
        Value::Bytes(b) if f.number == number => Some(b),
        _ => None,
    })
}

/// Returns true if any field with `number` is present (regardless of wire type).
pub fn has_field(fields: &[Field<'_>], number: u32) -> bool {
    fields.iter().any(|f| f.number == number)
}

/// Iterates over all length-delimited byte slices for repeated field `number`.
pub fn repeated_bytes<'a, 'b>(
    fields: &'b [Field<'a>],
    number: u32,
) -> impl Iterator<Item = &'a [u8]> + 'b {
    fields.iter().filter_map(move |f| match f.value {
        Value::Bytes(b) if f.number == number => Some(b),
        _ => None,
    })
}
