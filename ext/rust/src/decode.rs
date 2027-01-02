use ext_php_rs::boxed::ZBox;
use ext_php_rs::convert::IntoZval;
use ext_php_rs::ffi::{
    GC_IMMUTABLE, IS_ARRAY, IS_DOUBLE, IS_FALSE, IS_LONG, IS_REFERENCE, IS_STRING, IS_TRUE,
    IS_TYPE_REFCOUNTED, ext_php_rs_set_known_valid_utf8, zval_ptr_dtor,
};
use ext_php_rs::flags::ZvalTypeFlags;
use ext_php_rs::prelude::*;
use ext_php_rs::types::{ArrayKey, ZendHashTable, ZendObject, ZendStr, Zval};
use ext_php_rs::zend::ExecutorGlobals;
use omnibuf_core::wire::{
    MAX_FIELD_NUMBER, MAX_NESTING_DEPTH, WIRE_ARRAY, WIRE_BOOL_FALSE, WIRE_BOOL_TRUE, WIRE_BYTES,
    WIRE_EXTENDED, WIRE_FIXED32, WIRE_FIXED64, WIRE_FLOAT32, WIRE_FLOAT64, WIRE_MAP, WIRE_SFIXED32,
    WIRE_SFIXED64, WIRE_STRING, WIRE_SUB_MSG, WIRE_UINT, decode_varint, decode_zigzag,
    fast_skip_value, parse_array_header, parse_map_header, read_len_slice, read_str_slice,
    read_tag_at,
};

use crate::decode_exception;
use crate::schema::{
    DecodeField, DecodeSchemaInfo, ElemKind, FieldKind, ScalarKind, SchemaDef, get_decode_info,
    with_schemas,
};

#[cold]
#[inline(never)]
fn set_field_zval_slow(obj: &mut ZendObject, f: &DecodeField, mut value: Zval) -> PhpResult<()> {
    if let Some(name_ptr) = f.prop_name_ptr {
        // SAFETY: `obj.handlers` is a valid Zend object handlers table and `name_ptr` is the
        // interned `zend_string*` owned by `schema.ce`. `write_property` enforces PHP 8 typed-property,
        // readonly, hook, and reference safety.
        let write_fn = unsafe { obj.handlers.as_ref().and_then(|h| h.write_property) }
            .ok_or_else(|| decode_exception("omnibuf: object missing write_property handler"))?;
        unsafe {
            write_fn(obj, name_ptr, &raw mut value, std::ptr::null_mut());
        }
        if ExecutorGlobals::has_exception() {
            return Err(PhpException::from_message(String::new()));
        }
        return Ok(());
    }
    let prop = f.fallback_prop.as_deref().unwrap_or("");
    let res = obj.set_property(prop, value);
    if ExecutorGlobals::has_exception() {
        return Err(PhpException::from_message(String::new()));
    }
    res.map_err(|_| decode_exception("omnibuf: failed to set property"))
}

#[inline(always)]
unsafe fn release_slot_if_refcounted(slot: *mut Zval) {
    // SAFETY: `slot` points to a valid Zval in `obj`'s properties_table.
    if (unsafe { (*slot).u1.v.type_flags } & (IS_TYPE_REFCOUNTED as u8)) != 0 {
        unsafe { zval_ptr_dtor(slot) };
    }
}

#[inline(always)]
fn set_field_long(obj: &mut ZendObject, f: &DecodeField, v: i64) -> PhpResult<()> {
    if let Some(offset) = f.direct_offset {
        let slot = unsafe { (obj as *mut ZendObject as *mut u8).add(offset) as *mut Zval };
        if unsafe { (*slot).u1.v.type_ } != IS_REFERENCE as u8 {
            unsafe {
                release_slot_if_refcounted(slot);
                (*slot).value.lval = v;
                (*slot).u1.type_info = IS_LONG;
            }
            return Ok(());
        }
    }
    let mut zv = Zval::new();
    zv.set_long(v);
    set_field_zval_slow(obj, f, zv)
}

#[inline(always)]
fn set_field_double(obj: &mut ZendObject, f: &DecodeField, v: f64) -> PhpResult<()> {
    if let Some(offset) = f.direct_offset {
        let slot = unsafe { (obj as *mut ZendObject as *mut u8).add(offset) as *mut Zval };
        if unsafe { (*slot).u1.v.type_ } != IS_REFERENCE as u8 {
            unsafe {
                release_slot_if_refcounted(slot);
                (*slot).value.dval = v;
                (*slot).u1.type_info = IS_DOUBLE;
            }
            return Ok(());
        }
    }
    let mut zv = Zval::new();
    zv.set_double(v);
    set_field_zval_slow(obj, f, zv)
}

#[inline(always)]
fn set_field_bool(obj: &mut ZendObject, f: &DecodeField, v: bool) -> PhpResult<()> {
    if let Some(offset) = f.direct_offset {
        let slot = unsafe { (obj as *mut ZendObject as *mut u8).add(offset) as *mut Zval };
        if unsafe { (*slot).u1.v.type_ } != IS_REFERENCE as u8 {
            unsafe {
                release_slot_if_refcounted(slot);
                (*slot).u1.type_info = if v { IS_TRUE } else { IS_FALSE };
            }
            return Ok(());
        }
    }
    let mut zv = Zval::new();
    zv.set_bool(v);
    set_field_zval_slow(obj, f, zv)
}

