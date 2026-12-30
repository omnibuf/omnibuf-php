use std::marker::PhantomData;
use std::mem::MaybeUninit;
use std::ptr;

use ext_php_rs::boxed::ZBox;
use ext_php_rs::ffi::{
    IS_ARRAY, IS_DOUBLE, IS_FALSE, IS_LONG, IS_NULL, IS_OBJECT, IS_REFERENCE, IS_STRING, IS_TRUE,
    IS_UNDEF,
};
use ext_php_rs::prelude::*;
use ext_php_rs::types::{ZendHashTable, ZendObject, ZendStr, Zval};
use ext_php_rs::zend::ExecutorGlobals;
use omnibuf_core::wire::{MAX_NESTING_DEPTH, WIRE_STRING, WIRE_SUB_MSG, WIRE_UINT, encode_zigzag};

use crate::encode_exception;
use crate::schema::{
    ElemKind, EncodeField, EncodeOp, FastCeCache, FieldDef, FieldKind, ScalarKind, SchemaDef,
    UNSUPPORTED_SCHEMA, get_fast_cache, set_fast_cache, with_schemas,
};

const HASH_FLAG_PACKED: u32 = 1 << 2;
const HASH_FLAG_HAS_EMPTY_IND: u32 = 1 << 5;
const STACK_BUF_SIZE: usize = 4096;

const _: () = assert!(IS_UNDEF == 0 && IS_NULL == 1);

/// 1-byte error discriminant stored in `RevBuf::err` only on cold error paths,
/// allowing field handlers to return a single `*mut u8` cursor (`null` = error).
#[repr(u8)]
#[derive(Clone, Copy, Debug)]
pub enum EncodeErr {
    InvalidSchema,
    ClassMismatch,
    DepthExceeded,
    NestedDepthExceeded,
    ExpectedInt,
    ExpectedFloat,
    ExpectedString,
    ExpectedBytes,
    ExpectedSubMsg,
    InvalidUtf8,
    InvalidUtf8MapKey,
    InvalidIntMapKey,
    InvalidUintMapKey,
    Overflow,
    PhpExceptionAlreadyThrown,
}

type EncResult<T = ()> = Result<T, EncodeErr>;

#[cold]
#[inline(never)]
pub fn encode_err_to_php(err: EncodeErr) -> PhpException {
    match err {
        EncodeErr::InvalidSchema => encode_exception("omnibuf: invalid schema id"),
        EncodeErr::ClassMismatch => encode_exception("omnibuf: unexpected message class"),
        EncodeErr::DepthExceeded => encode_exception("omnibuf: encode nesting depth exceeded"),
        EncodeErr::NestedDepthExceeded => encode_exception("omnibuf: nesting depth limit exceeded"),
        EncodeErr::ExpectedInt => encode_exception("omnibuf: expected integer value"),
        EncodeErr::ExpectedFloat => encode_exception("omnibuf: expected float value"),
        EncodeErr::ExpectedString => encode_exception("omnibuf: expected string value"),
        EncodeErr::ExpectedBytes => encode_exception("omnibuf: expected bytes string value"),
        EncodeErr::ExpectedSubMsg => encode_exception("omnibuf: expected submessage object"),
        EncodeErr::InvalidUtf8 => encode_exception("omnibuf: string contains invalid UTF-8"),
        EncodeErr::InvalidUtf8MapKey => encode_exception("omnibuf: map key contains invalid UTF-8"),
        EncodeErr::InvalidIntMapKey => encode_exception("omnibuf: invalid integer map key"),
        EncodeErr::InvalidUintMapKey => {
            encode_exception("omnibuf: invalid unsigned integer map key")
        }
        EncodeErr::Overflow => encode_exception("omnibuf: encode buffer overflow"),
        EncodeErr::PhpExceptionAlreadyThrown => PhpException::from_message(String::new()),
    }
}

/// Backward-writing byte buffer backed by a 4 KiB stack array with raw pointer
/// cursors, spilling to a heap allocation only when an encoded message overflows
/// the stack capacity.
struct RevBuf<'a> {
    base: *mut u8,
    cur: *mut u8,
    end: *mut u8,
    cur_schema: *const SchemaDef,
    cur_reserve: usize,
    cur_depth: usize,
    heap: Vec<u8>,
    schemas_ptr: *const SchemaDef,
    schemas_len: usize,
    deterministic: bool,
    err: EncodeErr,
    _marker: PhantomData<&'a mut [MaybeUninit<u8>; STACK_BUF_SIZE]>,
}

impl<'a> RevBuf<'a> {
    #[inline(always)]
    fn new(
        stack: &'a mut [MaybeUninit<u8>; STACK_BUF_SIZE],
        schemas: &'a [SchemaDef],
        deterministic: bool,
    ) -> Self {
        let base = stack.as_mut_ptr().cast::<u8>();
        // SAFETY: `stack` has length `STACK_BUF_SIZE`.
        let end = unsafe { base.add(STACK_BUF_SIZE) };
        Self {
            base,
            cur: end,
            end,
            cur_schema: ptr::null(),
            cur_reserve: 0,
            cur_depth: 0,
            heap: Vec::new(),
            schemas_ptr: schemas.as_ptr(),
            schemas_len: schemas.len(),
            deterministic,
            err: EncodeErr::InvalidSchema,
            _marker: PhantomData,
        }
    }

    #[inline(always)]
    fn schema_at(&self, id: usize) -> Option<&'a SchemaDef> {
        if id < self.schemas_len {
            Some(unsafe { &*self.schemas_ptr.add(id) })
        } else {
            None
        }
    }

    #[inline(always)]
    fn avail(&self) -> usize {
        (self.cur as usize) - (self.base as usize)
    }

    #[inline(always)]
    fn written(&self) -> usize {
        (self.end as usize) - (self.cur as usize)
    }

    #[inline(always)]
    fn as_slice(&self) -> &[u8] {
        // SAFETY: All bytes in `[self.cur, self.end)` have been initialized by write calls.
        unsafe { std::slice::from_raw_parts(self.cur, self.written()) }
    }

    #[inline(always)]
    fn fail(&mut self, err: EncodeErr) -> *mut u8 {
        self.err = err;
        ptr::null_mut()
    }

    #[inline(always)]
    fn ensure(&mut self, n: usize) {
        if self.avail() < n {
            self.grow(n);
        }
    }

    #[cold]
    #[inline(never)]
    fn grow_from(&mut self, cur: *mut u8, n: usize) -> *mut u8 {
        self.cur = cur;
        self.grow(n);
        self.cur
    }

    #[cold]
    #[inline(never)]
    fn grow(&mut self, n: usize) {
        let used = self.written();
        let needed = used
            .checked_add(n)
            .expect("omnibuf: encode buffer overflow");
        let old_cap = (self.end as usize) - (self.base as usize);
        let target_cap = needed.next_power_of_two().max(old_cap.saturating_mul(2));
        let mut new_heap = Vec::<u8>::with_capacity(target_cap);
        let actual_cap = new_heap.capacity();
        // SAFETY: `new_heap` has capacity `actual_cap >= used`.
        unsafe {
            let new_end = new_heap.as_mut_ptr().add(actual_cap);
            let new_cur = new_end.sub(used);
            if used > 0 {
                std::ptr::copy_nonoverlapping(self.cur, new_cur, used);
            }
        }
        self.heap = new_heap;
        let base = self.heap.as_mut_ptr();
        // SAFETY: `self.heap` owns a live allocation of `actual_cap` bytes.
        unsafe {
            self.base = base;
            self.end = base.add(actual_cap);
            self.cur = self.end.sub(used);
        }
    }
}

