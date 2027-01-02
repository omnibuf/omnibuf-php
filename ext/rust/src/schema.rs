use std::cell::{Cell, RefCell, UnsafeCell};
use std::collections::HashMap;
use std::ptr;
use std::rc::Rc;

use ext_php_rs::PHP_ZTS;
use ext_php_rs::ffi::{
    _ZEND_TYPE_NAME_BIT, IS_ARRAY, IS_DOUBLE, IS_LONG, IS_OBJECT, IS_STRING, MAY_BE_BOOL,
    ZEND_ACC_STATIC, zend_property_info, zend_string, zend_type,
};
use ext_php_rs::prelude::*;
use ext_php_rs::types::ZendHashTable;
use ext_php_rs::zend::ClassEntry;
use omnibuf_core::wire::{
    WIRE_ARRAY, WIRE_BOOL_FALSE, WIRE_BOOL_TRUE, WIRE_BYTES, WIRE_FIXED32, WIRE_FIXED64,
    WIRE_FLOAT32, WIRE_FLOAT64, WIRE_MAP, WIRE_SFIXED32, WIRE_SFIXED64, WIRE_SINT, WIRE_STRING,
    WIRE_SUB_MSG, WIRE_UINT, append_varint,
};

use crate::encode_exception;

pub const MAX_FIELD_NUMBER: u32 = 536_870_911;
pub const UNSUPPORTED_SCHEMA: usize = usize::MAX;
const ZEND_ACC_READONLY_BIT: u32 = 1 << 7;
const ZEND_TYPE_LIST_BIT: u32 = 1 << 22;

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScalarKind {
    Uint32 = 0,
    Uint64 = 1,
    Sint32 = 2,
    Sint64 = 3,
    Bool = 4,
    Fixed32 = 5,
    Fixed64 = 6,
    Sfixed32 = 7,
    Sfixed64 = 8,
    Float32 = 9,
    Float64 = 10,
    String = 11,
    Bytes = 12,
}