#[inline(always)]
fn set_field_zend_str(obj: &mut ZendObject, f: &DecodeField, zstr: ZBox<ZendStr>) -> PhpResult<()> {
    if let Some(offset) = f.direct_offset {
        let slot = unsafe { (obj as *mut ZendObject as *mut u8).add(offset) as *mut Zval };
        if unsafe { (*slot).u1.v.type_ } != IS_REFERENCE as u8 {
            let raw = zstr.into_raw();
            let is_immutable = (unsafe { (*raw).gc.u.type_info } & GC_IMMUTABLE) != 0;
            unsafe {
                release_slot_if_refcounted(slot);
                (*slot).value.str_ = raw;
                (*slot).u1.type_info = if is_immutable {
                    IS_STRING
                } else {
                    ZvalTypeFlags::StringEx.bits()
                };
            }
            return Ok(());
        }
    }
    let mut zv = Zval::new();
    zv.set_zend_string(zstr);
    set_field_zval_slow(obj, f, zv)
}

#[inline(always)]
fn set_field_hashtable(
    obj: &mut ZendObject,
    f: &DecodeField,
    ht: ZBox<ZendHashTable>,
) -> PhpResult<()> {
    if let Some(offset) = f.direct_offset {
        let slot = unsafe { (obj as *mut ZendObject as *mut u8).add(offset) as *mut Zval };
        if unsafe { (*slot).u1.v.type_ } != IS_REFERENCE as u8 {
            let raw = ht.into_raw();
            let is_immutable = (unsafe { (*raw).gc.u.type_info } & GC_IMMUTABLE) != 0;
            unsafe {
                release_slot_if_refcounted(slot);
                (*slot).value.arr = raw;
                (*slot).u1.type_info = if is_immutable {
                    IS_ARRAY
                } else {
                    ZvalTypeFlags::ArrayEx.bits()
                };
            }
            return Ok(());
        }
    }
    let zv = ht
        .into_zval(false)
        .map_err(|_| decode_exception("omnibuf: failed to build array zval"))?;
    set_field_zval_slow(obj, f, zv)
}

#[inline(always)]
fn set_field_object(
    obj: &mut ZendObject,
    f: &DecodeField,
    sub_obj: ZBox<ZendObject>,
) -> PhpResult<()> {
    if let Some(offset) = f.direct_offset {
        let slot = unsafe { (obj as *mut ZendObject as *mut u8).add(offset) as *mut Zval };
        if unsafe { (*slot).u1.v.type_ } != IS_REFERENCE as u8 {
            let raw = sub_obj.into_raw();
            unsafe {
                release_slot_if_refcounted(slot);
                (*slot).value.obj = raw;
                (*slot).u1.type_info = ZvalTypeFlags::ObjectEx.bits();
            }
            return Ok(());
        }
    }
    let zv = sub_obj
        .into_zval(false)
        .map_err(|_| decode_exception("omnibuf: failed to build submsg zval"))?;
    set_field_zval_slow(obj, f, zv)
}

#[inline]
fn read_field_zval_for_merge<'a>(
    obj: &'a ZendObject,
    f: &DecodeField,
) -> PhpResult<Option<&'a Zval>> {
    if let Some(offset) = f.prop_offset {
        // SAFETY: `obj` was verified against `schema.ce`, and `offset` is a non-static slot.
        let zval =
            unsafe { &*((obj as *const ZendObject as *const u8).add(offset) as *const Zval) };
        if zval.get_type() == ext_php_rs::flags::DataType::Undef {
            return Ok(None);
        }
        return Ok(Some(zval.dereference()));
    }
    let prop = f.fallback_prop.as_deref().unwrap_or("");
    let val = obj.get_property::<&Zval>(prop).ok().map(Zval::dereference);
    if ExecutorGlobals::has_exception() {
        return Err(PhpException::from_message(String::new()));
    }
    Ok(val)
}

struct DecodeLimits {
    max_depth: usize,
    max_elements: usize,
    elements_used: usize,
}

impl DecodeLimits {
    fn consume(&mut self, count: usize) -> PhpResult<()> {
        self.elements_used = self
            .elements_used
            .checked_add(count)
            .ok_or_else(|| decode_exception("omnibuf: element budget exceeded"))?;
        if self.elements_used > self.max_elements {
            return Err(decode_exception("omnibuf: element budget exceeded"));
        }
        Ok(())
    }
}

fn read_varint_at(raw: &[u8], pos: &mut usize) -> PhpResult<u64> {
    let (v, n) = decode_varint(&raw[*pos..])
        .ok_or_else(|| decode_exception("omnibuf: truncated or invalid varint"))?;
    *pos += n;
    Ok(v)
}

#[inline]
fn read_len_usize(raw: &[u8], pos: &mut usize) -> PhpResult<usize> {
    let v = read_varint_at(raw, pos)?;
    usize::try_from(v).map_err(|_| decode_exception("omnibuf: length overflow"))
}