type FieldEncFn =
    unsafe fn(cur: *mut u8, rev: &mut RevBuf<'_>, obj_ptr: *const u8, f: &EncodeField) -> *mut u8;

pub fn op_to_fn_ptr(op: EncodeOp) -> *const () {
    let f: FieldEncFn = match op {
        EncodeOp::Uint32Omit => enc_uint32_omit,
        EncodeOp::Uint64Omit => enc_uint64_omit,
        EncodeOp::Sint32Omit => enc_sint32_omit,
        EncodeOp::BoolOmit => enc_bool_omit,
        EncodeOp::Float32Omit => enc_float32_omit,
        EncodeOp::Float64Omit => enc_float64_omit,
        EncodeOp::StringOmit => enc_string_omit,
        EncodeOp::LeafSubMsg => enc_leaf_submsg,
        EncodeOp::ArrayUint32 => enc_array_uint32,
        EncodeOp::ArrayString => enc_array_string,
        EncodeOp::ArrayLeafSubMsg => enc_array_leaf_submsg,
        EncodeOp::Slow => enc_slow_field,
    };
    f as *const ()
}

#[inline(always)]
unsafe fn put_u8(cur: *mut u8, b: u8) -> *mut u8 {
    unsafe {
        let p = cur.sub(1);
        *p = b;
        p
    }
}

#[inline(always)]
unsafe fn put_u16_le(cur: *mut u8, v: u16) -> *mut u8 {
    unsafe {
        let p = cur.sub(2);
        p.cast::<u16>().write_unaligned(v.to_le());
        p
    }
}

#[inline(always)]
unsafe fn put_u32_le(cur: *mut u8, v: u32) -> *mut u8 {
    unsafe {
        let p = cur.sub(4);
        p.cast::<u32>().write_unaligned(v.to_le());
        p
    }
}

#[inline(always)]
unsafe fn put_u64_le(cur: *mut u8, v: u64) -> *mut u8 {
    unsafe {
        let p = cur.sub(8);
        p.cast::<u64>().write_unaligned(v.to_le());
        p
    }
}

#[inline(always)]
unsafe fn put_raw_ptr(cur: *mut u8, src: *const u8, len: usize) -> *mut u8 {
    if len == 0 {
        return cur;
    }
    unsafe {
        let p = cur.sub(len);
        std::ptr::copy_nonoverlapping(src, p, len);
        p
    }
}

#[inline(always)]
unsafe fn put_varint(cur: *mut u8, v: u64) -> *mut u8 {
    unsafe {
        if v < 128 {
            put_u8(cur, ((v as u8) << 1) | 1)
        } else if v < 16_384 {
            put_u16_le(cur, ((v as u16) << 2) | 2)
        } else if v < 536_870_912 {
            put_u32_le(cur, ((v as u32) << 3) | 4)
        } else {
            let p = cur.sub(9);
            *p = 0;
            p.add(1).cast::<u64>().write_unaligned(v.to_le());
            p
        }
    }
}

/// Branchless 2-store right-aligned varint writer (1/2/4/9 bytes) for integer
/// arrays where element magnitudes vary unpredictably across iterations.
/// Caller guarantees at least 9 bytes available below `cur`.
#[inline(always)]
unsafe fn put_varint_branchless(cur: *mut u8, v: u64) -> *mut u8 {
    let (word, len): (u64, usize) = if v < 128 {
        (((v << 1) | 1) << 56, 1)
    } else if v < 16_384 {
        (((v << 2) | 2) << 48, 2)
    } else if v < 536_870_912 {
        (((v << 3) | 4) << 32, 4)
    } else {
        (v, 9)
    };
    unsafe {
        *cur.sub(9) = 0;
        cur.sub(8).cast::<u64>().write_unaligned(word.to_le());
        cur.sub(len)
    }
}

#[inline(always)]
unsafe fn put_len_varint(cur: *mut u8, len: usize) -> *mut u8 {
    if len < 128 {
        unsafe { put_u8(cur, ((len as u8) << 1) | 1) }
    } else {
        unsafe { put_varint(cur, len as u64) }
    }
}

#[inline(always)]
unsafe fn put_container_len(cur: *mut u8, body_len: usize) -> *mut u8 {
    unsafe {
        if body_len <= 16_383 {
            put_u16_le(cur, ((body_len as u16) << 2) | 2)
        } else {
            put_varint(cur, body_len as u64)
        }
    }
}

/// Branchless 1/2/4-byte tag write using pre-aligned `tag_hi` and direct `tag_len`.
/// Caller guarantees at least 4 bytes available below `cur`.
#[inline(always)]
unsafe fn put_short_tag(cur: *mut u8, tag_hi: u32, tag_len: u8) -> *mut u8 {
    unsafe {
        cur.sub(4).cast::<u32>().write_unaligned(tag_hi.to_le());
        cur.sub(usize::from(tag_len))
    }
}

#[inline(always)]
unsafe fn put_field_tag_bytes(cur: *mut u8, tag_bytes: &[u8; 9], tag_len: u8) -> *mut u8 {
    if tag_len == 1 {
        unsafe { put_u8(cur, tag_bytes[0]) }
    } else {
        unsafe { put_raw_ptr(cur, tag_bytes.as_ptr(), usize::from(tag_len)) }
    }
}

#[cfg(target_arch = "aarch64")]
#[cold]
#[inline(never)]
unsafe fn copy_and_check_ascii_gt64(src: *const u8, dst: *mut u8, len: usize) -> bool {
    use std::arch::aarch64::{vdupq_n_u8, vld1q_u8, vmaxvq_u8, vorrq_u8, vst1q_u8};
    let mut acc = unsafe { vdupq_n_u8(0) };
    let mut i = 0usize;
    while i + 64 <= len {
        unsafe {
            let v0 = vld1q_u8(src.add(i));
            let v1 = vld1q_u8(src.add(i + 16));
            let v2 = vld1q_u8(src.add(i + 32));
            let v3 = vld1q_u8(src.add(i + 48));
            vst1q_u8(dst.add(i), v0);
            vst1q_u8(dst.add(i + 16), v1);
            vst1q_u8(dst.add(i + 32), v2);
            vst1q_u8(dst.add(i + 48), v3);
            acc = vorrq_u8(acc, vorrq_u8(vorrq_u8(v0, v1), vorrq_u8(v2, v3)));
        }
        i += 64;
    }
    while i + 16 < len {
        unsafe {
            let v = vld1q_u8(src.add(i));
            vst1q_u8(dst.add(i), v);
            acc = vorrq_u8(acc, v);
        }
        i += 16;
    }
    if i < len {
        unsafe {
            let v = vld1q_u8(src.add(len - 16));
            vst1q_u8(dst.add(len - 16), v);
            acc = vorrq_u8(acc, v);
        }
    }
    unsafe { vmaxvq_u8(acc) < 0x80 }
}

#[cfg(not(target_arch = "aarch64"))]
#[cold]
#[inline(never)]
unsafe fn copy_and_check_ascii_gt64(src: *const u8, dst: *mut u8, len: usize) -> bool {
    let mut acc: u64 = 0;
    let mut i = 0usize;
    while i + 32 <= len {
        unsafe {
            let w0 = src.add(i).cast::<u64>().read_unaligned();
            let w1 = src.add(i + 8).cast::<u64>().read_unaligned();
            let w2 = src.add(i + 16).cast::<u64>().read_unaligned();
            let w3 = src.add(i + 24).cast::<u64>().read_unaligned();
            dst.add(i).cast::<u64>().write_unaligned(w0);
            dst.add(i + 8).cast::<u64>().write_unaligned(w1);
            dst.add(i + 16).cast::<u64>().write_unaligned(w2);
            dst.add(i + 24).cast::<u64>().write_unaligned(w3);
            acc |= (w0 | w1) | (w2 | w3);
        }
        i += 32;
    }
    while i + 8 < len {
        unsafe {
            let w = src.add(i).cast::<u64>().read_unaligned();
            dst.add(i).cast::<u64>().write_unaligned(w);
            acc |= w;
        }
        i += 8;
    }
    if i < len {
        unsafe {
            let w = src.add(len - 8).cast::<u64>().read_unaligned();
            dst.add(len - 8).cast::<u64>().write_unaligned(w);
            acc |= w;
        }
    }
    (acc & 0x8080_8080_8080_8080) == 0
}

/// Fused single-pass copy + ASCII check for `len <= 64` (leaf, no calls).
#[inline(always)]
unsafe fn copy_and_check_ascii_le64(src: *const u8, dst: *mut u8, len: usize) -> bool {
    #[cfg(target_arch = "aarch64")]
    {
        use std::arch::aarch64::{vld1q_u8, vmaxvq_u8, vorrq_u8, vst1q_u8};
        if len >= 32 {
            unsafe {
                let a0 = vld1q_u8(src);
                let a1 = vld1q_u8(src.add(16));
                let b0 = vld1q_u8(src.add(len - 32));
                let b1 = vld1q_u8(src.add(len - 16));
                vst1q_u8(dst, a0);
                vst1q_u8(dst.add(16), a1);
                vst1q_u8(dst.add(len - 32), b0);
                vst1q_u8(dst.add(len - 16), b1);
                return vmaxvq_u8(vorrq_u8(vorrq_u8(a0, a1), vorrq_u8(b0, b1))) < 0x80;
            }
        }
        if len >= 16 {
            unsafe {
                let a0 = vld1q_u8(src);
                let b0 = vld1q_u8(src.add(len - 16));
                vst1q_u8(dst, a0);
                vst1q_u8(dst.add(len - 16), b0);
                return vmaxvq_u8(vorrq_u8(a0, b0)) < 0x80;
            }
        }
    }
    #[cfg(not(target_arch = "aarch64"))]
    if len >= 32 {
        let acc = unsafe {
            let a0 = src.cast::<u64>().read_unaligned();
            let a1 = src.add(8).cast::<u64>().read_unaligned();
            let a2 = src.add(16).cast::<u64>().read_unaligned();
            let a3 = src.add(24).cast::<u64>().read_unaligned();
            let b0 = src.add(len - 32).cast::<u64>().read_unaligned();
            let b1 = src.add(len - 24).cast::<u64>().read_unaligned();
            let b2 = src.add(len - 16).cast::<u64>().read_unaligned();
            let b3 = src.add(len - 8).cast::<u64>().read_unaligned();
            dst.cast::<u64>().write_unaligned(a0);
            dst.add(8).cast::<u64>().write_unaligned(a1);
            dst.add(16).cast::<u64>().write_unaligned(a2);
            dst.add(24).cast::<u64>().write_unaligned(a3);
            dst.add(len - 32).cast::<u64>().write_unaligned(b0);
            dst.add(len - 24).cast::<u64>().write_unaligned(b1);
            dst.add(len - 16).cast::<u64>().write_unaligned(b2);
            dst.add(len - 8).cast::<u64>().write_unaligned(b3);
            (a0 | a1 | a2 | a3) | (b0 | b1 | b2 | b3)
        };
        return (acc & 0x8080_8080_8080_8080) == 0;
    } else if len >= 16 {
        let acc = unsafe {
            let w0 = src.cast::<u64>().read_unaligned();
            let w1 = src.add(8).cast::<u64>().read_unaligned();
            let w2 = src.add(len - 16).cast::<u64>().read_unaligned();
            let w3 = src.add(len - 8).cast::<u64>().read_unaligned();
            dst.cast::<u64>().write_unaligned(w0);
            dst.add(8).cast::<u64>().write_unaligned(w1);
            dst.add(len - 16).cast::<u64>().write_unaligned(w2);
            dst.add(len - 8).cast::<u64>().write_unaligned(w3);
            (w0 | w1) | (w2 | w3)
        };
        return (acc & 0x8080_8080_8080_8080) == 0;
    }

    let acc: u64 = if len >= 8 {
        unsafe {
            let w0 = src.cast::<u64>().read_unaligned();
            let w1 = src.add(len - 8).cast::<u64>().read_unaligned();
            dst.cast::<u64>().write_unaligned(w0);
            dst.add(len - 8).cast::<u64>().write_unaligned(w1);
            w0 | w1
        }
    } else if len >= 4 {
        unsafe {
            let w0 = src.cast::<u32>().read_unaligned();
            let w1 = src.add(len - 4).cast::<u32>().read_unaligned();
            dst.cast::<u32>().write_unaligned(w0);
            dst.add(len - 4).cast::<u32>().write_unaligned(w1);
            u64::from(w0 | w1)
        }
    } else if len >= 2 {
        unsafe {
            let w0 = src.cast::<u16>().read_unaligned();
            let w1 = src.add(len - 2).cast::<u16>().read_unaligned();
            dst.cast::<u16>().write_unaligned(w0);
            dst.add(len - 2).cast::<u16>().write_unaligned(w1);
            u64::from(w0 | w1)
        }
    } else if len == 1 {
        unsafe {
            let b = *src;
            *dst = b;
            u64::from(b)
        }
    } else {
        0
    };
    (acc & 0x8080_8080_8080_8080) == 0
}

/// Fused single-pass copy + ASCII check (NEON on aarch64, 64-bit SWAR elsewhere).
#[inline(always)]
unsafe fn copy_and_check_ascii(src: *const u8, dst: *mut u8, len: usize) -> bool {
    if len <= 64 {
        return unsafe { copy_and_check_ascii_le64(src, dst, len) };
    }
    unsafe { copy_and_check_ascii_gt64(src, dst, len) }
}

#[cold]
#[inline(never)]
fn validate_utf8_slow(bytes: &[u8]) -> EncResult {
    if std::str::from_utf8(bytes).is_err() {
        return Err(EncodeErr::InvalidUtf8);
    }
    Ok(())
}

#[inline(always)]
unsafe fn put_utf8_ptr(cur: *mut u8, src: *const u8, len: usize) -> EncResult<*mut u8> {
    if len == 0 {
        return Ok(cur);
    }
    let dst = unsafe { cur.sub(len) };
    if !unsafe { copy_and_check_ascii(src, dst, len) } {
        validate_utf8_slow(unsafe { std::slice::from_raw_parts(src, len) })?;
    }
    Ok(dst)
}

#[inline(always)]
fn fast_deref(v: &Zval) -> &Zval {
    let ty = unsafe { v.u1.v.type_ };
    if ty >= IS_REFERENCE as u8 {
        v.dereference()
    } else {
        v
    }
}

#[cold]
#[inline(never)]
fn read_dynamic_prop<'a>(obj: &'a ZendObject, prop: &str) -> EncResult<Option<(&'a Zval, u8)>> {
    let val = obj.get_property::<&Zval>(prop).ok().map(fast_deref);
    if ExecutorGlobals::has_exception() {
        return Err(EncodeErr::PhpExceptionAlreadyThrown);
    }
    let Some(v) = val else {
        return Ok(None);
    };
    let ty = unsafe { v.u1.v.type_ };
    if ty <= IS_NULL as u8 {
        return Ok(None);
    }
    Ok(Some((v, ty)))
}

