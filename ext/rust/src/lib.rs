mod decode;
mod encode;
mod opaque;
mod schema;

use std::ptr;
use std::sync::Mutex;

use ext_php_rs::args::{Arg, ArgInfoTables};
use ext_php_rs::binary_slice::BinarySlice;
use ext_php_rs::boxed::ZBox;
use ext_php_rs::builders::{ClassBuilder, FunctionBuilder};
use ext_php_rs::convert::IntoZval;
use ext_php_rs::error::Result as ExtPhpResult;
use ext_php_rs::ffi::{
    GC_IMMUTABLE, IS_FALSE, IS_LONG, IS_NULL, IS_OBJECT, IS_STRING, IS_TRUE,
    zend_call_known_function, zend_function, zend_hash_str_find_ptr_lc,
    zend_wrong_parameters_count_error,
};
use ext_php_rs::flags::{ClassFlags, DataType, MethodFlags, ZvalTypeFlags};
use ext_php_rs::prelude::*;
use ext_php_rs::types::{ZendHashTable, ZendObject, ZendStr, Zval};
use ext_php_rs::zend::{ClassEntry, ExecuteData, ExecutorGlobals};
use ext_php_rs::zend_fastcall;
use omnibuf_core::decode_blind_json;

use crate::encode::{CeEncodeOutcome, encode_err_to_php};