fn read_bytes_slice<'a>(raw: &'a [u8], pos: &mut usize, len: usize) -> PhpResult<&'a [u8]> {
    let end = pos
        .checked_add(len)
        .ok_or_else(|| decode_exception("omnibuf: length overflow"))?;
    if end > raw.len() {
        return Err(decode_exception("omnibuf: unexpected end of buffer"));
    }
    let slice = &raw[*pos..end];
    *pos = end;
    Ok(slice)
}

#[inline]
fn collection_fixed_width(wt: u8) -> usize {
    match wt {
        WIRE_BOOL_FALSE => 1,
        WIRE_FIXED32 | WIRE_SFIXED32 | WIRE_FLOAT32 => 4,
        WIRE_FIXED64 | WIRE_SFIXED64 | WIRE_FLOAT64 => 8,
        _ => 0,
    }
}

fn validate_schema_meta_with_limits(
    data: &[u8],
    depth: usize,
    limits: &mut DecodeLimits,
) -> PhpResult<()> {
    if depth > limits.max_depth {
        return Err(decode_exception("omnibuf: nesting depth limit exceeded"));
    }
    let mut pos = 0usize;
    while pos < data.len() {
        let Some((fnum, wt, next)) = read_tag_at(data, pos) else {
            return Err(decode_exception("omnibuf: malformed Field #0 tag"));
        };
        pos = next;
        match fnum {
            0 => {
                return Err(decode_exception(
                    "omnibuf: invalid nested Field #0 inside SchemaMeta",
                ));
            }
            1 => {
                if wt != WIRE_STRING {
                    return Err(decode_exception(
                        "omnibuf: SchemaMeta field #1 must be WireString",
                    ));
                }
                let (_, end) = read_str_slice(data, pos)
                    .map_err(|_| decode_exception("omnibuf: malformed SchemaMeta type_name"))?;
                pos = end;
            }
            2 => {
                if wt != WIRE_MAP {
                    return Err(decode_exception(
                        "omnibuf: SchemaMeta field #2 must be WireMap",
                    ));
                }
                if depth + 1 > limits.max_depth {
                    return Err(decode_exception("omnibuf: nesting depth limit exceeded"));
                }
                let (body, end) = read_len_slice(data, pos, 3)
                    .map_err(|_| decode_exception("omnibuf: malformed SchemaMeta fields map"))?;
                pos = end;
                let (key_wt, val_wt, count, mut p) = parse_map_header(body)
                    .ok_or_else(|| decode_exception("omnibuf: invalid SchemaMeta fields header"))?;
                if key_wt != WIRE_UINT || val_wt != WIRE_STRING {
                    return Err(decode_exception(
                        "omnibuf: invalid SchemaMeta fields key/val types",
                    ));
                }
                limits.consume(count)?;
                for _ in 0..count {
                    let (k64, kn) = decode_varint(&body[p..])
                        .ok_or_else(|| decode_exception("omnibuf: truncated SchemaMeta key"))?;
                    if k64 == 0 || k64 > MAX_FIELD_NUMBER {
                        return Err(decode_exception(
                            "omnibuf: SchemaMeta field number out of range",
                        ));
                    }
                    p += kn;
                    let (_, next_p) = read_str_slice(body, p)
                        .map_err(|_| decode_exception("omnibuf: invalid SchemaMeta field name"))?;
                    p = next_p;
                }
                if p != body.len() {
                    return Err(decode_exception(
                        "omnibuf: trailing bytes in SchemaMeta fields",
                    ));
                }
            }
            3 => {
                if wt != WIRE_MAP {
                    return Err(decode_exception(
                        "omnibuf: SchemaMeta field #3 must be WireMap",
                    ));
                }
                if depth + 1 > limits.max_depth {
                    return Err(decode_exception("omnibuf: nesting depth limit exceeded"));
                }
                let (body, end) = read_len_slice(data, pos, 3)
                    .map_err(|_| decode_exception("omnibuf: malformed SchemaMeta children map"))?;
                pos = end;
                let (key_wt, val_wt, count, mut p) = parse_map_header(body).ok_or_else(|| {
                    decode_exception("omnibuf: invalid SchemaMeta children header")
                })?;
                if key_wt != WIRE_UINT || val_wt != WIRE_SUB_MSG {
                    return Err(decode_exception(
                        "omnibuf: invalid SchemaMeta children key/val types",
                    ));
                }
                limits.consume(count)?;
                for _ in 0..count {
                    let (k64, kn) = decode_varint(&body[p..]).ok_or_else(|| {
                        decode_exception("omnibuf: truncated SchemaMeta child key")
                    })?;
                    if k64 == 0 || k64 > MAX_FIELD_NUMBER {
                        return Err(decode_exception(
                            "omnibuf: SchemaMeta child field number out of range",
                        ));
                    }
                    p += kn;
                    let (child_bytes, next_p) = read_len_slice(body, p, 0).map_err(|_| {
                        decode_exception("omnibuf: truncated SchemaMeta child entry")
                    })?;
                    validate_schema_meta_with_limits(child_bytes, depth + 2, limits)?;
                    p = next_p;
                }
                if p != body.len() {
                    return Err(decode_exception(
                        "omnibuf: trailing bytes in SchemaMeta children",
                    ));
                }
            }
            _ => {
                pos = validate_value_with_limits(data, pos, wt, depth, limits)?;
            }
        }
    }
    Ok(())
}