#[inline(always)]
fn ht_count(ht: &ZendHashTable) -> usize {
    let flags = unsafe { ht.u.flags };
    if (flags & HASH_FLAG_HAS_EMPTY_IND) == 0 {
        ht.nNumOfElements as usize
    } else {
        ht.len()
    }
}

#[cold]
#[inline(never)]
fn zval_to_i64_slow(val: &Zval) -> EncResult<i64> {
    if let Some(b) = val.bool() {
        Ok(i64::from(b))
    } else if let Some(f) = val.double() {
        Ok(f as i64)
    } else {
        Err(EncodeErr::ExpectedInt)
    }
}

#[inline(always)]
fn zval_to_i64_with_ty(val: &Zval, ty: u8) -> EncResult<i64> {
    if ty == IS_LONG as u8 {
        return Ok(unsafe { val.value.lval });
    }
    zval_to_i64_slow(val)
}

#[inline(always)]
fn zval_to_i64(val: &Zval) -> EncResult<i64> {
    let ty = unsafe { val.u1.v.type_ };
    zval_to_i64_with_ty(val, ty)
}

#[cold]
#[inline(never)]
fn zval_to_f64_slow(val: &Zval) -> EncResult<f64> {
    if let Some(n) = val.long() {
        Ok(n as f64)
    } else {
        Err(EncodeErr::ExpectedFloat)
    }
}

#[inline(always)]
fn zval_to_f64_with_ty(val: &Zval, ty: u8) -> EncResult<f64> {
    if ty == IS_DOUBLE as u8 {
        return Ok(unsafe { val.value.dval });
    }
    zval_to_f64_slow(val)
}

#[inline(always)]
fn zval_to_f64(val: &Zval) -> EncResult<f64> {
    let ty = unsafe { val.u1.v.type_ };
    zval_to_f64_with_ty(val, ty)
}

#[inline(always)]
fn zval_bool_with_ty(val: &Zval, ty: u8) -> bool {
    if ty == IS_TRUE as u8 {
        true
    } else if ty == IS_FALSE as u8 {
        false
    } else {
        val.bool().unwrap_or(false)
    }
}

// ============================================================================
// Direct-threaded per-field encoders (4-arg ABI with `cur` in x0 so consecutive
// calls chain `cur` with zero register moves; scalar + short-ASCII string
// handlers are zero-stack-frame leaf functions).
// ============================================================================

unsafe fn enc_uint32_omit(
    mut cur: *mut u8,
    rev: &mut RevBuf<'_>,
    obj_ptr: *const u8,
    f: &EncodeField,
) -> *mut u8 {
    let zval = unsafe { &*(obj_ptr.add(f.prop_offset as usize) as *const Zval) };
    if unsafe { zval.u1.v.type_ } == IS_LONG as u8 {
        let n = (unsafe { zval.value.lval } as u64) & 0xFFFF_FFFF;
        if n == 0 {
            return cur;
        }
        cur = unsafe { put_varint(cur, n) };
        return unsafe { put_short_tag(cur, f.tag_hi, f.tag_len) };
    }
    unsafe { enc_slow_field(cur, rev, obj_ptr, f) }
}

unsafe fn enc_uint64_omit(
    mut cur: *mut u8,
    rev: &mut RevBuf<'_>,
    obj_ptr: *const u8,
    f: &EncodeField,
) -> *mut u8 {
    let zval = unsafe { &*(obj_ptr.add(f.prop_offset as usize) as *const Zval) };
    if unsafe { zval.u1.v.type_ } == IS_LONG as u8 {
        let n = (unsafe { zval.value.lval }) as u64;
        if n == 0 {
            return cur;
        }
        cur = unsafe { put_varint(cur, n) };
        return unsafe { put_short_tag(cur, f.tag_hi, f.tag_len) };
    }
    unsafe { enc_slow_field(cur, rev, obj_ptr, f) }
}

unsafe fn enc_sint32_omit(
    mut cur: *mut u8,
    rev: &mut RevBuf<'_>,
    obj_ptr: *const u8,
    f: &EncodeField,
) -> *mut u8 {
    let zval = unsafe { &*(obj_ptr.add(f.prop_offset as usize) as *const Zval) };
    if unsafe { zval.u1.v.type_ } == IS_LONG as u8 {
        let n = i64::from(unsafe { zval.value.lval } as i32);
        if n == 0 {
            return cur;
        }
        cur = unsafe { put_varint(cur, encode_zigzag(n)) };
        return unsafe { put_short_tag(cur, f.tag_hi, f.tag_len) };
    }
    unsafe { enc_slow_field(cur, rev, obj_ptr, f) }
}

unsafe fn enc_bool_omit(
    cur: *mut u8,
    rev: &mut RevBuf<'_>,
    obj_ptr: *const u8,
    f: &EncodeField,
) -> *mut u8 {
    let zval = unsafe { &*(obj_ptr.add(f.prop_offset as usize) as *const Zval) };
    let ty = unsafe { zval.u1.v.type_ };
    if ty == IS_TRUE as u8 {
        return unsafe { put_short_tag(cur, f.aux, f.tag_len) };
    }
    if ty == IS_FALSE as u8 {
        return cur;
    }
    unsafe { enc_slow_field(cur, rev, obj_ptr, f) }
}

unsafe fn enc_float32_omit(
    mut cur: *mut u8,
    rev: &mut RevBuf<'_>,
    obj_ptr: *const u8,
    f: &EncodeField,
) -> *mut u8 {
    let zval = unsafe { &*(obj_ptr.add(f.prop_offset as usize) as *const Zval) };
    if unsafe { zval.u1.v.type_ } == IS_DOUBLE as u8 {
        let bits = (unsafe { zval.value.dval } as f32).to_bits();
        if bits == 0 {
            return cur;
        }
        cur = unsafe { put_u32_le(cur, bits) };
        return unsafe { put_short_tag(cur, f.tag_hi, f.tag_len) };
    }
    unsafe { enc_slow_field(cur, rev, obj_ptr, f) }
}

unsafe fn enc_float64_omit(
    mut cur: *mut u8,
    rev: &mut RevBuf<'_>,
    obj_ptr: *const u8,
    f: &EncodeField,
) -> *mut u8 {
    let zval = unsafe { &*(obj_ptr.add(f.prop_offset as usize) as *const Zval) };
    if unsafe { zval.u1.v.type_ } == IS_DOUBLE as u8 {
        let bits = unsafe { zval.value.dval }.to_bits();
        if bits == 0 {
            return cur;
        }
        cur = unsafe { put_u64_le(cur, bits) };
        return unsafe { put_short_tag(cur, f.tag_hi, f.tag_len) };
    }
    unsafe { enc_slow_field(cur, rev, obj_ptr, f) }
}

/// Cold path for `enc_string_omit`: strings > 64 bytes, non-ASCII UTF-8,
/// buffer growth, or non-string/reference zvals.
#[cold]
#[inline(never)]
unsafe fn enc_string_omit_cold(
    mut cur: *mut u8,
    rev: &mut RevBuf<'_>,
    obj_ptr: *const u8,
    f: &EncodeField,
) -> *mut u8 {
    let zval = unsafe { &*(obj_ptr.add(f.prop_offset as usize) as *const Zval) };
    if unsafe { zval.u1.v.type_ } == IS_STRING as u8 {
        let zs = unsafe { &*zval.value.str_ };
        let len = zs.len;
        if len == 0 {
            return cur;
        }
        let Some(needed) = len.checked_add(rev.cur_reserve) else {
            return rev.fail(EncodeErr::Overflow);
        };
        if ((cur as usize) - (rev.base as usize)) < needed {
            cur = rev.grow_from(cur, needed);
        }
        cur = match unsafe { put_utf8_ptr(cur, zs.val.as_ptr().cast::<u8>(), len) } {
            Ok(p) => p,
            Err(e) => return rev.fail(e),
        };
        cur = unsafe { put_len_varint(cur, len) };
        return unsafe { put_short_tag(cur, f.tag_hi, f.tag_len) };
    }
    unsafe { enc_slow_field(cur, rev, obj_ptr, f) }
}

/// Leaf zero-prologue fast path for ASCII strings <= 64 bytes when buffer has headroom.
unsafe fn enc_string_omit(
    cur: *mut u8,
    rev: &mut RevBuf<'_>,
    obj_ptr: *const u8,
    f: &EncodeField,
) -> *mut u8 {
    let zval = unsafe { &*(obj_ptr.add(f.prop_offset as usize) as *const Zval) };
    if unsafe { zval.u1.v.type_ } == IS_STRING as u8 {
        let zs = unsafe { &*zval.value.str_ };
        let len = zs.len;
        if len == 0 {
            return cur;
        }
        if len <= 64 && ((cur as usize) - (rev.base as usize)) >= rev.cur_reserve + 72 {
            let dst = unsafe { cur.sub(len) };
            if unsafe { copy_and_check_ascii_le64(zs.val.as_ptr().cast::<u8>(), dst, len) } {
                let p = unsafe { put_u8(dst, ((len as u8) << 1) | 1) };
                return unsafe { put_short_tag(p, f.tag_hi, f.tag_len) };
            }
        }
    }
    unsafe { enc_string_omit_cold(cur, rev, obj_ptr, f) }
}