impl ScalarKind {
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "uint32" => Some(Self::Uint32),
            "uint64" => Some(Self::Uint64),
            "sint32" => Some(Self::Sint32),
            "sint64" => Some(Self::Sint64),
            "bool" => Some(Self::Bool),
            "fixed32" => Some(Self::Fixed32),
            "fixed64" => Some(Self::Fixed64),
            "sfixed32" => Some(Self::Sfixed32),
            "sfixed64" => Some(Self::Sfixed64),
            "float32" => Some(Self::Float32),
            "float64" => Some(Self::Float64),
            "string" => Some(Self::String),
            "bytes" => Some(Self::Bytes),
            _ => None,
        }
    }

    pub fn wire_type(self) -> u8 {
        match self {
            Self::Uint32 | Self::Uint64 => WIRE_UINT,
            Self::Sint32 | Self::Sint64 => WIRE_SINT,
            Self::Bool => WIRE_BOOL_FALSE,
            Self::Fixed32 => WIRE_FIXED32,
            Self::Fixed64 => WIRE_FIXED64,
            Self::Sfixed32 => WIRE_SFIXED32,
            Self::Sfixed64 => WIRE_SFIXED64,
            Self::Float32 => WIRE_FLOAT32,
            Self::Float64 => WIRE_FLOAT64,
            Self::String => WIRE_STRING,
            Self::Bytes => WIRE_BYTES,
        }
    }

    pub fn is_valid_map_key(self) -> bool {
        matches!(
            self,
            Self::Uint32
                | Self::Uint64
                | Self::Sint32
                | Self::Sint64
                | Self::Bool
                | Self::Fixed32
                | Self::Fixed64
                | Self::Sfixed32
                | Self::Sfixed64
                | Self::String
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ElemKind {
    Scalar(ScalarKind),
    SubMsg(usize),
}

impl ElemKind {
    pub fn wire_type(self) -> u8 {
        match self {
            Self::Scalar(s) => s.wire_type(),
            Self::SubMsg(_) => WIRE_SUB_MSG,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FieldKind {
    Scalar(ScalarKind),
    SubMsg(usize),
    Array(ElemKind),
    Map { key: ScalarKind, val: ElemKind },
}

impl FieldKind {
    pub fn wire_type(self) -> u8 {
        match self {
            Self::Scalar(s) => s.wire_type(),
            Self::SubMsg(_) => WIRE_SUB_MSG,
            Self::Array(_) => WIRE_ARRAY,
            Self::Map { .. } => WIRE_MAP,
        }
    }
}

/// Compact specialized opcodes for hot encode paths.
/// All rare/nullable/9-byte-tag/dynamic-property fields route through `Slow`.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EncodeOp {
    Uint32Omit = 0,
    Uint64Omit = 1,
    Sint32Omit = 2,
    BoolOmit = 3,
    Float32Omit = 4,
    Float64Omit = 5,
    StringOmit = 6,
    LeafSubMsg = 7,
    ArrayUint32 = 8,
    ArrayString = 9,
    ArrayLeafSubMsg = 10,
    Slow = 11,
}

impl EncodeOp {
    #[inline(always)]
    pub const fn from_u8(v: u8) -> Self {
        match v {
            0 => Self::Uint32Omit,
            1 => Self::Uint64Omit,
            2 => Self::Sint32Omit,
            3 => Self::BoolOmit,
            4 => Self::Float32Omit,
            5 => Self::Float64Omit,
            6 => Self::StringOmit,
            7 => Self::LeafSubMsg,
            8 => Self::ArrayUint32,
            9 => Self::ArrayString,
            10 => Self::ArrayLeafSubMsg,
            _ => Self::Slow,
        }
    }
}

/// Compact 16-byte encode descriptor kept separate from decode metadata so an
/// entire message's encode loop fits in a couple of L1 cache lines.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct EncodeField {
    pub prop_offset: u32,
    /// Right-aligned LE tag bytes for branchless 4-byte writes (`tag_len` in 1, 2, 4).
    pub tag_hi: u32,
    /// Submessage schema ID for `LeafSubMsg`/`ArrayLeafSubMsg`,
    /// or right-aligned `bool_true_tag_hi` for `BoolOmit`.
    pub aux: u32,
    pub field_idx: u16,
    pub op: u8,
    /// Exact tag length in bytes (`1`, `2`, or `4`; `9` routes via `EncodeOp::Slow`).
    pub tag_len: u8,
}

const _: () = assert!(std::mem::size_of::<EncodeField>() == 16);

#[derive(Clone, Debug)]
pub struct FieldDef {
    pub prop: String,
    pub prop_name_ptr: Option<*mut zend_string>,
    pub prop_offset: Option<usize>,
    pub kind: FieldKind,
    pub omit_empty: bool,
    pub nullable: bool,
    pub tag_bytes: [u8; 9],
    pub tag_len: u8,
    pub bool_true_tag_bytes: [u8; 9],
    pub bool_true_tag_len: u8,
}

#[derive(Clone, Debug)]
pub struct DecodeField {
    pub kind: FieldKind,
    pub prop_name_ptr: Option<*mut zend_string>,
    pub prop_offset: Option<usize>,
    pub direct_offset: Option<usize>,
    pub fallback_prop: Option<String>,
}

#[derive(Clone, Debug)]
pub struct DecodeSchemaInfo {
    pub ce: &'static ClassEntry,
    pub fields: Box<[DecodeField]>,
    pub fast_lookup: [u16; 64],
    pub overflow_lookup: HashMap<u32, usize>,
}

impl DecodeSchemaInfo {
    #[inline(always)]
    pub fn field(&self, field_num: u32) -> Option<&DecodeField> {
        let idx = if (field_num as usize) < 64 {
            let idx = self.fast_lookup[field_num as usize];
            if idx == u16::MAX {
                return None;
            }
            idx as usize
        } else {
            *self.overflow_lookup.get(&field_num)?
        };
        self.fields.get(idx)
    }
}

#[derive(Clone, Debug)]
pub struct SchemaDef {
    pub ce: &'static ClassEntry,
    pub fields: Vec<FieldDef>,
    pub encode_fields_rev: Vec<EncodeField>,
    pub encode_fns_rev: Vec<*const ()>,
    pub max_scalar_reserve: usize,
    pub is_leaf: bool,
    pub tree_all_direct_props: bool,
    pub tree_all_direct_decode: bool,
    pub decode_info: Rc<DecodeSchemaInfo>,
}

/// `!Drop` `Copy` 1-entry inline cache so the hot native `marshalOmnibuf()`
/// entry avoids `RefCell::borrow()` and (on non-ZTS PHP) dynamic TLS calls.
#[derive(Clone, Copy)]
pub struct FastCeCache {
    pub ce: usize,
    pub schema_ptr: *const SchemaDef,
    pub schemas_ptr: *const SchemaDef,
    pub schemas_len: usize,
}

impl FastCeCache {
    const EMPTY: Self = Self {
        ce: 0,
        schema_ptr: ptr::null(),
        schemas_ptr: ptr::null(),
        schemas_len: 0,
    };
}

struct NtsCacheSlot(UnsafeCell<FastCeCache>);

// SAFETY: Only accessed when `!PHP_ZTS` (non-thread-safe single-threaded PHP).
unsafe impl Sync for NtsCacheSlot {}

static NTS_FAST_CACHE: NtsCacheSlot = NtsCacheSlot(UnsafeCell::new(FastCeCache::EMPTY));

thread_local! {
    static ZTS_FAST_CACHE: Cell<FastCeCache> = const { Cell::new(FastCeCache::EMPTY) };
    static SCHEMAS: RefCell<SchemaRegistry> = const { RefCell::new(SchemaRegistry::new()) };
}

#[inline(always)]
pub fn get_fast_cache() -> FastCeCache {
    if !PHP_ZTS {
        // SAFETY: Non-ZTS PHP executes strictly on a single thread.
        unsafe { *NTS_FAST_CACHE.0.get() }
    } else {
        ZTS_FAST_CACHE.get()
    }
}

#[inline(always)]
pub fn set_fast_cache(cache: FastCeCache) {
    if !PHP_ZTS {
        // SAFETY: Non-ZTS PHP executes strictly on a single thread.
        unsafe { *NTS_FAST_CACHE.0.get() = cache };
    } else {
        ZTS_FAST_CACHE.set(cache);
    }
}

pub struct SchemaRegistry {
    pub schemas: Vec<SchemaDef>,
    by_ce: Vec<(usize, usize)>,
}

impl SchemaRegistry {
    const fn new() -> Self {
        Self {
            schemas: Vec::new(),
            by_ce: Vec::new(),
        }
    }

    #[inline(always)]
    pub fn lookup_by_ce(&self, ce_addr: usize) -> Option<usize> {
        let idx = self
            .by_ce
            .binary_search_by_key(&ce_addr, |&(k, _)| k)
            .ok()?;
        Some(self.by_ce[idx].1)
    }

    fn insert_ce(&mut self, ce_addr: usize, id: usize) {
        match self.by_ce.binary_search_by_key(&ce_addr, |&(k, _)| k) {
            Ok(idx) => self.by_ce[idx].1 = id,
            Err(idx) => self.by_ce.insert(idx, (ce_addr, id)),
        }
    }

    fn clear(&mut self) {
        self.schemas.clear();
        self.by_ce.clear();
    }
}

#[inline(always)]
pub fn with_schemas<R>(f: impl FnOnce(&SchemaRegistry) -> R) -> R {
    SCHEMAS.with(|cell| {
        let reg = cell.borrow();
        f(&reg)
    })
}

#[inline(always)]
pub fn get_decode_info(schema_id: usize) -> Option<Rc<DecodeSchemaInfo>> {
    SCHEMAS.with(|cell| {
        let reg = cell.borrow();
        reg.schemas
            .get(schema_id)
            .map(|s| Rc::clone(&s.decode_info))
    })
}

pub fn mark_ce_unsupported(ce_addr: usize) {
    set_fast_cache(FastCeCache::EMPTY);
    SCHEMAS.with(|cell| {
        if let Ok(mut reg) = cell.try_borrow_mut() {
            reg.insert_ce(ce_addr, UNSUPPORTED_SCHEMA);
        }
    });
}

pub fn clear_schemas() {
    set_fast_cache(FastCeCache::EMPTY);
    SCHEMAS.with(|cell| {
        if let Ok(mut reg) = cell.try_borrow_mut() {
            reg.clear();
        }
    });
}

fn precompute_tag(number: u32, wt: u8) -> ([u8; 9], u8) {
    let mut tmp = Vec::with_capacity(9);
    let tag = (u64::from(number) << 4) | u64::from(wt & 0x0F);
    append_varint(&mut tmp, tag);
    let mut arr = [0u8; 9];
    arr[..tmp.len()].copy_from_slice(&tmp);
    (arr, tmp.len() as u8)
}

fn pack_tag_hi(tag_bytes: &[u8; 9], tag_len: u8) -> u32 {
    match tag_len {
        1 => u32::from_le_bytes([0, 0, 0, tag_bytes[0]]),
        2 => u32::from_le_bytes([0, 0, tag_bytes[0], tag_bytes[1]]),
        4 => u32::from_le_bytes([tag_bytes[0], tag_bytes[1], tag_bytes[2], tag_bytes[3]]),
        _ => 0,
    }
}

fn parse_elem_kind(name: &str, sub_id: Option<usize>, schema_count: usize) -> PhpResult<ElemKind> {
    if name == "message" {
        let id = sub_id.ok_or_else(|| {
            encode_exception("omnibuf: message field/element requires valid subSchemaId")
        })?;
        if id >= schema_count {
            return Err(encode_exception("omnibuf: invalid subSchemaId"));
        }
        return Ok(ElemKind::SubMsg(id));
    }
    let scalar = ScalarKind::from_name(name)
        .ok_or_else(|| encode_exception(&format!("omnibuf: unsupported wire kind '{name}'")))?;
    Ok(ElemKind::Scalar(scalar))
}

/// Register a compiled PHP class schema with the Rust codec.
pub fn register_schema(class_name: String, fields_ht: &ZendHashTable) -> PhpResult<i64> {
    let ce = ClassEntry::try_find(&class_name)
        .ok_or_else(|| encode_exception(&format!("omnibuf: PHP class '{class_name}' not found")))?;

    if fields_ht.len() > usize::from(u16::MAX) {
        return Err(encode_exception(
            "omnibuf: schema exceeds maximum field count",
        ));
    }

    let (schema_count, leaf_flags, schema_ces) = SCHEMAS.with(|cell| {
        let reg = cell.borrow();
        let flags: Vec<bool> = reg.schemas.iter().map(|s| s.is_leaf).collect();
        let ces: Vec<&'static ClassEntry> = reg.schemas.iter().map(|s| s.ce).collect();
        (reg.schemas.len(), flags, ces)
    });
    let next_id = schema_count;

    let mut fields = Vec::with_capacity(fields_ht.len());
    let mut direct_decode_offsets = Vec::with_capacity(fields_ht.len());
    let mut encode_fields = Vec::with_capacity(fields_ht.len());
    // 16-byte headroom cushion so branchless 4B tag writes never underflow `RevBuf::base`.
    let mut max_scalar_reserve = 16usize;
    let mut is_leaf = true;
    let mut all_direct_props = true;
    let mut all_direct_decode = true;
    let mut child_ids = Vec::new();
    let mut fast_lookup = [u16::MAX; 64];
    let mut overflow_lookup = HashMap::new();

    for (_, item) in fields_ht.iter() {
        let Some(row) = item.dereference().array() else {
            return Err(encode_exception("omnibuf: field spec must be an array"));
        };

        let num_raw = row
            .get("number")
            .and_then(|v| v.long())
            .ok_or_else(|| encode_exception("omnibuf: field spec missing integer 'number'"))?;
        if num_raw <= 0 || num_raw > i64::from(MAX_FIELD_NUMBER) {
            return Err(encode_exception("omnibuf: field number out of valid range"));
        }
        let number = num_raw as u32;

        let prop = row
            .get("prop")
            .and_then(|v| v.str())
            .ok_or_else(|| encode_exception("omnibuf: field spec missing string 'prop'"))?
            .to_string();

        let kind_str = row
            .get("kind")
            .and_then(|v| v.str())
            .ok_or_else(|| encode_exception("omnibuf: field spec missing string 'kind'"))?;

        let omit_empty = row.get("omitEmpty").and_then(|v| v.bool()).unwrap_or(false);
        let nullable = row.get("nullable").and_then(|v| v.bool()).unwrap_or(false);
        let sub_id = match row.get("subSchemaId").and_then(|v| v.long()) {
            Some(id) if id >= 0 => Some(id as usize),
            _ => None,
        };

        let kind = match kind_str {
            "message" => {
                is_leaf = false;
                let id = sub_id.ok_or_else(|| {
                    encode_exception("omnibuf: message field requires valid subSchemaId")
                })?;
                if id > next_id {
                    return Err(encode_exception("omnibuf: invalid subSchemaId"));
                }
                child_ids.push(id);
                FieldKind::SubMsg(id)
            }
            "array" => {
                is_leaf = false;
                let ek_str = row
                    .get("elemKind")
                    .and_then(|v| v.str())
                    .ok_or_else(|| encode_exception("omnibuf: array field missing 'elemKind'"))?;
                let ek = parse_elem_kind(ek_str, sub_id, next_id + 1)?;
                if let ElemKind::SubMsg(id) = ek {
                    child_ids.push(id);
                }
                FieldKind::Array(ek)
            }
            "map" => {
                is_leaf = false;
                let kk_str = row
                    .get("keyKind")
                    .and_then(|v| v.str())
                    .ok_or_else(|| encode_exception("omnibuf: map field missing 'keyKind'"))?;
                let vk_str = row
                    .get("valKind")
                    .and_then(|v| v.str())
                    .ok_or_else(|| encode_exception("omnibuf: map field missing 'valKind'"))?;
                let key = ScalarKind::from_name(kk_str).ok_or_else(|| {
                    encode_exception(&format!("omnibuf: invalid map key kind '{kk_str}'"))
                })?;
                if !key.is_valid_map_key() {
                    return Err(encode_exception("omnibuf: unsupported map key wire type"));
                }
                let val = parse_elem_kind(vk_str, sub_id, next_id + 1)?;
                if let ElemKind::SubMsg(id) = val {
                    child_ids.push(id);
                }
                FieldKind::Map { key, val }
            }
            other => {
                let scalar = ScalarKind::from_name(other).ok_or_else(|| {
                    encode_exception(&format!("omnibuf: unsupported wire kind '{other}'"))
                })?;
                FieldKind::Scalar(scalar)
            }
        };

        let sub_ce = match kind {
            FieldKind::SubMsg(id) => {
                if id == next_id {
                    Some(ce)
                } else {
                    schema_ces.get(id).copied()
                }
            }
            _ => None,
        };
        let (prop_name_ptr, prop_offset, direct_offset) =
            resolve_property_info(ce, &prop, kind, sub_ce)?;
        if direct_offset.is_none() {
            all_direct_decode = false;
        }
        direct_decode_offsets.push(direct_offset);

        let (tag_bytes, tag_len) = precompute_tag(number, kind.wire_type());
        let (bool_true_tag_bytes, bool_true_tag_len) =
            if matches!(kind, FieldKind::Scalar(ScalarKind::Bool)) {
                precompute_tag(number, WIRE_BOOL_TRUE)
            } else {
                ([0u8; 9], 0)
            };

        let idx = fields.len();
        if (number as usize) < 64 {
            fast_lookup[number as usize] = idx as u16;
        } else {
            overflow_lookup.insert(number, idx);
        }

        let compact_offset = match prop_offset {
            Some(off) if off < u32::MAX as usize => off as u32,
            _ => {
                all_direct_props = false;
                u32::MAX
            }
        };

        let tag_hi = pack_tag_hi(&tag_bytes, tag_len);
        let check_zero = omit_empty && !nullable;
        let is_fast_field = compact_offset != u32::MAX && tag_len <= 4;

        let (op, aux) = if !is_fast_field {
            (EncodeOp::Slow, 0u32)
        } else {
            match kind {
                FieldKind::Scalar(ScalarKind::Uint32) if check_zero => (EncodeOp::Uint32Omit, 0),
                FieldKind::Scalar(ScalarKind::Uint64) if check_zero => (EncodeOp::Uint64Omit, 0),
                FieldKind::Scalar(ScalarKind::Sint32) if check_zero => (EncodeOp::Sint32Omit, 0),
                FieldKind::Scalar(ScalarKind::Bool) if check_zero => (
                    EncodeOp::BoolOmit,
                    pack_tag_hi(&bool_true_tag_bytes, bool_true_tag_len),
                ),
                FieldKind::Scalar(ScalarKind::Float32) if check_zero => (EncodeOp::Float32Omit, 0),
                FieldKind::Scalar(ScalarKind::Float64) if check_zero => (EncodeOp::Float64Omit, 0),
                FieldKind::Scalar(ScalarKind::String) if check_zero => (EncodeOp::StringOmit, 0),
                FieldKind::SubMsg(id) if leaf_flags.get(id).copied().unwrap_or(false) => {
                    (EncodeOp::LeafSubMsg, id as u32)
                }
                FieldKind::Array(ElemKind::Scalar(ScalarKind::Uint32)) if omit_empty => {
                    (EncodeOp::ArrayUint32, 0)
                }
                FieldKind::Array(ElemKind::Scalar(ScalarKind::String)) if omit_empty => {
                    (EncodeOp::ArrayString, 0)
                }
                FieldKind::Array(ElemKind::SubMsg(id))
                    if omit_empty && leaf_flags.get(id).copied().unwrap_or(false) =>
                {
                    (EncodeOp::ArrayLeafSubMsg, id as u32)
                }
                _ => (EncodeOp::Slow, 0),
            }
        };

        let tl = usize::from(tag_len);
        let field_fixed_max = match kind {
            FieldKind::Scalar(ScalarKind::Bool) => tl,
            FieldKind::Scalar(ScalarKind::Fixed32 | ScalarKind::Sfixed32 | ScalarKind::Float32) => {
                tl + 4
            }
            FieldKind::Scalar(ScalarKind::Fixed64 | ScalarKind::Sfixed64 | ScalarKind::Float64) => {
                tl + 8
            }
            _ => tl + 9,
        };
        max_scalar_reserve = max_scalar_reserve.saturating_add(field_fixed_max);

        encode_fields.push(EncodeField {
            prop_offset: compact_offset,
            tag_hi,
            aux,
            field_idx: idx as u16,
            op: op as u8,
            tag_len,
        });

        fields.push(FieldDef {
            prop,
            prop_name_ptr,
            prop_offset,
            kind,
            omit_empty,
            nullable,
            tag_bytes,
            tag_len,
            bool_true_tag_bytes,
            bool_true_tag_len,
        });
    }

    encode_fields.reverse();
    let encode_fns_rev: Vec<*const ()> = encode_fields
        .iter()
        .map(|f| crate::encode::op_to_fn_ptr(EncodeOp::from_u8(f.op)))
        .collect();

    let ce_addr = ce as *const ClassEntry as usize;

    SCHEMAS.with(|cell| {
        let mut reg = cell
            .try_borrow_mut()
            .map_err(|_| encode_exception("omnibuf: re-entrant schema registration"))?;

        let tree_all_direct_props = all_direct_props
            && child_ids.iter().all(|&cid| {
                cid == next_id
                    || reg
                        .schemas
                        .get(cid)
                        .is_some_and(|child| child.tree_all_direct_props)
            });

        let tree_all_direct_decode = all_direct_decode
            && child_ids.iter().all(|&cid| {
                cid == next_id
                    || reg
                        .schemas
                        .get(cid)
                        .is_some_and(|child| child.tree_all_direct_decode)
            });

        let decode_fields: Box<[DecodeField]> = fields
            .iter()
            .zip(direct_decode_offsets.iter())
            .map(|(f, &direct_offset)| DecodeField {
                kind: f.kind,
                prop_name_ptr: f.prop_name_ptr,
                prop_offset: f.prop_offset,
                direct_offset,
                fallback_prop: if f.prop_name_ptr.is_none() || f.prop_offset.is_none() {
                    Some(f.prop.clone())
                } else {
                    None
                },
            })
            .collect();
        let decode_info = Rc::new(DecodeSchemaInfo {
            ce,
            fields: decode_fields,
            fast_lookup,
            overflow_lookup,
        });

        let def = SchemaDef {
            ce,
            fields,
            encode_fields_rev: encode_fields,
            encode_fns_rev,
            max_scalar_reserve,
            is_leaf,
            tree_all_direct_props,
            tree_all_direct_decode,
            decode_info,
        };

        let id = reg.schemas.len();
        reg.schemas.push(def);
        reg.insert_ce(ce_addr, id);

        if tree_all_direct_props {
            let schemas_ptr = reg.schemas.as_ptr();
            let schemas_len = reg.schemas.len();
            // SAFETY: `id < schemas_len`.
            let schema_ptr = unsafe { schemas_ptr.add(id) };
            set_fast_cache(FastCeCache {
                ce: ce_addr,
                schema_ptr,
                schemas_ptr,
                schemas_len,
            });
        } else {
            set_fast_cache(FastCeCache::EMPTY);
        }

        Ok(id as i64)
    })
}

fn is_zend_type_compatible(
    ty: &zend_type,
    kind: FieldKind,
    sub_ce: Option<&'static ClassEntry>,
) -> bool {
    // Untyped property accepts any value.
    if ty.type_mask == 0 && ty.ptr.is_null() {
        return true;
    }
    let mask = ty.type_mask;
    match kind {
        FieldKind::Scalar(
            ScalarKind::Uint32
            | ScalarKind::Uint64
            | ScalarKind::Sint32
            | ScalarKind::Sint64
            | ScalarKind::Fixed32
            | ScalarKind::Fixed64
            | ScalarKind::Sfixed32
            | ScalarKind::Sfixed64,
        ) => (mask & (1 << IS_LONG)) != 0,
        FieldKind::Scalar(ScalarKind::Bool) => (mask & MAY_BE_BOOL) == MAY_BE_BOOL,
        FieldKind::Scalar(ScalarKind::Float32 | ScalarKind::Float64) => {
            (mask & (1 << IS_DOUBLE)) != 0
        }
        FieldKind::Scalar(ScalarKind::String | ScalarKind::Bytes) => {
            (mask & (1 << IS_STRING)) != 0
        }
        FieldKind::Array(_) | FieldKind::Map { .. } => (mask & (1 << IS_ARRAY)) != 0,
        FieldKind::SubMsg(_) => {
            if (mask & (1 << IS_OBJECT)) != 0 {
                return true;
            }
            if (mask & _ZEND_TYPE_NAME_BIT) != 0
                && (mask & ZEND_TYPE_LIST_BIT) == 0
                && !ty.ptr.is_null()
                && let Some(target_ce) = sub_ce
                && !target_ce.name.is_null()
            {
                // SAFETY: `_ZEND_TYPE_NAME_BIT` without `ZEND_TYPE_LIST_BIT` guarantees
                // `ty.ptr` is a valid `zend_string*`, and `target_ce.name` is a valid `zend_string*`.
                let prop_zstr = unsafe { &*(ty.ptr as *const zend_string) };
                let ce_zstr = unsafe { &*target_ce.name };
                let prop_bytes = unsafe {
                    std::slice::from_raw_parts(prop_zstr.val.as_ptr() as *const u8, prop_zstr.len)
                };
                let ce_bytes = unsafe {
                    std::slice::from_raw_parts(ce_zstr.val.as_ptr() as *const u8, ce_zstr.len)
                };
                return prop_bytes.eq_ignore_ascii_case(ce_bytes);
            }
            false
        }
    }
}

fn resolve_property_info(
    ce: &'static ClassEntry,
    prop: &str,
    kind: FieldKind,
    sub_ce: Option<&'static ClassEntry>,
) -> PhpResult<(Option<*mut zend_string>, Option<usize>, Option<usize>)> {
    // SAFETY: `ce.properties_info` is a valid Zend HashTable owned by the static ClassEntry.
    let props_ht = unsafe { &*(&raw const ce.properties_info as *const ZendHashTable) };
    let Some(entry_zval) = props_ht.get(prop) else {
        return Ok((None, None, None));
    };
    // SAFETY: Entries in `ce.properties_info` are IS_PTR zvals pointing to `zend_property_info`.
    let pinfo_ptr = unsafe { entry_zval.value.ptr as *const zend_property_info };
    if pinfo_ptr.is_null() {
        return Ok((None, None, None));
    }
    // SAFETY: Non-null `zend_property_info` pointer lives for the lifetime of the ClassEntry.
    let pinfo = unsafe { &*pinfo_ptr };
    if (pinfo.flags & ZEND_ACC_STATIC) != 0 {
        return Err(encode_exception("omnibuf: cannot bind static property"));
    }
    let name_ptr = if pinfo.name.is_null() {
        None
    } else {
        Some(pinfo.name)
    };
    let offset = if pinfo.offset == u32::MAX {
        None
    } else {
        Some(pinfo.offset as usize)
    };
    let direct_offset = if let Some(off) = offset
        && (pinfo.flags & ZEND_ACC_READONLY_BIT) == 0
        && pinfo.hooks.is_null()
        && is_zend_type_compatible(&pinfo.type_, kind, sub_ce)
    {
        Some(off)
    } else {
        None
    };
    Ok((name_ptr, offset, direct_offset))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_field_is_16_bytes() {
        assert_eq!(std::mem::size_of::<EncodeField>(), 16);
    }

    #[test]
    fn pack_tag_hi_places_bytes_at_high_end_for_reverse_writes() {
        for num in [1u32, 7, 8, 1023, 1024, 33_554_431] {
            for wt in [WIRE_UINT, WIRE_BOOL_FALSE, WIRE_BOOL_TRUE, WIRE_SUB_MSG] {
                let (bytes, len) = precompute_tag(num, wt);
                let hi = pack_tag_hi(&bytes, len).to_le_bytes();
                let start = 4 - usize::from(len);
                assert_eq!(&hi[start..], &bytes[..usize::from(len)]);
            }
        }
    }
}