fn validate_field0_with_limits(
    data: &[u8],
    pos: usize,
    depth: usize,
    limits: &mut DecodeLimits,
) -> PhpResult<usize> {
    let (body, next_pos) = read_len_slice(data, pos, 0)
        .map_err(|_| decode_exception("omnibuf: malformed Field #0"))?;
    validate_schema_meta_with_limits(body, depth + 1, limits)?;
    Ok(next_pos)
}

fn validate_message_with_limits(
    data: &[u8],
    depth: usize,
    limits: &mut DecodeLimits,
) -> PhpResult<()> {
    if depth > limits.max_depth {
        return Err(decode_exception("omnibuf: nesting depth limit exceeded"));
    }
    let mut pos = 0usize;
    while pos < data.len() {
        let Some((fnum, wt, next)) = read_tag_at(data, pos) else {
            return Err(decode_exception(
                "omnibuf: malformed tag in unknown message",
            ));
        };
        pos = next;
        if fnum == 0 {
            if wt != WIRE_SUB_MSG {
                return Err(decode_exception("omnibuf: Field #0 must be WireSubMsg"));
            }
            pos = validate_field0_with_limits(data, pos, depth, limits)?;
        } else {
            pos = validate_value_with_limits(data, pos, wt, depth, limits)?;
        }
    }
    Ok(())
}

fn validate_collection_entry_with_limits(
    body: &[u8],
    pos: usize,
    wt: u8,
    depth: usize,
    limits: &mut DecodeLimits,
) -> PhpResult<usize> {
    if wt == WIRE_BOOL_FALSE {
        let b = *body
            .get(pos)
            .ok_or_else(|| decode_exception("omnibuf: truncated bool in container"))?;
        if b > 1 {
            return Err(decode_exception("omnibuf: invalid bool byte in container"));
        }
        return Ok(pos + 1);
    }
    validate_value_with_limits(body, pos, wt, depth, limits)
}

fn validate_value_with_limits(
    data: &[u8],
    pos: usize,
    wt: u8,
    depth: usize,
    limits: &mut DecodeLimits,
) -> PhpResult<usize> {
    if depth > limits.max_depth {
        return Err(decode_exception("omnibuf: nesting depth limit exceeded"));
    }
    if pos > data.len() {
        return Err(decode_exception("omnibuf: offset out of bounds"));
    }
    match wt {
        WIRE_STRING => {
            let (_, end) = read_str_slice(data, pos)
                .map_err(|_| decode_exception("omnibuf: invalid UTF-8 string"))?;
            Ok(end)
        }
        WIRE_BYTES => {
            let (_, end) = read_len_slice(data, pos, 0)
                .map_err(|_| decode_exception("omnibuf: malformed unknown bytes"))?;
            Ok(end)
        }
        WIRE_SUB_MSG => {
            let (body, end) = read_len_slice(data, pos, 0)
                .map_err(|_| decode_exception("omnibuf: malformed unknown submessage"))?;
            validate_message_with_limits(body, depth + 1, limits)?;
            Ok(end)
        }
        WIRE_ARRAY => {
            if depth + 1 > limits.max_depth {
                return Err(decode_exception("omnibuf: nesting depth limit exceeded"));
            }
            let (body, end) = read_len_slice(data, pos, 2)
                .map_err(|_| decode_exception("omnibuf: malformed unknown array"))?;
            let (elem_wt, count, mut p) = parse_array_header(body)
                .ok_or_else(|| decode_exception("omnibuf: invalid unknown WireArray header"))?;
            limits.consume(count)?;
            match elem_wt {
                WIRE_BOOL_FALSE => {
                    if body[p..].iter().any(|&b| b > 1) {
                        return Err(decode_exception("omnibuf: invalid bool byte in array"));
                    }
                }
                WIRE_FIXED32 | WIRE_SFIXED32 | WIRE_FLOAT32 | WIRE_FIXED64 | WIRE_SFIXED64
                | WIRE_FLOAT64 => {}
                _ => {
                    for _ in 0..count {
                        p = validate_collection_entry_with_limits(
                            body,
                            p,
                            elem_wt,
                            depth + 1,
                            limits,
                        )?;
                    }
                    if p != body.len() {
                        return Err(decode_exception("omnibuf: trailing bytes in WireArray"));
                    }
                }
            }
            Ok(end)
        }
        WIRE_MAP => {
            if depth + 1 > limits.max_depth {
                return Err(decode_exception("omnibuf: nesting depth limit exceeded"));
            }
            let (body, end) = read_len_slice(data, pos, 3)
                .map_err(|_| decode_exception("omnibuf: malformed unknown map"))?;
            let (key_wt, val_wt, count, mut p) = parse_map_header(body)
                .ok_or_else(|| decode_exception("omnibuf: invalid unknown WireMap header"))?;
            limits.consume(count)?;
            for _ in 0..count {
                p = validate_collection_entry_with_limits(body, p, key_wt, depth + 1, limits)?;
                p = validate_collection_entry_with_limits(body, p, val_wt, depth + 1, limits)?;
            }
            if p != body.len() {
                return Err(decode_exception("omnibuf: trailing bytes in WireMap"));
            }
            Ok(end)
        }
        WIRE_EXTENDED => {
            let (_, end) = read_len_slice(data, pos, 1)
                .map_err(|_| decode_exception("omnibuf: malformed unknown extended value"))?;
            Ok(end)
        }
        _ => fast_skip_value(data, pos, wt)
            .ok_or_else(|| decode_exception("omnibuf: malformed unknown field")),
    }
}