/// Zero-indirect-call, zero-call leaf encoder for leaf submessages.
/// Returns `null` if any field needs the cold slow path (string > 64B, non-ASCII,
/// buffer growth, or non-fast zval type) so the caller can discard partial reverse
/// writes by resetting `cur = cur0` and tail-calling `enc_slow_field`.
#[inline(always)]
unsafe fn encode_leaf_fields_fast(
    mut cur: *mut u8,
    base: *mut u8,
    sub_ptr: *const u8,
    sub_schema: &SchemaDef,
    fast_str_guard: usize,
) -> *mut u8 {
    const OP_UINT32: u8 = EncodeOp::Uint32Omit as u8;
    const OP_UINT64: u8 = EncodeOp::Uint64Omit as u8;
    const OP_SINT32: u8 = EncodeOp::Sint32Omit as u8;
    const OP_BOOL: u8 = EncodeOp::BoolOmit as u8;
    const OP_FLOAT32: u8 = EncodeOp::Float32Omit as u8;
    const OP_FLOAT64: u8 = EncodeOp::Float64Omit as u8;
    const OP_STRING: u8 = EncodeOp::StringOmit as u8;
    let fields = sub_schema.encode_fields_rev.as_slice();
    for f in fields {
        let zval = unsafe { &*(sub_ptr.add(f.prop_offset as usize) as *const Zval) };
        let ty = unsafe { zval.u1.v.type_ };
        match f.op {
            OP_UINT32 => {
                if ty != IS_LONG as u8 {
                    return ptr::null_mut();
                }
                let n = (unsafe { zval.value.lval } as u64) & 0xFFFF_FFFF;
                if n != 0 {
                    cur = unsafe { put_varint(cur, n) };
                    cur = unsafe { put_short_tag(cur, f.tag_hi, f.tag_len) };
                }
            }
            OP_UINT64 => {
                if ty != IS_LONG as u8 {
                    return ptr::null_mut();
                }
                let n = (unsafe { zval.value.lval }) as u64;
                if n != 0 {
                    cur = unsafe { put_varint(cur, n) };
                    cur = unsafe { put_short_tag(cur, f.tag_hi, f.tag_len) };
                }
            }
            OP_SINT32 => {
                if ty != IS_LONG as u8 {
                    return ptr::null_mut();
                }
                let n = i64::from(unsafe { zval.value.lval } as i32);
                if n != 0 {
                    cur = unsafe { put_varint(cur, encode_zigzag(n)) };
                    cur = unsafe { put_short_tag(cur, f.tag_hi, f.tag_len) };
                }
            }
            OP_BOOL => {
                if ty == IS_TRUE as u8 {
                    cur = unsafe { put_short_tag(cur, f.aux, f.tag_len) };
                } else if ty != IS_FALSE as u8 {
                    return ptr::null_mut();
                }
            }
            OP_FLOAT32 => {
                if ty != IS_DOUBLE as u8 {
                    return ptr::null_mut();
                }
                let bits = (unsafe { zval.value.dval } as f32).to_bits();
                if bits != 0 {
                    cur = unsafe { put_u32_le(cur, bits) };
                    cur = unsafe { put_short_tag(cur, f.tag_hi, f.tag_len) };
                }
            }
            OP_FLOAT64 => {
                if ty != IS_DOUBLE as u8 {
                    return ptr::null_mut();
                }
                let bits = unsafe { zval.value.dval }.to_bits();
                if bits != 0 {
                    cur = unsafe { put_u64_le(cur, bits) };
                    cur = unsafe { put_short_tag(cur, f.tag_hi, f.tag_len) };
                }
            }
            OP_STRING => {
                if ty != IS_STRING as u8 {
                    return ptr::null_mut();
                }
                let zs = unsafe { &*zval.value.str_ };
                let len = zs.len;
                if len != 0 {
                    if len > 64 || ((cur as usize) - (base as usize)) < fast_str_guard {
                        return ptr::null_mut();
                    }
                    let dst = unsafe { cur.sub(len) };
                    if !unsafe { copy_and_check_ascii_le64(zs.val.as_ptr().cast::<u8>(), dst, len) }
                    {
                        return ptr::null_mut();
                    }
                    let p = unsafe { put_u8(dst, ((len as u8) << 1) | 1) };
                    cur = unsafe { put_short_tag(p, f.tag_hi, f.tag_len) };
                }
            }
            _ => return ptr::null_mut(),
        }
    }
    cur
}

/// Unrolled 12-way direct-threaded field dispatcher for root/composite messages.
#[inline(always)]
unsafe fn dispatch_fields_unrolled_12(
    mut cur: *mut u8,
    rev: &mut RevBuf<'_>,
    obj_ptr: *const u8,
    schema: &SchemaDef,
) -> *mut u8 {
    let n = schema.encode_fields_rev.len();
    let fields = schema.encode_fields_rev.as_ptr();
    let fns = schema.encode_fns_rev.as_ptr();
    let mut i = 0usize;

    macro_rules! call_at {
        ($idx:expr) => {{
            let f_fn: FieldEncFn = unsafe { std::mem::transmute(*fns.add($idx)) };
            cur = unsafe { f_fn(cur, rev, obj_ptr, &*fields.add($idx)) };
            if cur.is_null() {
                return ptr::null_mut();
            }
        }};
    }

    while i + 12 <= n {
        call_at!(i);
        call_at!(i + 1);
        call_at!(i + 2);
        call_at!(i + 3);
        call_at!(i + 4);
        call_at!(i + 5);
        call_at!(i + 6);
        call_at!(i + 7);
        call_at!(i + 8);
        call_at!(i + 9);
        call_at!(i + 10);
        call_at!(i + 11);
        i += 12;
    }
    let rem = n - i;
    if rem == 0 {
        return cur;
    }
    call_at!(i);
    if rem == 1 {
        return cur;
    }
    call_at!(i + 1);
    if rem == 2 {
        return cur;
    }
    call_at!(i + 2);
    if rem == 3 {
        return cur;
    }
    call_at!(i + 3);
    if rem == 4 {
        return cur;
    }
    call_at!(i + 4);
    if rem == 5 {
        return cur;
    }
    call_at!(i + 5);
    if rem == 6 {
        return cur;
    }
    call_at!(i + 6);
    if rem == 7 {
        return cur;
    }
    call_at!(i + 7);
    if rem == 8 {
        return cur;
    }
    call_at!(i + 8);
    if rem == 9 {
        return cur;
    }
    call_at!(i + 9);
    if rem == 10 {
        return cur;
    }
    call_at!(i + 10);
    cur
}

unsafe fn enc_leaf_submsg(
    cur0: *mut u8,
    rev: &mut RevBuf<'_>,
    obj_ptr: *const u8,
    f: &EncodeField,
) -> *mut u8 {
    let zval = unsafe { &*(obj_ptr.add(f.prop_offset as usize) as *const Zval) };
    let ty = unsafe { zval.u1.v.type_ };
    if ty == IS_OBJECT as u8 {
        if rev.cur_depth < MAX_NESTING_DEPTH
            && let Some(sub_schema) = rev.schema_at(f.aux as usize)
        {
            let sub_obj = unsafe { &*zval.value.obj };
            let sub_need = sub_schema
                .max_scalar_reserve
                .saturating_add(rev.cur_reserve);
            if std::ptr::eq(sub_obj.ce as *const _, sub_schema.ce as *const _)
                && ((cur0 as usize) - (rev.base as usize)) >= sub_need
            {
                let sub_ptr = sub_obj as *const ZendObject as *const u8;
                let cur = unsafe {
                    encode_leaf_fields_fast(cur0, rev.base, sub_ptr, sub_schema, sub_need + 72)
                };
                if !cur.is_null() {
                    let body_len = (cur0 as usize) - (cur as usize);
                    let cur = unsafe { put_container_len(cur, body_len) };
                    return unsafe { put_short_tag(cur, f.tag_hi, f.tag_len) };
                }
            }
        }
    } else if ty <= IS_NULL as u8 {
        return cur0;
    }
    unsafe { enc_slow_field(cur0, rev, obj_ptr, f) }
}

unsafe fn enc_array_uint32(
    cur0: *mut u8,
    rev: &mut RevBuf<'_>,
    obj_ptr: *const u8,
    f: &EncodeField,
) -> *mut u8 {
    let zval = unsafe { &*(obj_ptr.add(f.prop_offset as usize) as *const Zval) };
    let ty = unsafe { zval.u1.v.type_ };
    if ty == IS_ARRAY as u8 {
        let ht = unsafe { &*zval.value.arr };
        let flags = unsafe { ht.u.flags };
        if (flags & HASH_FLAG_HAS_EMPTY_IND) == 0 {
            let count = ht.nNumOfElements as usize;
            if count == 0 {
                return cur0;
            }
            if (flags & HASH_FLAG_PACKED) != 0
                && rev.cur_depth < MAX_NESTING_DEPTH
                && let Some(needed) = count
                    .checked_mul(9)
                    .and_then(|v| v.checked_add(rev.cur_reserve + 16))
                && ((cur0 as usize) - (rev.base as usize)) >= needed
            {
                let mut cur = cur0;
                let ar_packed = unsafe { ht.__bindgen_anon_1.arPacked };
                let mut p = unsafe { ar_packed.add(ht.nNumUsed as usize) };
                let mut ok = true;
                while p != ar_packed {
                    p = unsafe { p.sub(1) };
                    let item = unsafe { &*p };
                    let ity = unsafe { item.u1.v.type_ };
                    if ity == IS_LONG as u8 {
                        let n = (unsafe { item.value.lval } as u64) & 0xFFFF_FFFF;
                        cur = unsafe { put_varint_branchless(cur, n) };
                    } else if ity != IS_UNDEF as u8 {
                        ok = false;
                        break;
                    }
                }
                if ok {
                    cur = unsafe { put_len_varint(cur, count) };
                    cur = unsafe { put_u8(cur, WIRE_UINT) };
                    let body_len = (cur0 as usize) - (cur as usize);
                    cur = unsafe { put_container_len(cur, body_len) };
                    return unsafe { put_short_tag(cur, f.tag_hi, f.tag_len) };
                }
            }
        }
    } else if ty <= IS_NULL as u8 {
        return cur0;
    }
    unsafe { enc_slow_field(cur0, rev, obj_ptr, f) }
}

unsafe fn enc_array_string(
    cur0: *mut u8,
    rev: &mut RevBuf<'_>,
    obj_ptr: *const u8,
    f: &EncodeField,
) -> *mut u8 {
    let zval = unsafe { &*(obj_ptr.add(f.prop_offset as usize) as *const Zval) };
    let ty = unsafe { zval.u1.v.type_ };
    if ty == IS_ARRAY as u8 {
        let ht = unsafe { &*zval.value.arr };
        let flags = unsafe { ht.u.flags };
        if (flags & HASH_FLAG_HAS_EMPTY_IND) == 0 {
            let count = ht.nNumOfElements as usize;
            if count == 0 {
                return cur0;
            }
            if (flags & HASH_FLAG_PACKED) != 0 && rev.cur_depth < MAX_NESTING_DEPTH {
                let base = rev.base;
                let fast_guard = rev.cur_reserve + 96;
                let mut cur = cur0;
                let ar_packed = unsafe { ht.__bindgen_anon_1.arPacked };
                let mut p = unsafe { ar_packed.add(ht.nNumUsed as usize) };
                let mut ok = true;
                while p != ar_packed {
                    p = unsafe { p.sub(1) };
                    let item = unsafe { &*p };
                    let ity = unsafe { item.u1.v.type_ };
                    if ity == IS_STRING as u8 {
                        let zs = unsafe { &*item.value.str_ };
                        let len = zs.len;
                        if len <= 64 && ((cur as usize) - (base as usize)) >= fast_guard {
                            let dst = unsafe { cur.sub(len) };
                            if len == 0
                                || unsafe {
                                    copy_and_check_ascii_le64(
                                        zs.val.as_ptr().cast::<u8>(),
                                        dst,
                                        len,
                                    )
                                }
                            {
                                cur = unsafe { put_u8(dst, ((len as u8) << 1) | 1) };
                                continue;
                            }
                        }
                        ok = false;
                        break;
                    } else if ity != IS_UNDEF as u8 {
                        ok = false;
                        break;
                    }
                }
                if ok {
                    cur = unsafe { put_len_varint(cur, count) };
                    cur = unsafe { put_u8(cur, WIRE_STRING) };
                    let body_len = (cur0 as usize) - (cur as usize);
                    cur = unsafe { put_container_len(cur, body_len) };
                    return unsafe { put_short_tag(cur, f.tag_hi, f.tag_len) };
                }
            }
        }
    } else if ty <= IS_NULL as u8 {
        return cur0;
    }
    unsafe { enc_slow_field(cur0, rev, obj_ptr, f) }
}