struct SendArgInfo(#[allow(dead_code)] ArgInfoTables);

// SAFETY: `ArgInfoTables` holds read-only Zend `zend_internal_arg_info` metadata
// parked for the process lifetime after MINIT registration.
unsafe impl Send for SendArgInfo {}

static NATIVE_MESSAGE_ARG_INFO: Mutex<Option<SendArgInfo>> = Mutex::new(None);

/// Zero-intermediate-copy binary string return value backed directly by a Zend string.
pub struct RawZendBytes(pub ZBox<ZendStr>);

impl IntoZval for RawZendBytes {
    const TYPE: DataType = DataType::String;
    const NULLABLE: bool = false;

    #[inline]
    fn set_zval(self, zv: &mut Zval, _persistent: bool) -> ExtPhpResult<()> {
        zv.set_zend_string(self.0);
        Ok(())
    }
}

pub(crate) fn encode_exception(msg: &str) -> PhpException {
    if let Some(ce) = ClassEntry::try_find("OmniBuf\\Exception\\EncodeException") {
        PhpException::new(msg.to_string(), 0, ce)
    } else {
        PhpException::from_message(msg.to_string())
    }
}

pub(crate) fn decode_exception(msg: &str) -> PhpException {
    if let Some(ce) = ClassEntry::try_find("OmniBuf\\Exception\\DecodeException") {
        PhpException::new(msg.to_string(), 0, ce)
    } else {
        PhpException::from_message(msg.to_string())
    }
}

#[inline(always)]
fn arg_to_bool(zv: &Zval) -> bool {
    let v = zv.dereference();
    let ty = u32::from(unsafe { v.u1.v.type_ });
    if ty == IS_TRUE {
        true
    } else if ty == IS_FALSE {
        false
    } else {
        v.bool().unwrap_or(false)
    }
}

#[cold]
#[inline(never)]
fn parse_marshal_args(ex: &ExecuteData, num_args: u32) -> Result<(bool, bool), ()> {
    if num_args > 2 {
        unsafe { zend_wrong_parameters_count_error(0, 2) };
        return Err(());
    }
    let deterministic = match unsafe { ex.zend_call_arg(0) } {
        Some(zv) => arg_to_bool(zv),
        None => false,
    };
    let self_describing = if num_args >= 2 {
        match unsafe { ex.zend_call_arg(1) } {
            Some(zv) => arg_to_bool(zv),
            None => false,
        }
    } else {
        false
    };
    Ok((deterministic, self_describing))
}

#[cold]
#[inline(never)]
fn call_pure_marshal_fallback(
    this_obj: &mut ZendObject,
    deterministic: bool,
    self_describing: bool,
    retval: &mut Zval,
) {
    let Some(encoder_ce) = ClassEntry::try_find("OmniBuf\\Encoder") else {
        encode_exception("omnibuf: OmniBuf\\Encoder class not found").throw();
        return;
    };
    let func_ptr = unsafe {
        zend_hash_str_find_ptr_lc(
            &raw const encoder_ce.function_table,
            c"marshalmessage".as_ptr(),
            "marshalmessage".len(),
        )
        .cast::<zend_function>()
    };
    if func_ptr.is_null() {
        encode_exception("omnibuf: OmniBuf\\Encoder::marshalMessage method not found").throw();
        return;
    }

    let mut params = [Zval::new(), Zval::new(), Zval::new()];
    params[0].set_object(this_obj);
    params[1].set_bool(deterministic);
    params[2].set_bool(self_describing);

    unsafe {
        zend_call_known_function(
            func_ptr,
            ptr::null_mut(),
            ptr::from_ref(encoder_ce).cast_mut(),
            retval,
            3,
            params.as_mut_ptr(),
            ptr::null_mut(),
        );
    }
}

#[cold]
#[inline(never)]
fn native_marshal_omnibuf_cold(
    this_obj: &mut ZendObject,
    deterministic: bool,
    self_describing: bool,
    try_register: bool,
    retval: &mut Zval,
) {
    if !self_describing && try_register {
        let ce_ptr = this_obj.ce;
        // SAFETY: `this_obj.ce` is a valid ClassEntry for any live PHP object.
        let ce = unsafe { &*ce_ptr };
        let func_ptr = unsafe {
            zend_hash_str_find_ptr_lc(
                &raw const ce.function_table,
                c"nativeschemaid".as_ptr(),
                "nativeschemaid".len(),
            )
            .cast::<zend_function>()
        };
        if !func_ptr.is_null() {
            let mut id_ret = Zval::new();
            unsafe {
                zend_call_known_function(
                    func_ptr,
                    ptr::null_mut(),
                    ce_ptr,
                    &raw mut id_ret,
                    0,
                    ptr::null_mut(),
                    ptr::null_mut(),
                );
            }
            if ExecutorGlobals::has_exception() {
                return;
            }
            if let Some(id) = id_ret.long()
                && id >= 0
            {
                match encode::encode_with_schema(id, this_obj, deterministic) {
                    Ok(zstr) => retval.set_zend_string(zstr),
                    Err(exc) => exc.throw(),
                }
                return;
            }
        }
        schema::mark_ce_unsupported(ce_ptr as usize);
    }
    call_pure_marshal_fallback(this_obj, deterministic, self_describing, retval);
}

#[inline(always)]
fn write_fresh_retval_zstr(retval: &mut Zval, zstr: ZBox<ZendStr>) {
    debug_assert_eq!(unsafe { retval.u1.v.type_ }, IS_NULL as u8);
    let raw = zstr.into_raw();
    let is_immutable = (unsafe { (*raw).gc.u.type_info } & GC_IMMUTABLE) != 0;
    retval.value.str_ = raw;
    retval.u1.type_info = if is_immutable {
        IS_STRING
    } else {
        ZvalTypeFlags::StringEx.bits()
    };
}

zend_fastcall! {
    extern fn native_marshal_omnibuf(ex: &mut ExecuteData, retval: &mut Zval) {
        // SAFETY: `ex.This` holds the receiver zval and call argument count.
        if unsafe { ex.This.u1.v.type_ } != IS_OBJECT as u8 {
            encode_exception("omnibuf: marshalOmnibuf called without object context").throw();
            return;
        }
        let this_obj = unsafe { &mut *ex.This.value.obj };
        let num_args = unsafe { ex.This.u2.num_args };

        let (deterministic, self_describing) = if num_args == 0 {
            (false, false)
        } else {
            match parse_marshal_args(ex, num_args) {
                Ok(pair) => pair,
                Err(()) => return,
            }
        };

        if !self_describing {
            match encode::try_encode_by_ce(this_obj, deterministic) {
                CeEncodeOutcome::Encoded(zstr) => {
                    write_fresh_retval_zstr(retval, zstr);
                    return;
                }
                CeEncodeOutcome::Error(err) => {
                    encode_err_to_php(err).throw();
                    return;
                }
                CeEncodeOutcome::NotRegistered => {
                    native_marshal_omnibuf_cold(this_obj, deterministic, false, true, retval);
                    return;
                }
                CeEncodeOutcome::Unsupported => {
                    native_marshal_omnibuf_cold(this_obj, deterministic, false, false, retval);
                    return;
                }
            }
        }

        native_marshal_omnibuf_cold(this_obj, deterministic, true, false, retval);
    }
}

zend_fastcall! {
    extern fn fast_native_encode(ex: &mut ExecuteData, retval: &mut Zval) {
        let num_args = unsafe { ex.This.u2.num_args };
        if !(2..=3).contains(&num_args) {
            unsafe { zend_wrong_parameters_count_error(2, 3) };
            return;
        }
        let Some(arg0) = (unsafe { ex.zend_call_arg(0) }) else {
            encode_exception("omnibuf: missing schemaId argument").throw();
            return;
        };
        let v0 = arg0.dereference();
        if unsafe { v0.u1.v.type_ } != IS_LONG as u8 {
            encode_exception("omnibuf: schemaId must be an integer").throw();
            return;
        }
        let schema_id = unsafe { v0.value.lval };

        let Some(arg1) = (unsafe { ex.zend_call_arg(1) }) else {
            encode_exception("omnibuf: missing object argument").throw();
            return;
        };
        let v1 = arg1.dereference();
        if unsafe { v1.u1.v.type_ } != IS_OBJECT as u8 {
            encode_exception("omnibuf: second argument must be an object").throw();
            return;
        }
        let obj = unsafe { &*v1.value.obj };

        let deterministic = if num_args == 3 {
            match unsafe { ex.zend_call_arg(2) } {
                Some(zv) => arg_to_bool(zv),
                None => false,
            }
        } else {
            false
        };

        match encode::encode_with_schema(schema_id, obj, deterministic) {
            Ok(zstr) => write_fresh_retval_zstr(retval, zstr),
            Err(exc) => exc.throw(),
        }
    }
}

#[inline(always)]
fn write_fresh_retval_obj(retval: &mut Zval, obj: ZBox<ZendObject>) {
    debug_assert_eq!(unsafe { retval.u1.v.type_ }, IS_NULL as u8);
    retval.value.obj = obj.into_raw();
    retval.u1.type_info = ZvalTypeFlags::ObjectEx.bits();
}

zend_fastcall! {
    extern fn fast_native_decode(ex: &mut ExecuteData, retval: &mut Zval) {
        let num_args = unsafe { ex.This.u2.num_args };
        if !(2..=4).contains(&num_args) {
            unsafe { zend_wrong_parameters_count_error(2, 4) };
            return;
        }
        let Some(arg0) = (unsafe { ex.zend_call_arg(0) }) else {
            decode_exception("omnibuf: missing schemaId argument").throw();
            return;
        };
        let v0 = arg0.dereference();
        if unsafe { v0.u1.v.type_ } != IS_LONG as u8 {
            decode_exception("omnibuf: schemaId must be an integer").throw();
            return;
        }
        let schema_id = unsafe { v0.value.lval };

        let Some(arg1) = (unsafe { ex.zend_call_arg(1) }) else {
            decode_exception("omnibuf: missing raw argument").throw();
            return;
        };
        let v1 = arg1.dereference();
        if unsafe { v1.u1.v.type_ } != IS_STRING as u8 {
            decode_exception("omnibuf: second argument must be a string").throw();
            return;
        }
        let raw_zstr = unsafe { &*v1.value.str_ };
        let raw = unsafe {
            std::slice::from_raw_parts(raw_zstr.val.as_ptr() as *const u8, raw_zstr.len)
        };

        let max_depth = if num_args >= 3 {
            match unsafe { ex.zend_call_arg(2) } {
                Some(zv) => {
                    let v = zv.dereference();
                    let ty = unsafe { v.u1.v.type_ };
                    if ty == IS_LONG as u8 {
                        unsafe { v.value.lval }
                    } else if ty == IS_NULL as u8 {
                        32
                    } else {
                        decode_exception("omnibuf: maxDepth must be an integer").throw();
                        return;
                    }
                }
                None => 32,
            }
        } else {
            32
        };

        let max_elements = if num_args >= 4 {
            match unsafe { ex.zend_call_arg(3) } {
                Some(zv) => {
                    let v = zv.dereference();
                    let ty = unsafe { v.u1.v.type_ };
                    if ty == IS_LONG as u8 {
                        unsafe { v.value.lval }
                    } else if ty == IS_NULL as u8 {
                        1_000_000
                    } else {
                        decode_exception("omnibuf: maxElements must be an integer").throw();
                        return;
                    }
                }
                None => 1_000_000,
            }
        } else {
            1_000_000
        };

        match decode::decode_with_schema(schema_id, raw, max_depth, max_elements) {
            Ok(obj) => write_fresh_retval_obj(retval, obj),
            Err(exc) => exc.throw(),
        }
    }
}

#[php_function]
pub fn omnibuf_native_register_schema(
    class_name: String,
    fields: &ZendHashTable,
) -> PhpResult<i64> {
    schema::register_schema(class_name, fields)
}

#[php_function]
pub fn omnibuf_native_opaque_locate_last(
    raw: BinarySlice<'_, u8>,
    start: i64,
    end: i64,
    field_num: i64,
    expected_wt: i64,
) -> PhpResult<Option<Vec<i64>>> {
    opaque::locate_last(raw.as_ref(), start, end, field_num, expected_wt)
}

#[php_function]
pub fn omnibuf_native_opaque_get_string(
    raw: BinarySlice<'_, u8>,
    start: i64,
    end: i64,
    field_num: i64,
) -> PhpResult<RawZendBytes> {
    opaque::get_string(raw.as_ref(), start, end, field_num).map(RawZendBytes)
}

#[php_function]
#[php(name = "omnibuf_native_opaque_get_uint64")]
pub fn omnibuf_native_opaque_get_uint64(
    raw: BinarySlice<'_, u8>,
    start: i64,
    end: i64,
    field_num: i64,
) -> PhpResult<i64> {
    opaque::get_uint64(raw.as_ref(), start, end, field_num)
}

#[php_function]
pub fn omnibuf_native_opaque_get_submsg_slice(
    raw: BinarySlice<'_, u8>,
    start: i64,
    end: i64,
    field_num: i64,
) -> PhpResult<Option<RawZendBytes>> {
    opaque::get_submsg_slice(raw.as_ref(), start, end, field_num).map(|opt| opt.map(RawZendBytes))
}

#[php_function]
pub fn omnibuf_native_opaque_splice(
    prefix: BinarySlice<'_, u8>,
    raw: BinarySlice<'_, u8>,
    dirty: &ZendHashTable,
) -> PhpResult<RawZendBytes> {
    opaque::splice(prefix.as_ref(), raw.as_ref(), dirty).map(RawZendBytes)
}

#[php_function]
pub fn omnibuf_native_decode_blind_json(raw: BinarySlice<'_, u8>) -> PhpResult<String> {
    decode_blind_json(raw.as_ref()).map_err(|err| match err {
        omnibuf_core::Error::Serialize(msg) => encode_exception(&msg),
        other => decode_exception(&other.to_string()),
    })
}

unsafe extern "C" fn minit(_type: i32, _module_number: i32) -> i32 {
    let marshal_method = FunctionBuilder::new("marshalOmnibuf", native_marshal_omnibuf)
        .arg(Arg::new("deterministic", DataType::Bool).default("false"))
        .arg(Arg::new("selfDescribing", DataType::Bool).default("false"))
        .required_args(0)
        .returns(DataType::String, false, false);

    let res = ClassBuilder::new("OmniBuf\\Internal\\NativeMessage")
        .flags(ClassFlags::Abstract)
        .method(marshal_method, MethodFlags::Public)
        .registration(|_ce, arg_info| {
            if let Ok(mut slot) = NATIVE_MESSAGE_ARG_INFO.lock() {
                *slot = Some(SendArgInfo(arg_info));
            }
        })
        .register();

    match res {
        Ok(()) => 0,
        Err(_) => -1,
    }
}

unsafe extern "C" fn rshutdown(_type: i32, _module_number: i32) -> i32 {
    schema::clear_schemas();
    opaque::reset_splice_buf();
    0
}

#[php_module]
pub fn get_module(module: ModuleBuilder) -> ModuleBuilder {
    let native_encode_fn = FunctionBuilder::new("omnibuf_native_encode", fast_native_encode)
        .arg(Arg::new("schemaId", DataType::Long))
        .arg(Arg::new("obj", DataType::Object("".into())))
        .arg(Arg::new("deterministic", DataType::Bool).default("false"))
        .required_args(2)
        .returns(DataType::String, false, false);

    let native_decode_fn = FunctionBuilder::new("omnibuf_native_decode", fast_native_decode)
        .arg(Arg::new("schemaId", DataType::Long))
        .arg(Arg::new("raw", DataType::String))
        .arg(Arg::new("maxDepth", DataType::Long).allow_null().default("null"))
        .arg(Arg::new("maxElements", DataType::Long).allow_null().default("null"))
        .required_args(2)
        .returns(DataType::Object("".into()), false, false);

    module
        .startup_function(minit)
        .request_shutdown_function(rshutdown)
        .function(wrap_function!(omnibuf_native_register_schema))
        .function(native_encode_fn)
        .function(native_decode_fn)
        .function(wrap_function!(omnibuf_native_opaque_locate_last))
        .function(wrap_function!(omnibuf_native_opaque_get_string))
        .function(wrap_function!(omnibuf_native_opaque_get_uint64))
        .function(wrap_function!(omnibuf_native_opaque_get_submsg_slice))
        .function(wrap_function!(omnibuf_native_opaque_splice))
        .function(wrap_function!(omnibuf_native_decode_blind_json))
}