fn read_scalar_zval(raw: &[u8], pos: &mut usize, kind: ScalarKind) -> PhpResult<Zval> {
    let zval = match kind {
        ScalarKind::Uint32 => {
            let v = (read_varint_at(raw, pos)? & 0xFFFF_FFFF) as i64;
            v.into_zval(false)
        }
        ScalarKind::Uint64 => {
            let v = read_varint_at(raw, pos)? as i64;
            v.into_zval(false)
        }
        ScalarKind::Sint32 => {
            let v = i64::from(decode_zigzag(read_varint_at(raw, pos)?) as i32);
            v.into_zval(false)
        }
        ScalarKind::Sint64 => {
            let v = decode_zigzag(read_varint_at(raw, pos)?);
            v.into_zval(false)
        }
        ScalarKind::Bool => {
            let b = read_bytes_slice(raw, pos, 1)?[0];
            if b > 1 {
                return Err(decode_exception("omnibuf: invalid bool byte"));
            }
            (b != 0).into_zval(false)
        }
        ScalarKind::Fixed32 => {
            let b = read_bytes_slice(raw, pos, 4)?;
            let v = i64::from(u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
            v.into_zval(false)
        }
        ScalarKind::Fixed64 => {
            let b = read_bytes_slice(raw, pos, 8)?;
            let v = u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]) as i64;
            v.into_zval(false)
        }
        ScalarKind::Sfixed32 => {
            let b = read_bytes_slice(raw, pos, 4)?;
            let v = i64::from(i32::from_le_bytes([b[0], b[1], b[2], b[3]]));
            v.into_zval(false)
        }
        ScalarKind::Sfixed64 => {
            let b = read_bytes_slice(raw, pos, 8)?;
            let v = i64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]);
            v.into_zval(false)
        }
        ScalarKind::Float32 => {
            let b = read_bytes_slice(raw, pos, 4)?;
            let v = f64::from(f32::from_le_bytes([b[0], b[1], b[2], b[3]]));
            v.into_zval(false)
        }
        ScalarKind::Float64 => {
            let b = read_bytes_slice(raw, pos, 8)?;
            let v = f64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]);
            v.into_zval(false)
        }
        ScalarKind::String => {
            let len = read_len_usize(raw, pos)?;
            let bytes = read_bytes_slice(raw, pos, len)?;
            if std::str::from_utf8(bytes).is_err() {
                return Err(decode_exception("omnibuf: invalid UTF-8 string"));
            }
            let mut zs = ZendStr::new(bytes, false);
            unsafe { ext_php_rs_set_known_valid_utf8(zs.as_mut_ptr()) };
            let mut zv = Zval::new();
            zv.set_zend_string(zs);
            return Ok(zv);
        }
        ScalarKind::Bytes => {
            let len = read_len_usize(raw, pos)?;
            let bytes = read_bytes_slice(raw, pos, len)?;
            let zs = ZendStr::new(bytes, false);
            let mut zv = Zval::new();
            zv.set_zend_string(zs);
            return Ok(zv);
        }
    };
    zval.map_err(|_| decode_exception("omnibuf: failed to construct PHP scalar value"))
}

fn read_map_key<'a>(raw: &'a [u8], pos: &mut usize, kind: ScalarKind) -> PhpResult<ArrayKey<'a>> {
    match kind {
        ScalarKind::String => {
            let len = read_len_usize(raw, pos)?;
            let bytes = read_bytes_slice(raw, pos, len)?;
            let s = std::str::from_utf8(bytes)
                .map_err(|_| decode_exception("omnibuf: invalid UTF-8 map key"))?;
            Ok(ArrayKey::Str(s))
        }
        ScalarKind::Bool => {
            let b = read_bytes_slice(raw, pos, 1)?[0];
            if b > 1 {
                return Err(decode_exception("omnibuf: invalid bool map key"));
            }
            Ok(ArrayKey::Long(i64::from(b)))
        }
        ScalarKind::Uint32 => Ok(ArrayKey::Long(
            (read_varint_at(raw, pos)? & 0xFFFF_FFFF) as i64,
        )),
        ScalarKind::Uint64 => Ok(ArrayKey::Long(read_varint_at(raw, pos)? as i64)),
        ScalarKind::Sint32 => Ok(ArrayKey::Long(i64::from(
            decode_zigzag(read_varint_at(raw, pos)?) as i32,
        ))),
        ScalarKind::Sint64 => Ok(ArrayKey::Long(decode_zigzag(read_varint_at(raw, pos)?))),
        ScalarKind::Fixed32 => {
            let b = read_bytes_slice(raw, pos, 4)?;
            Ok(ArrayKey::Long(i64::from(u32::from_le_bytes([
                b[0], b[1], b[2], b[3],
            ]))))
        }
        ScalarKind::Fixed64 => {
            let b = read_bytes_slice(raw, pos, 8)?;
            Ok(ArrayKey::Long(
                u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]) as i64,
            ))
        }
        ScalarKind::Sfixed32 => {
            let b = read_bytes_slice(raw, pos, 4)?;
            Ok(ArrayKey::Long(i64::from(i32::from_le_bytes([
                b[0], b[1], b[2], b[3],
            ]))))
        }
        ScalarKind::Sfixed64 => {
            let b = read_bytes_slice(raw, pos, 8)?;
            Ok(ArrayKey::Long(i64::from_le_bytes([
                b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
            ])))
        }
        _ => Err(decode_exception("omnibuf: unsupported map key kind")),
    }
}