unsafe fn enc_array_leaf_submsg(
    cur0: *mut u8,
    rev: &mut RevBuf<'_>,
    obj_ptr: *const u8,
    f: &EncodeField,
) -> *mut u8 {
    let zval = unsafe { &*(obj_ptr.add(f.prop_offset as usize) as *const Zval) };
    let ty = unsafe { zval.u1.v.type_ };
    if ty == IS_ARRAY as u8 {
        let ht = unsafe { &*zval.value.arr };
        let flags = unsafe { ht.u.flags };
        if (flags & HASH_FLAG_HAS_EMPTY_IND) == 0 {
            let count = ht.nNumOfElements as usize;
            if count == 0 {
                return cur0;
            }
            if (flags & HASH_FLAG_PACKED) != 0
                && rev.cur_depth + 2 <= MAX_NESTING_DEPTH
                && let Some(sub_schema) = rev.schema_at(f.aux as usize)
            {
                let base = rev.base;
                let per_elem = sub_schema
                    .max_scalar_reserve
                    .saturating_add(rev.cur_reserve)
                    .saturating_add(32);
                let fast_str_guard = per_elem + 72;
                let mut cur = cur0;
                let ar_packed = unsafe { ht.__bindgen_anon_1.arPacked };
                let mut p = unsafe { ar_packed.add(ht.nNumUsed as usize) };
                let mut ok = true;
                while p != ar_packed {
                    p = unsafe { p.sub(1) };
                    let item = unsafe { &*p };
                    let ity = unsafe { item.u1.v.type_ };
                    if ity == IS_OBJECT as u8 {
                        let sub_obj = unsafe { &*item.value.obj };
                        if !std::ptr::eq(sub_obj.ce as *const _, sub_schema.ce as *const _)
                            || ((cur as usize) - (base as usize)) < per_elem
                        {
                            ok = false;
                            break;
                        }
                        let elem_start = cur;
                        let sub_ptr = sub_obj as *const ZendObject as *const u8;
                        cur = unsafe {
                            encode_leaf_fields_fast(cur, base, sub_ptr, sub_schema, fast_str_guard)
                        };
                        if cur.is_null() {
                            ok = false;
                            break;
                        }
                        let elem_len = (elem_start as usize) - (cur as usize);
                        cur = unsafe { put_container_len(cur, elem_len) };
                    } else if ity != IS_UNDEF as u8 {
                        ok = false;
                        break;
                    }
                }
                if ok {
                    cur = unsafe { put_len_varint(cur, count) };
                    cur = unsafe { put_u8(cur, WIRE_SUB_MSG) };
                    let body_len = (cur0 as usize) - (cur as usize);
                    cur = unsafe { put_container_len(cur, body_len) };
                    return unsafe { put_short_tag(cur, f.tag_hi, f.tag_len) };
                }
            }
        }
    } else if ty <= IS_NULL as u8 {
        return cur0;
    }
    unsafe { enc_slow_field(cur0, rev, obj_ptr, f) }
}

#[cold]
#[inline(never)]
unsafe fn enc_slow_field(
    cur: *mut u8,
    rev: &mut RevBuf<'_>,
    obj_ptr: *const u8,
    f: &EncodeField,
) -> *mut u8 {
    let obj = unsafe { &*(obj_ptr as *const ZendObject) };
    let schema = unsafe { &*rev.cur_schema };
    let fdef = &schema.fields[usize::from(f.field_idx)];
    let depth = rev.cur_depth;
    match encode_field_slow(rev, cur, schema, fdef, obj, depth) {
        Ok(p) => p,
        Err(e) => rev.fail(e),
    }
}

// ============================================================================
// Universal cold fallback for all remaining field types / edge cases
// ============================================================================

#[cold]
#[inline(never)]
fn encode_field_slow(
    rev: &mut RevBuf<'_>,
    mut cur: *mut u8,
    schema: &SchemaDef,
    fdef: &FieldDef,
    obj: &ZendObject,
    depth: usize,
) -> EncResult<*mut u8> {
    let reserve = schema.max_scalar_reserve;
    let (val, ty) = if let Some(offset) = fdef.prop_offset {
        let zval =
            unsafe { &*((obj as *const ZendObject as *const u8).add(offset) as *const Zval) };
        let raw_ty = unsafe { zval.u1.v.type_ };
        if raw_ty <= IS_NULL as u8 {
            return Ok(cur);
        }
        if raw_ty >= IS_REFERENCE as u8 {
            let d = zval.dereference();
            let d_ty = unsafe { d.u1.v.type_ };
            if d_ty <= IS_NULL as u8 {
                return Ok(cur);
            }
            (d, d_ty)
        } else {
            (zval, raw_ty)
        }
    } else {
        match read_dynamic_prop(obj, &fdef.prop)? {
            Some(pair) => pair,
            None => return Ok(cur),
        }
    };

    let check_zero = fdef.omit_empty && !fdef.nullable;

    match fdef.kind {
        FieldKind::SubMsg(sub_id) => {
            if ty != IS_OBJECT as u8 {
                return Err(EncodeErr::ExpectedSubMsg);
            }
            let sub_obj = unsafe { &*val.value.obj };
            rev.cur = cur;
            let end_written = rev.written();
            encode_object_rev(rev, sub_id, sub_obj, depth + 1)?;
            let body_len = rev.written() - end_written;
            rev.ensure(reserve);
            cur = rev.cur;
            cur = unsafe { put_container_len(cur, body_len) };
            cur = unsafe { put_field_tag_bytes(cur, &fdef.tag_bytes, fdef.tag_len) };
        }
        FieldKind::Array(elem_kind) => {
            if ty != IS_ARRAY as u8 {
                return Ok(cur);
            }
            let ht = unsafe { &*val.value.arr };
            let count = ht_count(ht);
            if count == 0 && fdef.omit_empty {
                return Ok(cur);
            }
            if depth + 1 > MAX_NESTING_DEPTH {
                return Err(EncodeErr::NestedDepthExceeded);
            }
            rev.cur = cur;
            let end_written = rev.written();
            encode_array_rev(rev, ht, count, elem_kind, depth + 1)?;
            let body_len = rev.written() - end_written;
            rev.ensure(reserve);
            cur = rev.cur;
            cur = unsafe { put_container_len(cur, body_len) };
            cur = unsafe { put_field_tag_bytes(cur, &fdef.tag_bytes, fdef.tag_len) };
        }
        FieldKind::Map { key, val: val_kind } => {
            if ty != IS_ARRAY as u8 {
                return Ok(cur);
            }
            let ht = unsafe { &*val.value.arr };
            let count = ht_count(ht);
            if count == 0 && fdef.omit_empty {
                return Ok(cur);
            }
            if depth + 1 > MAX_NESTING_DEPTH {
                return Err(EncodeErr::NestedDepthExceeded);
            }
            rev.cur = cur;
            let end_written = rev.written();
            encode_map_rev(rev, ht, count, (key, val_kind), depth + 1)?;
            let body_len = rev.written() - end_written;
            rev.ensure(reserve);
            cur = rev.cur;
            cur = unsafe { put_container_len(cur, body_len) };
            cur = unsafe { put_field_tag_bytes(cur, &fdef.tag_bytes, fdef.tag_len) };
        }
        FieldKind::Scalar(ScalarKind::Bool) => {
            let b = zval_bool_with_ty(val, ty);
            if check_zero && !b {
                return Ok(cur);
            }
            if b {
                cur = unsafe {
                    put_field_tag_bytes(cur, &fdef.bool_true_tag_bytes, fdef.bool_true_tag_len)
                };
            } else {
                cur = unsafe { put_field_tag_bytes(cur, &fdef.tag_bytes, fdef.tag_len) };
            }
        }
        FieldKind::Scalar(ScalarKind::Uint32) => {
            let n = (zval_to_i64_with_ty(val, ty)? as u64) & 0xFFFF_FFFF;
            if check_zero && n == 0 {
                return Ok(cur);
            }
            cur = unsafe { put_varint(cur, n) };
            cur = unsafe { put_field_tag_bytes(cur, &fdef.tag_bytes, fdef.tag_len) };
        }
        FieldKind::Scalar(ScalarKind::Uint64) => {
            let n = zval_to_i64_with_ty(val, ty)? as u64;
            if check_zero && n == 0 {
                return Ok(cur);
            }
            cur = unsafe { put_varint(cur, n) };
            cur = unsafe { put_field_tag_bytes(cur, &fdef.tag_bytes, fdef.tag_len) };
        }
        FieldKind::Scalar(ScalarKind::Sint32) => {
            let n = i64::from(zval_to_i64_with_ty(val, ty)? as i32);
            if check_zero && n == 0 {
                return Ok(cur);
            }
            cur = unsafe { put_varint(cur, encode_zigzag(n)) };
            cur = unsafe { put_field_tag_bytes(cur, &fdef.tag_bytes, fdef.tag_len) };
        }
        FieldKind::Scalar(ScalarKind::Sint64) => {
            let n = zval_to_i64_with_ty(val, ty)?;
            if check_zero && n == 0 {
                return Ok(cur);
            }
            cur = unsafe { put_varint(cur, encode_zigzag(n)) };
            cur = unsafe { put_field_tag_bytes(cur, &fdef.tag_bytes, fdef.tag_len) };
        }
        FieldKind::Scalar(ScalarKind::Fixed32) => {
            let n = zval_to_i64_with_ty(val, ty)? as u32;
            if check_zero && n == 0 {
                return Ok(cur);
            }
            cur = unsafe { put_u32_le(cur, n) };
            cur = unsafe { put_field_tag_bytes(cur, &fdef.tag_bytes, fdef.tag_len) };
        }
        FieldKind::Scalar(ScalarKind::Fixed64) => {
            let n = zval_to_i64_with_ty(val, ty)? as u64;
            if check_zero && n == 0 {
                return Ok(cur);
            }
            cur = unsafe { put_u64_le(cur, n) };
            cur = unsafe { put_field_tag_bytes(cur, &fdef.tag_bytes, fdef.tag_len) };
        }
        FieldKind::Scalar(ScalarKind::Sfixed32) => {
            let n = zval_to_i64_with_ty(val, ty)? as i32;
            if check_zero && n == 0 {
                return Ok(cur);
            }
            cur = unsafe { put_u32_le(cur, n as u32) };
            cur = unsafe { put_field_tag_bytes(cur, &fdef.tag_bytes, fdef.tag_len) };
        }
        FieldKind::Scalar(ScalarKind::Sfixed64) => {
            let n = zval_to_i64_with_ty(val, ty)?;
            if check_zero && n == 0 {
                return Ok(cur);
            }
            cur = unsafe { put_u64_le(cur, n as u64) };
            cur = unsafe { put_field_tag_bytes(cur, &fdef.tag_bytes, fdef.tag_len) };
        }
        FieldKind::Scalar(ScalarKind::Float32) => {
            let bits = (zval_to_f64_with_ty(val, ty)? as f32).to_bits();
            if check_zero && bits == 0 {
                return Ok(cur);
            }
            cur = unsafe { put_u32_le(cur, bits) };
            cur = unsafe { put_field_tag_bytes(cur, &fdef.tag_bytes, fdef.tag_len) };
        }
        FieldKind::Scalar(ScalarKind::Float64) => {
            let bits = zval_to_f64_with_ty(val, ty)?.to_bits();
            if check_zero && bits == 0 {
                return Ok(cur);
            }
            cur = unsafe { put_u64_le(cur, bits) };
            cur = unsafe { put_field_tag_bytes(cur, &fdef.tag_bytes, fdef.tag_len) };
        }
        FieldKind::Scalar(ScalarKind::String) => {
            if ty != IS_STRING as u8 {
                return Err(EncodeErr::ExpectedString);
            }
            let zs = unsafe { &*val.value.str_ };
            let len = zs.len;
            if check_zero && len == 0 {
                return Ok(cur);
            }
            let needed = len.checked_add(reserve).ok_or(EncodeErr::Overflow)?;
            if ((cur as usize) - (rev.base as usize)) < needed {
                cur = rev.grow_from(cur, needed);
            }
            cur = unsafe { put_utf8_ptr(cur, zs.val.as_ptr().cast::<u8>(), len)? };
            cur = unsafe { put_len_varint(cur, len) };
            cur = unsafe { put_field_tag_bytes(cur, &fdef.tag_bytes, fdef.tag_len) };
        }
        FieldKind::Scalar(ScalarKind::Bytes) => {
            if ty != IS_STRING as u8 {
                return Err(EncodeErr::ExpectedBytes);
            }
            let zs = unsafe { &*val.value.str_ };
            let len = zs.len;
            if check_zero && len == 0 {
                return Ok(cur);
            }
            let needed = len.checked_add(reserve).ok_or(EncodeErr::Overflow)?;
            if ((cur as usize) - (rev.base as usize)) < needed {
                cur = rev.grow_from(cur, needed);
            }
            cur = unsafe { put_raw_ptr(cur, zs.val.as_ptr().cast::<u8>(), len) };
            cur = unsafe { put_len_varint(cur, len) };
            cur = unsafe { put_field_tag_bytes(cur, &fdef.tag_bytes, fdef.tag_len) };
        }
    }
    Ok(cur)
}

#[inline(always)]
fn write_scalar_value_rev(rev: &mut RevBuf<'_>, kind: ScalarKind, val: &Zval) -> EncResult {
    let v = fast_deref(val);
    match kind {
        ScalarKind::Uint32 => {
            let n = (zval_to_i64(v)? as u64) & 0xFFFF_FFFF;
            rev.ensure(9);
            rev.cur = unsafe { put_varint(rev.cur, n) };
        }
        ScalarKind::Uint64 => {
            let n = zval_to_i64(v)? as u64;
            rev.ensure(9);
            rev.cur = unsafe { put_varint(rev.cur, n) };
        }
        ScalarKind::Sint32 => {
            let n = i64::from(zval_to_i64(v)? as i32);
            rev.ensure(9);
            rev.cur = unsafe { put_varint(rev.cur, encode_zigzag(n)) };
        }
        ScalarKind::Sint64 => {
            let n = zval_to_i64(v)?;
            rev.ensure(9);
            rev.cur = unsafe { put_varint(rev.cur, encode_zigzag(n)) };
        }
        ScalarKind::Bool => {
            let ty = unsafe { v.u1.v.type_ };
            rev.ensure(1);
            rev.cur = unsafe { put_u8(rev.cur, u8::from(zval_bool_with_ty(v, ty))) };
        }
        ScalarKind::Fixed32 => {
            let n = zval_to_i64(v)? as u32;
            rev.ensure(4);
            rev.cur = unsafe { put_u32_le(rev.cur, n) };
        }
        ScalarKind::Fixed64 => {
            let n = zval_to_i64(v)? as u64;
            rev.ensure(8);
            rev.cur = unsafe { put_u64_le(rev.cur, n) };
        }
        ScalarKind::Sfixed32 => {
            let n = zval_to_i64(v)? as i32;
            rev.ensure(4);
            rev.cur = unsafe { put_u32_le(rev.cur, n as u32) };
        }
        ScalarKind::Sfixed64 => {
            let n = zval_to_i64(v)?;
            rev.ensure(8);
            rev.cur = unsafe { put_u64_le(rev.cur, n as u64) };
        }
        ScalarKind::Float32 => {
            let f = zval_to_f64(v)? as f32;
            rev.ensure(4);
            rev.cur = unsafe { put_u32_le(rev.cur, f.to_bits()) };
        }
        ScalarKind::Float64 => {
            let f = zval_to_f64(v)?;
            rev.ensure(8);
            rev.cur = unsafe { put_u64_le(rev.cur, f.to_bits()) };
        }
        ScalarKind::String => {
            if unsafe { v.u1.v.type_ } != IS_STRING as u8 {
                return Err(EncodeErr::ExpectedString);
            }
            let zs = unsafe { &*v.value.str_ };
            let len = zs.len;
            let needed = len.checked_add(16).ok_or(EncodeErr::Overflow)?;
            rev.ensure(needed);
            let mut cur = rev.cur;
            cur = unsafe { put_utf8_ptr(cur, zs.val.as_ptr().cast::<u8>(), len)? };
            cur = unsafe { put_len_varint(cur, len) };
            rev.cur = cur;
        }
        ScalarKind::Bytes => {
            if unsafe { v.u1.v.type_ } != IS_STRING as u8 {
                return Err(EncodeErr::ExpectedBytes);
            }
            let zs = unsafe { &*v.value.str_ };
            let len = zs.len;
            let needed = len.checked_add(16).ok_or(EncodeErr::Overflow)?;
            rev.ensure(needed);
            let mut cur = rev.cur;
            cur = unsafe { put_raw_ptr(cur, zs.val.as_ptr().cast::<u8>(), len) };
            cur = unsafe { put_len_varint(cur, len) };
            rev.cur = cur;
        }
    }
    Ok(())
}

#[inline(always)]
fn write_elem_rev(rev: &mut RevBuf<'_>, elem: ElemKind, val: &Zval, depth: usize) -> EncResult {
    match elem {
        ElemKind::Scalar(s) => write_scalar_value_rev(rev, s, val),
        ElemKind::SubMsg(sub_id) => {
            let v = fast_deref(val);
            if unsafe { v.u1.v.type_ } != IS_OBJECT as u8 {
                return Err(EncodeErr::ExpectedSubMsg);
            }
            let obj = unsafe { &*v.value.obj };
            let end_written = rev.written();
            encode_object_rev(rev, sub_id, obj, depth + 1)?;
            let body_len = rev.written() - end_written;
            rev.ensure(9);
            rev.cur = unsafe { put_container_len(rev.cur, body_len) };
            Ok(())
        }
    }
}

#[derive(Clone, Copy)]
enum MapKeyRef<'a> {
    Long(i64),
    ZendStr(&'a ZendStr),
}

impl MapKeyRef<'_> {
    #[inline]
    fn as_i64(self) -> EncResult<i64> {
        match self {
            Self::Long(n) => Ok(n),
            Self::ZendStr(zs) => std::str::from_utf8(zs.as_bytes())
                .ok()
                .and_then(|st| st.parse::<i64>().ok())
                .ok_or(EncodeErr::InvalidIntMapKey),
        }
    }

    #[inline]
    fn as_u64(self) -> EncResult<u64> {
        match self {
            Self::Long(n) => Ok(n as u64),
            Self::ZendStr(zs) => std::str::from_utf8(zs.as_bytes())
                .ok()
                .and_then(|st| {
                    st.parse::<u64>()
                        .ok()
                        .or_else(|| st.parse::<i64>().ok().map(|v| v as u64))
                })
                .ok_or(EncodeErr::InvalidUintMapKey),
        }
    }
}

fn write_map_key_rev(rev: &mut RevBuf<'_>, kind: ScalarKind, key: MapKeyRef<'_>) -> EncResult {
    match kind {
        ScalarKind::String => match key {
            MapKeyRef::ZendStr(zs) => {
                let len = zs.len;
                let needed = len.checked_add(16).ok_or(EncodeErr::Overflow)?;
                rev.ensure(needed);
                let dst = unsafe { rev.cur.sub(len) };
                let src = zs.val.as_ptr().cast::<u8>();
                if len > 0
                    && !unsafe { copy_and_check_ascii(src, dst, len) }
                    && std::str::from_utf8(zs.as_bytes()).is_err()
                {
                    return Err(EncodeErr::InvalidUtf8MapKey);
                }
                rev.cur = unsafe { put_len_varint(dst, len) };
            }
            MapKeyRef::Long(n) => {
                let s = n.to_string();
                let bytes = s.as_bytes();
                rev.ensure(bytes.len() + 16);
                let mut cur = rev.cur;
                cur = unsafe { put_raw_ptr(cur, bytes.as_ptr(), bytes.len()) };
                cur = unsafe { put_len_varint(cur, bytes.len()) };
                rev.cur = cur;
            }
        },
        ScalarKind::Bool => {
            let b = match key {
                MapKeyRef::Long(n) => n != 0,
                MapKeyRef::ZendStr(zs) => {
                    let bytes = zs.as_bytes();
                    !bytes.is_empty() && bytes != b"0"
                }
            };
            rev.ensure(1);
            rev.cur = unsafe { put_u8(rev.cur, u8::from(b)) };
        }
        ScalarKind::Uint32 => {
            rev.ensure(9);
            rev.cur = unsafe { put_varint(rev.cur, key.as_u64()? & 0xFFFF_FFFF) };
        }
        ScalarKind::Uint64 => {
            rev.ensure(9);
            rev.cur = unsafe { put_varint(rev.cur, key.as_u64()?) };
        }
        ScalarKind::Fixed32 => {
            rev.ensure(4);
            rev.cur = unsafe { put_u32_le(rev.cur, key.as_u64()? as u32) };
        }
        ScalarKind::Fixed64 => {
            rev.ensure(8);
            rev.cur = unsafe { put_u64_le(rev.cur, key.as_u64()?) };
        }
        _ => {
            let n = key.as_i64()?;
            match kind {
                ScalarKind::Sint32 => {
                    rev.ensure(9);
                    rev.cur = unsafe { put_varint(rev.cur, encode_zigzag(i64::from(n as i32))) };
                }
                ScalarKind::Sint64 => {
                    rev.ensure(9);
                    rev.cur = unsafe { put_varint(rev.cur, encode_zigzag(n)) };
                }
                ScalarKind::Sfixed32 => {
                    rev.ensure(4);
                    rev.cur = unsafe { put_u32_le(rev.cur, (n as i32) as u32) };
                }
                ScalarKind::Sfixed64 => {
                    rev.ensure(8);
                    rev.cur = unsafe { put_u64_le(rev.cur, n as u64) };
                }
                _ => unreachable!(),
            }
        }
    }
    Ok(())
}