fn read_elem_zval(
    raw: &[u8],
    pos: &mut usize,
    elem: ElemKind,
    schemas: Option<&[SchemaDef]>,
    depth: usize,
    limits: &mut DecodeLimits,
) -> PhpResult<Zval> {
    match elem {
        ElemKind::Scalar(s) => read_scalar_zval(raw, pos, s),
        ElemKind::SubMsg(sub_id) => {
            let len = read_len_usize(raw, pos)?;
            let body = read_bytes_slice(raw, pos, len)?;
            let obj = if let Some(all) = schemas {
                let sub = all
                    .get(sub_id)
                    .ok_or_else(|| decode_exception("omnibuf: invalid schema id"))?;
                decode_new_object_with(body, &sub.decode_info, schemas, depth + 1, limits)?
            } else {
                decode_new_object(body, sub_id, depth + 1, limits)?
            };
            obj.into_zval(false)
                .map_err(|_| decode_exception("omnibuf: failed to convert submessage object"))
        }
    }
}

#[inline(always)]
fn decode_scalar_into_field(
    raw: &[u8],
    pos: &mut usize,
    scalar: ScalarKind,
    obj: &mut ZendObject,
    f: &DecodeField,
) -> PhpResult<()> {
    match scalar {
        ScalarKind::Uint32 => {
            let v = (read_varint_at(raw, pos)? & 0xFFFF_FFFF) as i64;
            set_field_long(obj, f, v)
        }
        ScalarKind::Uint64 => {
            let v = read_varint_at(raw, pos)? as i64;
            set_field_long(obj, f, v)
        }
        ScalarKind::Sint32 => {
            let v = i64::from(decode_zigzag(read_varint_at(raw, pos)?) as i32);
            set_field_long(obj, f, v)
        }
        ScalarKind::Sint64 => {
            let v = decode_zigzag(read_varint_at(raw, pos)?);
            set_field_long(obj, f, v)
        }
        ScalarKind::Bool => {
            let b = read_bytes_slice(raw, pos, 1)?[0];
            if b > 1 {
                return Err(decode_exception("omnibuf: invalid bool byte"));
            }
            set_field_bool(obj, f, b != 0)
        }
        ScalarKind::Fixed32 => {
            let b = read_bytes_slice(raw, pos, 4)?;
            let v = i64::from(u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
            set_field_long(obj, f, v)
        }
        ScalarKind::Fixed64 => {
            let b = read_bytes_slice(raw, pos, 8)?;
            let v = u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]) as i64;
            set_field_long(obj, f, v)
        }
        ScalarKind::Sfixed32 => {
            let b = read_bytes_slice(raw, pos, 4)?;
            let v = i64::from(i32::from_le_bytes([b[0], b[1], b[2], b[3]]));
            set_field_long(obj, f, v)
        }
        ScalarKind::Sfixed64 => {
            let b = read_bytes_slice(raw, pos, 8)?;
            let v = i64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]);
            set_field_long(obj, f, v)
        }
        ScalarKind::Float32 => {
            let b = read_bytes_slice(raw, pos, 4)?;
            let v = f64::from(f32::from_le_bytes([b[0], b[1], b[2], b[3]]));
            set_field_double(obj, f, v)
        }
        ScalarKind::Float64 => {
            let b = read_bytes_slice(raw, pos, 8)?;
            let v = f64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]);
            set_field_double(obj, f, v)
        }
        ScalarKind::String => {
            let len = read_len_usize(raw, pos)?;
            let bytes = read_bytes_slice(raw, pos, len)?;
            if std::str::from_utf8(bytes).is_err() {
                return Err(decode_exception("omnibuf: invalid UTF-8 string"));
            }
            let mut zs = ZendStr::new(bytes, false);
            unsafe { ext_php_rs_set_known_valid_utf8(zs.as_mut_ptr()) };
            set_field_zend_str(obj, f, zs)
        }
        ScalarKind::Bytes => {
            let len = read_len_usize(raw, pos)?;
            let bytes = read_bytes_slice(raw, pos, len)?;
            let zs = ZendStr::new(bytes, false);
            set_field_zend_str(obj, f, zs)
        }
    }
}