#[inline(always)]
fn reserve_array_bytes(rev: &mut RevBuf<'_>, count: usize, per_elem: usize) -> EncResult {
    let needed = count
        .checked_mul(per_elem)
        .and_then(|v| v.checked_add(16))
        .ok_or(EncodeErr::Overflow)?;
    rev.ensure(needed);
    Ok(())
}

#[cold]
#[inline(never)]
fn encode_array_rev(
    rev: &mut RevBuf<'_>,
    ht: &ZendHashTable,
    count: usize,
    elem_kind: ElemKind,
    depth: usize,
) -> EncResult {
    let n_used = ht.nNumUsed as usize;
    let is_packed = (unsafe { ht.u.flags } & HASH_FLAG_PACKED) != 0;

    if count > 0 {
        if is_packed {
            let ar_packed = unsafe { ht.__bindgen_anon_1.arPacked };
            match elem_kind {
                ElemKind::Scalar(ScalarKind::Uint64) => {
                    reserve_array_bytes(rev, count, 9)?;
                    let mut cur = rev.cur;
                    for i in (0..n_used).rev() {
                        let item = unsafe { &*ar_packed.add(i) };
                        let ty = unsafe { item.u1.v.type_ };
                        let n = if ty == IS_LONG as u8 {
                            (unsafe { item.value.lval }) as u64
                        } else if ty == IS_UNDEF as u8 {
                            continue;
                        } else {
                            zval_to_i64(fast_deref(item))? as u64
                        };
                        cur = unsafe { put_varint_branchless(cur, n) };
                    }
                    cur = unsafe { put_len_varint(cur, count) };
                    cur = unsafe { put_u8(cur, elem_kind.wire_type()) };
                    rev.cur = cur;
                    return Ok(());
                }
                ElemKind::Scalar(ScalarKind::Sint32) => {
                    reserve_array_bytes(rev, count, 9)?;
                    let mut cur = rev.cur;
                    for i in (0..n_used).rev() {
                        let item = unsafe { &*ar_packed.add(i) };
                        let ty = unsafe { item.u1.v.type_ };
                        let n = if ty == IS_LONG as u8 {
                            i64::from(unsafe { item.value.lval } as i32)
                        } else if ty == IS_UNDEF as u8 {
                            continue;
                        } else {
                            i64::from(zval_to_i64(fast_deref(item))? as i32)
                        };
                        cur = unsafe { put_varint(cur, encode_zigzag(n)) };
                    }
                    cur = unsafe { put_len_varint(cur, count) };
                    cur = unsafe { put_u8(cur, elem_kind.wire_type()) };
                    rev.cur = cur;
                    return Ok(());
                }
                ElemKind::Scalar(ScalarKind::Sint64) => {
                    reserve_array_bytes(rev, count, 9)?;
                    let mut cur = rev.cur;
                    for i in (0..n_used).rev() {
                        let item = unsafe { &*ar_packed.add(i) };
                        let ty = unsafe { item.u1.v.type_ };
                        let n = if ty == IS_LONG as u8 {
                            unsafe { item.value.lval }
                        } else if ty == IS_UNDEF as u8 {
                            continue;
                        } else {
                            zval_to_i64(fast_deref(item))?
                        };
                        cur = unsafe { put_varint(cur, encode_zigzag(n)) };
                    }
                    cur = unsafe { put_len_varint(cur, count) };
                    cur = unsafe { put_u8(cur, elem_kind.wire_type()) };
                    rev.cur = cur;
                    return Ok(());
                }
                ElemKind::Scalar(ScalarKind::Bool) => {
                    reserve_array_bytes(rev, count, 1)?;
                    let mut cur = rev.cur;
                    for i in (0..n_used).rev() {
                        let item = unsafe { &*ar_packed.add(i) };
                        let ty = unsafe { item.u1.v.type_ };
                        if ty == IS_UNDEF as u8 {
                            continue;
                        }
                        let b = if ty == IS_TRUE as u8 {
                            1u8
                        } else if ty == IS_FALSE as u8 {
                            0u8
                        } else {
                            let v = fast_deref(item);
                            u8::from(zval_bool_with_ty(v, unsafe { v.u1.v.type_ }))
                        };
                        cur = unsafe { put_u8(cur, b) };
                    }
                    cur = unsafe { put_len_varint(cur, count) };
                    cur = unsafe { put_u8(cur, elem_kind.wire_type()) };
                    rev.cur = cur;
                    return Ok(());
                }
                ElemKind::Scalar(ScalarKind::Fixed32 | ScalarKind::Sfixed32) => {
                    reserve_array_bytes(rev, count, 4)?;
                    let mut cur = rev.cur;
                    for i in (0..n_used).rev() {
                        let item = unsafe { &*ar_packed.add(i) };
                        let ty = unsafe { item.u1.v.type_ };
                        let n = if ty == IS_LONG as u8 {
                            (unsafe { item.value.lval }) as u32
                        } else if ty == IS_UNDEF as u8 {
                            continue;
                        } else {
                            zval_to_i64(fast_deref(item))? as u32
                        };
                        cur = unsafe { put_u32_le(cur, n) };
                    }
                    cur = unsafe { put_len_varint(cur, count) };
                    cur = unsafe { put_u8(cur, elem_kind.wire_type()) };
                    rev.cur = cur;
                    return Ok(());
                }
                ElemKind::Scalar(ScalarKind::Fixed64 | ScalarKind::Sfixed64) => {
                    reserve_array_bytes(rev, count, 8)?;
                    let mut cur = rev.cur;
                    for i in (0..n_used).rev() {
                        let item = unsafe { &*ar_packed.add(i) };
                        let ty = unsafe { item.u1.v.type_ };
                        let n = if ty == IS_LONG as u8 {
                            (unsafe { item.value.lval }) as u64
                        } else if ty == IS_UNDEF as u8 {
                            continue;
                        } else {
                            zval_to_i64(fast_deref(item))? as u64
                        };
                        cur = unsafe { put_u64_le(cur, n) };
                    }
                    cur = unsafe { put_len_varint(cur, count) };
                    cur = unsafe { put_u8(cur, elem_kind.wire_type()) };
                    rev.cur = cur;
                    return Ok(());
                }
                ElemKind::Scalar(ScalarKind::Float32) => {
                    reserve_array_bytes(rev, count, 4)?;
                    let mut cur = rev.cur;
                    for i in (0..n_used).rev() {
                        let item = unsafe { &*ar_packed.add(i) };
                        let ty = unsafe { item.u1.v.type_ };
                        let bits = if ty == IS_DOUBLE as u8 {
                            (unsafe { item.value.dval } as f32).to_bits()
                        } else if ty == IS_UNDEF as u8 {
                            continue;
                        } else {
                            (zval_to_f64(fast_deref(item))? as f32).to_bits()
                        };
                        cur = unsafe { put_u32_le(cur, bits) };
                    }
                    cur = unsafe { put_len_varint(cur, count) };
                    cur = unsafe { put_u8(cur, elem_kind.wire_type()) };
                    rev.cur = cur;
                    return Ok(());
                }
                ElemKind::Scalar(ScalarKind::Float64) => {
                    reserve_array_bytes(rev, count, 8)?;
                    let mut cur = rev.cur;
                    for i in (0..n_used).rev() {
                        let item = unsafe { &*ar_packed.add(i) };
                        let ty = unsafe { item.u1.v.type_ };
                        let bits = if ty == IS_DOUBLE as u8 {
                            unsafe { item.value.dval }.to_bits()
                        } else if ty == IS_UNDEF as u8 {
                            continue;
                        } else {
                            zval_to_f64(fast_deref(item))?.to_bits()
                        };
                        cur = unsafe { put_u64_le(cur, bits) };
                    }
                    cur = unsafe { put_len_varint(cur, count) };
                    cur = unsafe { put_u8(cur, elem_kind.wire_type()) };
                    rev.cur = cur;
                    return Ok(());
                }
                _ => {
                    for i in (0..n_used).rev() {
                        let item = unsafe { &*ar_packed.add(i) };
                        if unsafe { item.u1.v.type_ } == IS_UNDEF as u8 {
                            continue;
                        }
                        write_elem_rev(rev, elem_kind, item, depth)?;
                    }
                }
            }
        } else {
            let ar_data = unsafe { ht.__bindgen_anon_1.arData };
            for i in (0..n_used).rev() {
                let bucket = unsafe { &*ar_data.add(i) };
                if unsafe { bucket.val.u1.v.type_ } == IS_UNDEF as u8 {
                    continue;
                }
                write_elem_rev(rev, elem_kind, &bucket.val, depth)?;
            }
        }
    }

    rev.ensure(16);
    let mut cur = rev.cur;
    cur = unsafe { put_len_varint(cur, count) };
    cur = unsafe { put_u8(cur, elem_kind.wire_type()) };
    rev.cur = cur;
    Ok(())
}