fn decode_into_object(
    raw: &[u8],
    schema: &DecodeSchemaInfo,
    schemas: Option<&[SchemaDef]>,
    obj: &mut ZendObject,
    depth: usize,
    limits: &mut DecodeLimits,
) -> PhpResult<()> {
    if depth > limits.max_depth {
        return Err(decode_exception("omnibuf: nesting depth limit exceeded"));
    }
    if !std::ptr::eq(obj.ce as *const _, schema.ce as *const _) {
        return Err(decode_exception("omnibuf: target object class mismatch"));
    }

    let mut pos = 0usize;
    while pos < raw.len() {
        let Some((field_num, wt, next)) = read_tag_at(raw, pos) else {
            return Err(decode_exception("omnibuf: truncated or invalid tag"));
        };
        pos = next;

        if field_num == 0 {
            if wt != WIRE_SUB_MSG {
                return Err(decode_exception("omnibuf: Field #0 must be WireSubMsg"));
            }
            pos = validate_field0_with_limits(raw, pos, depth, limits)?;
            continue;
        }

        let Some(f) = schema.field(field_num) else {
            pos = validate_value_with_limits(raw, pos, wt, depth, limits)?;
            continue;
        };

        if let FieldKind::Scalar(ScalarKind::Bool) = f.kind {
            if wt == WIRE_BOOL_FALSE || wt == WIRE_BOOL_TRUE {
                set_field_bool(obj, f, wt == WIRE_BOOL_TRUE)?;
            } else {
                pos = validate_value_with_limits(raw, pos, wt, depth, limits)?;
            }
            continue;
        }

        if wt != f.kind.wire_type() {
            pos = validate_value_with_limits(raw, pos, wt, depth, limits)?;
            continue;
        }

        match f.kind {
            FieldKind::Scalar(scalar) => {
                decode_scalar_into_field(raw, &mut pos, scalar, obj, f)?;
            }
            FieldKind::SubMsg(sub_id) => {
                let len = read_len_usize(raw, &mut pos)?;
                let body = read_bytes_slice(raw, &mut pos, len)?;
                let owned_sub;
                let sub_schema: &DecodeSchemaInfo = if let Some(all) = schemas {
                    &all.get(sub_id)
                        .ok_or_else(|| decode_exception("omnibuf: invalid schema id"))?
                        .decode_info
                } else {
                    owned_sub = get_decode_info(sub_id)
                        .ok_or_else(|| decode_exception("omnibuf: invalid schema id"))?;
                    &owned_sub
                };
                let mut merged = false;
                if let Some(existing_zval) = read_field_zval_for_merge(obj, f)?
                    && existing_zval.is_object()
                {
                    let mut cloned = existing_zval.shallow_clone();
                    if let Some(existing_obj) = cloned.object_mut()
                        && std::ptr::eq(existing_obj.ce as *const _, sub_schema.ce as *const _)
                    {
                        decode_into_object(body, sub_schema, schemas, existing_obj, depth + 1, limits)?;
                        merged = true;
                    }
                }
                if !merged {
                    let sub_obj =
                        decode_new_object_with(body, sub_schema, schemas, depth + 1, limits)?;
                    set_field_object(obj, f, sub_obj)?;
                }
            }
            FieldKind::Array(elem_kind) => {
                if depth + 1 > limits.max_depth {
                    return Err(decode_exception("omnibuf: nesting depth limit exceeded"));
                }
                let len = read_len_usize(raw, &mut pos)?;
                let body = read_bytes_slice(raw, &mut pos, len)?;
                if body.len() < 2 {
                    return Err(decode_exception("omnibuf: truncated WireArray header"));
                }
                let actual_et = body[0];
                if actual_et != elem_kind.wire_type() {
                    return Err(decode_exception("omnibuf: WireArray element type mismatch"));
                }
                let mut bpos = 1usize;
                let count = read_len_usize(body, &mut bpos)?;
                let remaining = body.len() - bpos;
                if count == 0 {
                    if remaining != 0 {
                        return Err(decode_exception(
                            "omnibuf: WireArray with count=0 has trailing bytes",
                        ));
                    }
                } else {
                    let fw = collection_fixed_width(actual_et);
                    if fw > 0 {
                        if !remaining.is_multiple_of(fw) || count != remaining / fw {
                            return Err(decode_exception(
                                "omnibuf: WireArray fixed-width count mismatches remaining bytes",
                            ));
                        }
                    } else if count > remaining {
                        return Err(decode_exception(
                            "omnibuf: WireArray count exceeds remaining bytes",
                        ));
                    }
                }
                limits.consume(count)?;

                let mut ht = if let Some(existing) = read_field_zval_for_merge(obj, f)?
                    && let Some(existing_ht) = existing.array()
                    && !existing_ht.is_empty()
                {
                    existing_ht.to_owned()
                } else {
                    ZendHashTable::with_capacity(count.min(65536) as u32)
                };

                match elem_kind {
                    ElemKind::SubMsg(sub_id) => {
                        let owned_sub;
                        let sub_schema: &DecodeSchemaInfo = if let Some(all) = schemas {
                            &all.get(sub_id)
                                .ok_or_else(|| decode_exception("omnibuf: invalid schema id"))?
                                .decode_info
                        } else {
                            owned_sub = get_decode_info(sub_id)
                                .ok_or_else(|| decode_exception("omnibuf: invalid schema id"))?;
                            &owned_sub
                        };
                        for _ in 0..count {
                            let slen = read_len_usize(body, &mut bpos)?;
                            let sbody = read_bytes_slice(body, &mut bpos, slen)?;
                            let item_obj = decode_new_object_with(
                                sbody,
                                sub_schema,
                                schemas,
                                depth + 1,
                                limits,
                            )?;
                            let item = item_obj.into_zval(false).map_err(|_| {
                                decode_exception("omnibuf: failed to convert submessage object")
                            })?;
                            ht.push(item).map_err(|_| {
                                decode_exception("omnibuf: failed to append array item")
                            })?;
                        }
                    }
                    ElemKind::Scalar(scalar) => {
                        for _ in 0..count {
                            let item = read_scalar_zval(body, &mut bpos, scalar)?;
                            ht.push(item).map_err(|_| {
                                decode_exception("omnibuf: failed to append array item")
                            })?;
                        }
                    }
                }
                if bpos != body.len() {
                    return Err(decode_exception("omnibuf: trailing bytes in WireArray"));
                }
                set_field_hashtable(obj, f, ht)?;
            }
            FieldKind::Map { key, val: val_kind } => {
                if depth + 1 > limits.max_depth {
                    return Err(decode_exception("omnibuf: nesting depth limit exceeded"));
                }
                let len = read_len_usize(raw, &mut pos)?;
                let body = read_bytes_slice(raw, &mut pos, len)?;
                if body.len() < 3 {
                    return Err(decode_exception("omnibuf: truncated WireMap header"));
                }
                if body[0] != key.wire_type() || body[1] != val_kind.wire_type() {
                    return Err(decode_exception("omnibuf: WireMap type mismatch"));
                }
                let mut bpos = 2usize;
                let count = read_len_usize(body, &mut bpos)?;
                let remaining = body.len() - bpos;
                if count == 0 {
                    if remaining != 0 {
                        return Err(decode_exception(
                            "omnibuf: WireMap with count=0 has trailing bytes",
                        ));
                    }
                } else if count > remaining / 2 {
                    return Err(decode_exception(
                        "omnibuf: WireMap count exceeds remaining bytes",
                    ));
                }
                limits.consume(count)?;

                let mut ht = if let Some(existing) = read_field_zval_for_merge(obj, f)?
                    && let Some(existing_ht) = existing.array()
                    && !existing_ht.is_empty()
                {
                    existing_ht.to_owned()
                } else {
                    ZendHashTable::with_capacity(count.min(65536) as u32)
                };

                for _ in 0..count {
                    let k = read_map_key(body, &mut bpos, key)?;
                    let v = read_elem_zval(body, &mut bpos, val_kind, schemas, depth + 1, limits)?;
                    ht.insert(k, v)
                        .map_err(|_| decode_exception("omnibuf: failed to insert map entry"))?;
                }
                if bpos != body.len() {
                    return Err(decode_exception("omnibuf: trailing bytes in WireMap"));
                }
                set_field_hashtable(obj, f, ht)?;
            }
        }
    }

    Ok(())
}