#[cold]
#[inline(never)]
fn encode_map_rev(
    rev: &mut RevBuf<'_>,
    ht: &ZendHashTable,
    count: usize,
    kinds: (ScalarKind, ElemKind),
    depth: usize,
) -> EncResult {
    let (key_kind, val_kind) = kinds;
    let n_used = ht.nNumUsed as usize;
    let is_packed = (unsafe { ht.u.flags } & HASH_FLAG_PACKED) != 0;

    if count > 0 {
        if rev.deterministic && count > 1 {
            let mut entries: Vec<(MapKeyRef<'_>, &Zval)> = Vec::with_capacity(count);
            if is_packed {
                let ar_packed = unsafe { ht.__bindgen_anon_1.arPacked };
                for i in 0..n_used {
                    let val = unsafe { &*ar_packed.add(i) };
                    if unsafe { val.u1.v.type_ } == IS_UNDEF as u8 {
                        continue;
                    }
                    entries.push((MapKeyRef::Long(i as i64), val));
                }
            } else {
                let ar_data = unsafe { ht.__bindgen_anon_1.arData };
                for i in 0..n_used {
                    let bucket = unsafe { &*ar_data.add(i) };
                    if unsafe { bucket.val.u1.v.type_ } == IS_UNDEF as u8 {
                        continue;
                    }
                    let k = if bucket.key.is_null() {
                        MapKeyRef::Long(bucket.h as i64)
                    } else {
                        MapKeyRef::ZendStr(unsafe { &*bucket.key })
                    };
                    entries.push((k, &bucket.val));
                }
            }

            match key_kind {
                ScalarKind::String => entries.sort_by(|(a, _), (b, _)| match (a, b) {
                    (MapKeyRef::ZendStr(sa), MapKeyRef::ZendStr(sb)) => {
                        sa.as_bytes().cmp(sb.as_bytes())
                    }
                    (MapKeyRef::ZendStr(sa), MapKeyRef::Long(nb)) => {
                        sa.as_bytes().cmp(nb.to_string().as_bytes())
                    }
                    (MapKeyRef::Long(na), MapKeyRef::ZendStr(sb)) => {
                        na.to_string().as_bytes().cmp(sb.as_bytes())
                    }
                    (MapKeyRef::Long(na), MapKeyRef::Long(nb)) => {
                        na.to_string().as_bytes().cmp(nb.to_string().as_bytes())
                    }
                }),
                ScalarKind::Uint32 | ScalarKind::Fixed32 => {
                    entries.sort_by_key(|(k, _)| k.as_u64().unwrap_or(0) & 0xFFFF_FFFF);
                }
                ScalarKind::Uint64 | ScalarKind::Fixed64 => {
                    entries.sort_by_key(|(k, _)| k.as_u64().unwrap_or(0));
                }
                _ => {
                    entries.sort_by_key(|(k, _)| k.as_i64().unwrap_or(0));
                }
            }

            for (k, v) in entries.into_iter().rev() {
                write_elem_rev(rev, val_kind, v, depth)?;
                write_map_key_rev(rev, key_kind, k)?;
            }
        } else if is_packed {
            let ar_packed = unsafe { ht.__bindgen_anon_1.arPacked };
            for i in (0..n_used).rev() {
                let val = unsafe { &*ar_packed.add(i) };
                if unsafe { val.u1.v.type_ } == IS_UNDEF as u8 {
                    continue;
                }
                write_elem_rev(rev, val_kind, val, depth)?;
                write_map_key_rev(rev, key_kind, MapKeyRef::Long(i as i64))?;
            }
        } else {
            let ar_data = unsafe { ht.__bindgen_anon_1.arData };
            for i in (0..n_used).rev() {
                let bucket = unsafe { &*ar_data.add(i) };
                if unsafe { bucket.val.u1.v.type_ } == IS_UNDEF as u8 {
                    continue;
                }
                let k = if bucket.key.is_null() {
                    MapKeyRef::Long(bucket.h as i64)
                } else {
                    MapKeyRef::ZendStr(unsafe { &*bucket.key })
                };
                write_elem_rev(rev, val_kind, &bucket.val, depth)?;
                write_map_key_rev(rev, key_kind, k)?;
            }
        }
    }

    rev.ensure(16);
    let mut cur = rev.cur;
    cur = unsafe { put_len_varint(cur, count) };
    cur = unsafe { put_u8(cur, val_kind.wire_type()) };
    cur = unsafe { put_u8(cur, key_kind.wire_type()) };
    rev.cur = cur;
    Ok(())
}

fn encode_object_rev(
    rev: &mut RevBuf<'_>,
    schema_id: usize,
    obj: &ZendObject,
    depth: usize,
) -> EncResult {
    if depth > MAX_NESTING_DEPTH {
        return Err(EncodeErr::DepthExceeded);
    }
    let schema = rev.schema_at(schema_id).ok_or(EncodeErr::InvalidSchema)?;
    if !std::ptr::eq(obj.ce as *const _, schema.ce as *const _) {
        return Err(EncodeErr::ClassMismatch);
    }
    let prev_schema = rev.cur_schema;
    let prev_reserve = rev.cur_reserve;
    let prev_depth = rev.cur_depth;
    let need = schema.max_scalar_reserve.saturating_add(prev_reserve);
    rev.ensure(need);
    rev.cur_schema = schema as *const SchemaDef;
    rev.cur_reserve = need;
    rev.cur_depth = depth;
    let obj_ptr = obj as *const ZendObject as *const u8;
    let cur0 = rev.cur;
    let new_cur = unsafe { dispatch_fields_unrolled_12(cur0, rev, obj_ptr, schema) };
    rev.cur_schema = prev_schema;
    rev.cur_reserve = prev_reserve;
    rev.cur_depth = prev_depth;
    if new_cur.is_null() {
        return Err(rev.err);
    }
    rev.cur = new_cur;
    Ok(())
}

#[inline(always)]
fn encode_root_verified(
    schemas: &[SchemaDef],
    schema: &SchemaDef,
    obj: &ZendObject,
    deterministic: bool,
) -> EncResult<ZBox<ZendStr>> {
    let mut stack = [MaybeUninit::<u8>::uninit(); STACK_BUF_SIZE];
    let mut rev = RevBuf::new(&mut stack, schemas, deterministic);
    rev.ensure(schema.max_scalar_reserve);
    rev.cur_schema = schema as *const SchemaDef;
    rev.cur_reserve = schema.max_scalar_reserve;
    let obj_ptr = obj as *const ZendObject as *const u8;
    let cur0 = rev.cur;
    let new_cur = unsafe { dispatch_fields_unrolled_12(cur0, &mut rev, obj_ptr, schema) };
    if new_cur.is_null() {
        return Err(rev.err);
    }
    rev.cur = new_cur;
    Ok(ZendStr::new(rev.as_slice(), false))
}

/// Compact 16-byte outcome returned in two registers (`x0`, `x1`).
pub enum CeEncodeOutcome {
    Encoded(ZBox<ZendStr>),
    Error(EncodeErr),
    NotRegistered,
    Unsupported,
}

#[cold]
#[inline(never)]
fn try_encode_by_ce_slow(obj: &ZendObject, deterministic: bool) -> CeEncodeOutcome {
    let ce_addr = obj.ce as usize;
    with_schemas(|reg| match reg.lookup_by_ce(ce_addr) {
        Some(UNSUPPORTED_SCHEMA) => CeEncodeOutcome::Unsupported,
        Some(schema_id) => {
            let Some(schema) = reg.schemas.get(schema_id) else {
                return CeEncodeOutcome::Error(EncodeErr::InvalidSchema);
            };
            if schema.tree_all_direct_props {
                set_fast_cache(FastCeCache {
                    ce: ce_addr,
                    schema_ptr: schema as *const SchemaDef,
                    schemas_ptr: reg.schemas.as_ptr(),
                    schemas_len: reg.schemas.len(),
                });
            }
            match encode_root_verified(&reg.schemas, schema, obj, deterministic) {
                Ok(zstr) => CeEncodeOutcome::Encoded(zstr),
                Err(err) => CeEncodeOutcome::Error(err),
            }
        }
        None => CeEncodeOutcome::NotRegistered,
    })
}

#[inline(always)]
pub fn try_encode_by_ce(obj: &ZendObject, deterministic: bool) -> CeEncodeOutcome {
    let fc = get_fast_cache();
    if fc.ce == obj.ce as usize && !fc.schema_ptr.is_null() {
        // SAFETY: `FAST_CACHE` is only populated when `tree_all_direct_props` is true
        // (zero PHP callbacks during encode) and is refreshed/invalidated on every
        // `register_schema` and `clear_schemas`.
        let schemas = unsafe { std::slice::from_raw_parts(fc.schemas_ptr, fc.schemas_len) };
        let schema = unsafe { &*fc.schema_ptr };
        return match encode_root_verified(schemas, schema, obj, deterministic) {
            Ok(zstr) => CeEncodeOutcome::Encoded(zstr),
            Err(err) => CeEncodeOutcome::Error(err),
        };
    }
    try_encode_by_ce_slow(obj, deterministic)
}

pub fn encode_with_schema(
    schema_id: i64,
    obj: &ZendObject,
    deterministic: bool,
) -> PhpResult<ZBox<ZendStr>> {
    let schema_id =
        usize::try_from(schema_id).map_err(|_| encode_exception("omnibuf: invalid schema id"))?;
    with_schemas(|reg| {
        let schema = reg.schemas.get(schema_id).ok_or(EncodeErr::InvalidSchema)?;
        if !std::ptr::eq(obj.ce as *const _, schema.ce as *const _) {
            return Err(EncodeErr::ClassMismatch);
        }
        encode_root_verified(&reg.schemas, schema, obj, deterministic)
    })
    .map_err(encode_err_to_php)
}

#[cfg(test)]
mod tests {
    use super::*;
    use omnibuf_core::wire::append_varint;

    #[test]
    fn copy_and_check_ascii_handles_all_lengths_and_high_bit() {
        for len in 0..=128usize {
            let mut src: Vec<u8> = (0..len).map(|i| b'a' + (i % 26) as u8).collect();
            let mut dst = vec![0u8; len];
            assert!(unsafe { copy_and_check_ascii(src.as_ptr(), dst.as_mut_ptr(), len) });
            assert_eq!(src, dst);

            if len > 0 {
                src[len - 1] = 0xC3;
                dst.fill(0);
                assert!(!unsafe { copy_and_check_ascii(src.as_ptr(), dst.as_mut_ptr(), len) });
                assert_eq!(src, dst);
            }
        }
    }

    #[test]
    fn varint_matches_reference_encoder() {
        let values = [
            0u64,
            1,
            42,
            127,
            128,
            850,
            16_383,
            16_384,
            64_512,
            536_870_911,
            536_870_912,
            3_232_235_520,
            9_876_543_210,
            u64::MAX,
        ];
        for v in values {
            let mut expected = Vec::new();
            append_varint(&mut expected, v);
            let mut stack = [MaybeUninit::<u8>::uninit(); STACK_BUF_SIZE];
            let mut rev = RevBuf::new(&mut stack, &[], false);
            rev.cur = unsafe { put_varint(rev.cur, v) };
            assert_eq!(rev.as_slice(), expected.as_slice(), "mismatch for {v}");
        }
    }

    #[test]
    fn rev_buf_spills_from_stack_to_heap_cleanly() {
        let mut stack = [MaybeUninit::<u8>::uninit(); STACK_BUF_SIZE];
        let mut rev = RevBuf::new(&mut stack, &[], false);
        let chunk = vec![0x42u8; 5000];
        rev.ensure(chunk.len() + 16);
        let mut cur = rev.cur;
        cur = unsafe { put_raw_ptr(cur, chunk.as_ptr(), chunk.len()) };
        cur = unsafe { put_u32_le(cur, 0xDEAD_BEEF) };
        rev.cur = cur;
        assert_eq!(rev.written(), 5004);
        assert_eq!(&rev.as_slice()[..4], &0xDEAD_BEEFu32.to_le_bytes());
        assert!(rev.as_slice()[4..].iter().all(|&b| b == 0x42));
    }
}