fn decode_new_object_with(
    raw: &[u8],
    schema: &DecodeSchemaInfo,
    schemas: Option<&[SchemaDef]>,
    depth: usize,
    limits: &mut DecodeLimits,
) -> PhpResult<ZBox<ZendObject>> {
    if depth > limits.max_depth {
        return Err(decode_exception("omnibuf: nesting depth limit exceeded"));
    }
    let mut obj = ZendObject::new(schema.ce);
    decode_into_object(raw, schema, schemas, &mut obj, depth, limits)?;
    Ok(obj)
}

fn decode_new_object(
    raw: &[u8],
    schema_id: usize,
    depth: usize,
    limits: &mut DecodeLimits,
) -> PhpResult<ZBox<ZendObject>> {
    if depth > limits.max_depth {
        return Err(decode_exception("omnibuf: nesting depth limit exceeded"));
    }
    let schema =
        get_decode_info(schema_id).ok_or_else(|| decode_exception("omnibuf: invalid schema id"))?;
    decode_new_object_with(raw, &schema, None, depth, limits)
}

pub fn decode_with_schema(
    schema_id: i64,
    raw: &[u8],
    max_depth: i64,
    max_elements: i64,
) -> PhpResult<ZBox<ZendObject>> {
    if schema_id < 0 || max_depth < 0 || max_elements < 0 {
        return Err(decode_exception("omnibuf: invalid decode arguments"));
    }
    let schema_id =
        usize::try_from(schema_id).map_err(|_| decode_exception("omnibuf: invalid schema id"))?;
    let max_depth = usize::try_from(max_depth)
        .unwrap_or(MAX_NESTING_DEPTH)
        .min(MAX_NESTING_DEPTH);
    let max_elements = usize::try_from(max_elements).unwrap_or(usize::MAX);
    let mut limits = DecodeLimits {
        max_depth,
        max_elements,
        elements_used: 0,
    };

    let fast_res = with_schemas(|reg| {
        let Some(s) = reg.schemas.get(schema_id) else {
            return Some(Err(decode_exception("omnibuf: invalid schema id")));
        };
        if s.tree_all_direct_decode {
            Some(decode_new_object_with(
                raw,
                &s.decode_info,
                Some(&reg.schemas),
                0,
                &mut limits,
            ))
        } else {
            None
        }
    });
    if let Some(res) = fast_res {
        return res;
    }
    decode_new_object(raw, schema_id, 0, &mut limits)
}
