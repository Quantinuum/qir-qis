use ::std::hash::BuildHasher;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::convert::Into;
use std::error::Error;

use inkwell::AddressSpace;
use inkwell::attributes::{Attribute, AttributeLoc};
use inkwell::basic_block::BasicBlock;
use inkwell::builder::Builder;
use inkwell::context::Context;
use inkwell::module::{Linkage, Module};
use inkwell::types::{AnyTypeEnum, FunctionType};
use inkwell::values::{
    AnyValue, ArrayValue, AsValueRef, BasicValue, BasicValueEnum, CallSiteValue, FunctionValue,
    GlobalValue, InstructionOpcode, InstructionValue, PointerValue,
};
use llvm_sys::core::{
    LLVMGetAsString, LLVMGetNumOperands, LLVMGetOperand, LLVMGetValueName2, LLVMIsAGlobalVariable,
    LLVMIsConstantString,
};
use llvm_sys::{
    LLVMAttributeFunctionIndex,
    core::{LLVMGetAttributeCountAtIndex, LLVMGetAttributesAtIndex, LLVMIsStringAttribute},
    prelude::LLVMAttributeRef,
};
use phf::phf_set;

use crate::{MAX_STATIC_QUBITS, MAX_STATIC_RESULTS, decode_llvm_c_string};

pub const INIT_QARRAY_FN: &str = "qir_qis.init_qubit";
pub const LOAD_QUBIT_FN: &str = "qir_qis.load_qubit";
pub const ENTRY_ATTRIBUTE_KEYS: [&str; 5] = [
    "entry_point",
    "qir_profiles",
    "output_labeling_schema",
    "required_num_qubits",
    "required_num_results",
];
const EXIT_CODE: u64 = 1001;
const RESULT_TAG: &str = "USER";

// Compile-time perfect hash set for O(1) reserved name lookup.
// Using phf::Set provides constant-time lookup without runtime overhead.
// See validate_passthrough_name() below for usage.
pub(crate) static RESERVED_PASSTHROUGH_EXACT_NAMES: phf::Set<&'static str> = phf_set! {
    "qmain",
    "setup",
    "teardown",
    "qis_qs",
    "e_qalloc_fail",
    "e_load_qubit_oob",
    "panic",
    "print_int",
    "print_bool",
    "print_float",
    "print_bool_arr",
    "heap_alloc",
    "heap_free",
    "get_current_shot",
    "random_seed",
    "random_int",
    "random_float",
    "random_rng",
    "random_advance",
};

pub(crate) fn validate_passthrough_name(name: &str) -> Result<(), String> {
    if RESERVED_PASSTHROUGH_EXACT_NAMES.contains(name)
        || name.starts_with("qir_qis.")
        || name.starts_with("res_")
    {
        return Err(format!(
            "Pass-through function `{name}` uses a reserved converter output name"
        ));
    }
    Ok(())
}

/// Validate that a static qubit ID is within the module's zero-based range.
///
/// # Errors
/// Returns an error when the encoded qubit ID falls outside the module's
/// declared static qubit range.
pub fn checked_qubit_index(qubit_idx: u64, required_num_qubits: u32) -> Result<u64, String> {
    let required_num_qubits = u64::from(required_num_qubits);
    if qubit_idx < required_num_qubits {
        Ok(qubit_idx)
    } else {
        Err(format!(
            "Qubit index {qubit_idx} exceeds required_num_qubits ({required_num_qubits})"
        ))
    }
}

/// Checks if the given type is an i8 array type.
fn is_i8_array_type(ty: AnyTypeEnum) -> bool {
    ty.is_array_type()
        && matches!(
            ty.into_array_type().get_element_type(),
            inkwell::types::BasicTypeEnum::IntType(int) if int.get_bit_width() == 8
        )
}

/// Processes a global variable by replacing its initializer with a
/// length- and "USER:RESULT:" prefixed string. It also creates a new global
/// variable with a "res_" prefixed name.
fn translate_global<'ctx>(
    context: &'ctx Context,
    module: &Module<'ctx>,
    old_global: GlobalValue,
    global_mapping: &mut HashMap<String, GlobalValue<'ctx>>,
    empty_tag_counter: &mut usize,
) -> Result<(), String> {
    // 1. Extract original string
    let label = get_string_label(old_global)?;

    // 2. Create new string with prefix
    let old_global_name = old_global
        .get_name()
        .to_str()
        .map_err(|e| format!("Invalid UTF-8 in global name: {e}"))?
        .to_string();
    let old_global_key = if old_global_name.is_empty() {
        label.clone()
    } else {
        old_global_name.clone()
    };
    let empty_tag_index = if label.is_empty() {
        let idx = *empty_tag_counter;
        *empty_tag_counter = empty_tag_counter.saturating_add(1);
        Some(idx)
    } else {
        None
    };
    let (new_const, new_name) =
        build_result_global(context, &label, &old_global_name, "RESULT", empty_tag_index)?;
    let new_global = module.add_global(new_const.get_type(), None, &new_name);
    new_global.set_initializer(&new_const);
    new_global.set_linkage(Linkage::Private);
    new_global.set_constant(true);

    global_mapping.insert(old_global_key, new_global);
    Ok(())
}

/// Extracts the string label from a global variable's initializer.
///
/// # Errors
/// Returns an error if the global variable has no initializer or if the initializer is not a constant string.
pub fn get_string_label(old_global: GlobalValue<'_>) -> Result<String, String> {
    let init = old_global
        .get_initializer()
        .ok_or("Global has no initializer")?;
    if let BasicValueEnum::ArrayValue(array) = init
        && is_i8_array_type(array.get_type().into())
    {
        // Reject empty arrays before LLVM string extraction, whose treatment of
        // zero-length initializers differs between LLVM builds.
        if array.get_type().is_empty() {
            return Err("Global string initializer must contain at least one byte".into());
        }
        if array.is_null() {
            return Ok(String::new());
        }
    }
    let init_ref = init.as_value_ref();
    let is_const_str = unsafe { LLVMIsConstantString(init_ref) } != 0;
    if !is_const_str {
        return Err("Global initializer is not a constant string".to_string());
    }

    let mut len: usize = 0;
    let ptr = unsafe { LLVMGetAsString(init_ref, &raw mut len) };
    if ptr.is_null() {
        return Err("LLVMGetAsString returned null pointer".to_string());
    }

    let raw = unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), len) };
    let until_nul = raw.split(|b| *b == 0).next().unwrap_or(raw);
    String::from_utf8(until_nul.to_vec())
        .map_err(|e| format!("Invalid UTF-8 in global initializer: {e}"))
}

/// Constructs a new global string constant and name for a classical result.
///
/// Prepends the "TAG:" and "TYPE:" to the original string, adds a length prefix,
/// and returns the new LLVM constant and the new global variable name.
///
/// # Errors
/// Returns an error if the length of the new string exceeds 255 bytes.
pub fn build_result_global<'a>(
    context: &'a Context,
    label: &str,
    _old_name: &str,
    ty: &str,
    empty_tag_index: Option<usize>,
) -> Result<(ArrayValue<'a>, String), String> {
    let new_cl_str_bytes = create_cl_str(RESULT_TAG, ty, label)?;
    let new_const = context.const_string(&new_cl_str_bytes, false);

    let new_name = if label.is_empty() {
        empty_tag_index.map_or_else(
            || "res_empty_tag".to_string(),
            |idx| format!("res_empty_tag.{idx}"),
        )
    } else {
        format!("res_{}", sanitize_label_for_global_name(label))
    };
    Ok((new_const, new_name))
}

fn sanitize_label_for_global_name(label: &str) -> String {
    label
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '_' {
                ch
            } else {
                '_'
            }
        })
        .collect()
}

/// Creates a CL string in the format "TAG:TYPE:LABEL" with a length prefix.
fn create_cl_str(tag: &str, ty: &str, label: &str) -> Result<Vec<u8>, String> {
    let new_str = format!("{tag}:{ty}:{label}");
    let new_bytes = new_str.as_bytes();
    let new_len = new_bytes.len();
    if new_len >= 256 {
        return Err(format!("Constant string too long: {new_len} >= 256"));
    }
    let new_cl_str_bytes = [
        &[u8::try_from(new_len)
            .map_err(|_err| format!("Failed to convert length {new_len} to u8"))?],
        new_bytes,
    ]
    .concat();
    Ok(new_cl_str_bytes)
}

/// Converts global variables in the module to the QIS format.
///
/// # Errors
/// Returns an error if the conversion fails.
pub fn convert_globals<'ctx>(
    context: &'ctx Context,
    module: &Module<'ctx>,
) -> Result<HashMap<String, GlobalValue<'ctx>>, String> {
    // Collect globals matching the pattern
    let old_globals: Vec<_> = module
        .get_globals()
        .filter(|g| {
            (g.get_linkage() == Linkage::Internal || g.get_linkage() == Linkage::Private)
                && g.is_constant()
                && is_i8_array_type(g.get_value_type())
        })
        .collect();

    let mut global_mapping: HashMap<String, GlobalValue> = HashMap::new();
    let mut empty_tag_counter: usize = 0;
    for old_global in old_globals {
        translate_global(
            context,
            module,
            old_global,
            &mut global_mapping,
            &mut empty_tag_counter,
        )?;
    }
    Ok(global_mapping)
}

/// Finds the entry function in the module.
/// The entry function is identified by the presence of the `entry_point` attribute.
///
/// # Errors
/// Returns an error if no entry function is found.
pub fn find_entry_function<'a>(module: &Module<'a>) -> Result<FunctionValue<'a>, String> {
    for function in module.get_functions() {
        if function
            .get_string_attribute(AttributeLoc::Function, "entry_point")
            .is_some()
        {
            return Ok(function);
        }
    }
    Err("No entry function found".to_string())
}

/// Retrieves all string attributes from a function.
#[must_use]
pub fn get_string_attrs(function: FunctionValue) -> Vec<Attribute> {
    let count = usize::try_from(unsafe {
        LLVMGetAttributeCountAtIndex(function.as_value_ref(), LLVMAttributeFunctionIndex)
    })
    .unwrap_or(0);
    if count == 0 {
        return Vec::new();
    }

    let mut attrs: Vec<LLVMAttributeRef> = vec![std::ptr::null_mut(); count];
    unsafe {
        LLVMGetAttributesAtIndex(
            function.as_value_ref(),
            LLVMAttributeFunctionIndex,
            attrs.as_mut_ptr(),
        );
    }

    attrs
        .iter()
        .copied()
        .filter(|attr| !attr.is_null())
        .filter(|attr| unsafe { LLVMIsStringAttribute(*attr) } != 0)
        .map(|attr| unsafe { Attribute::new(attr) })
        .collect()
}

/// Extracts the `required_num_qubits` attribute from a function.
///
/// # Returns
/// `Some(num_qubits)` if the attribute exists and can be parsed as a `u32`, otherwise `None`.
#[must_use]
pub fn get_required_num_qubits(function: FunctionValue) -> Option<u32> {
    function
        .get_string_attribute(AttributeLoc::Function, "required_num_qubits")
        .and_then(|attr| {
            decode_llvm_c_string(attr.get_string_value())?
                .parse::<u32>()
                .ok()
        })
}

/// Extracts and validates the `required_num_qubits` attribute from a function.
///
/// # Errors
/// Returns an error when the attribute is missing or cannot be parsed as `u32`.
pub fn get_required_num_qubits_strict(function: FunctionValue) -> Result<u32, String> {
    let attr = function
        .get_string_attribute(AttributeLoc::Function, "required_num_qubits")
        .ok_or("Missing required_num_qubits attribute")?;
    let raw = decode_llvm_c_string(attr.get_string_value())
        .ok_or_else(|| "Invalid required_num_qubits attribute (not UTF-8)".to_string())?;
    let required_num_qubits = raw
        .parse::<u32>()
        .map_err(|_err| format!("Invalid required_num_qubits attribute value: {raw}"))?;
    if required_num_qubits > MAX_STATIC_QUBITS {
        return Err(format!(
            "required_num_qubits value {required_num_qubits} exceeds compiler limit {MAX_STATIC_QUBITS}"
        ));
    }
    Ok(required_num_qubits)
}

/// Creates a global array of qubits and initializes them using `___qalloc` calls.
/// The array is filled with qubit handles, and each qubit is reset using `___reset`.
///
/// # Returns
/// A pointer to the global qubit array.
/// # Errors
/// Returns an error if the creation fails.
pub fn create_qubit_array<'ctx>(
    ctx: &'ctx Context,
    module: &Module<'ctx>,
    entry_fn: FunctionValue,
) -> Result<PointerValue<'ctx>, String> {
    // 1. Extract `required_num_qubits` from function attributes
    let num_qubits = get_required_num_qubits_strict(entry_fn)?;

    // 2. Create a global static array with dummy initializer
    let i64_type = ctx.i64_type();
    let array_type = i64_type.array_type(num_qubits);
    let dummy_init = i64_type.const_array(&vec![i64_type.const_zero(); num_qubits as usize]);
    let global_qubits = module.add_global(array_type, None, "qis_qs");
    global_qubits.set_initializer(&dummy_init);
    global_qubits.set_linkage(Linkage::Private);
    global_qubits.set_constant(false);

    // 3. Fill the global array with qalloc calls in the entry block
    let builder = ctx.create_builder();
    let entry_block = entry_fn
        .get_first_basic_block()
        .ok_or("Entry function has no basic blocks")?;
    builder.position_before(
        &entry_block
            .get_first_instruction()
            .ok_or("Entry block has no instructions")?,
    );

    let global_ptr = global_qubits.as_pointer_value();
    let init_qbits_fn = add_init_qubit_fn(ctx, module, global_ptr, array_type).and_then(|()| {
        module
            .get_function(INIT_QARRAY_FN)
            .ok_or_else(|| format!("{INIT_QARRAY_FN} function not found"))
    })?;
    for i in 0..num_qubits {
        let index_val = i64_type.const_int(u64::from(i), false);
        builder
            .build_call(init_qbits_fn, &[index_val.into()], "")
            .map_err(|e| format!("Failed to build call to {INIT_QARRAY_FN}: {e}"))?;
    }

    add_load_qubit_fn(ctx, module, global_ptr, array_type)?;

    Ok(global_ptr)
}

/// Builds a function to load a qubit from the global qubit array.
///
/// It derives the index at runtime by converting the incoming static qubit handle pointer
/// to an integer and validating it against the module's zero-based static qubit range
/// before indexing into the global array.
fn add_load_qubit_fn<'ctx>(
    ctx: &'ctx Context,
    module: &Module<'ctx>,
    global_ptr: PointerValue<'_>,
    qubit_array_type: inkwell::types::ArrayType<'ctx>,
) -> Result<(), String> {
    let i64_type = ctx.i64_type();
    let qubit_ptr_type = ctx.ptr_type(AddressSpace::default());
    // i64 @qir_qis.load_qubit(ptr %q)
    let fn_type = i64_type.fn_type(&[qubit_ptr_type.into()], false);
    let function = module.add_function(LOAD_QUBIT_FN, fn_type, None);

    let entry = ctx.append_basic_block(function, "entry");
    let builder = ctx.create_builder();
    builder.position_at_end(entry);

    let qubit_ptr = function
        .get_first_param()
        .ok_or("Function has no parameters")?
        .into_pointer_value();

    let index_val = builder
        .build_ptr_to_int(qubit_ptr, i64_type, "idx")
        .map_err(|e| format!("Failed to build ptr_to_int: {e}"))?;
    let required_num_qubits = i64_type.const_int(u64::from(qubit_array_type.len()), false);
    let valid_index = builder
        .build_int_compare(
            inkwell::IntPredicate::ULT,
            index_val,
            required_num_qubits,
            "valid_static_qubit_index",
        )
        .map_err(|e| format!("Failed to build static qubit bounds check: {e}"))?;
    let valid_block = ctx.append_basic_block(function, "load_qubit_valid");
    let invalid_block = ctx.append_basic_block(function, "load_qubit_invalid");
    builder
        .build_conditional_branch(valid_index, valid_block, invalid_block)
        .map_err(|e| format!("Failed to build static qubit bounds branch: {e}"))?;

    builder.position_at_end(invalid_block);
    build_panic_with_message(
        ctx,
        module,
        &builder,
        "e_load_qubit_oob",
        "Invalid static qubit handle.",
    )?;

    builder.position_at_end(valid_block);
    let elem_ptr = unsafe {
        builder
            .build_gep(
                qubit_array_type,
                global_ptr,
                &[i64_type.const_zero(), index_val],
                "qbit_ptr",
            )
            .map_err(|e| format!("Failed to build GEP: {e}"))?
    };

    let handle = build_load_qbit(ctx, &builder, elem_ptr)?;
    builder
        .build_return(Some(&handle))
        .map_err(|e| format!("Failed to build return: {e}"))?;
    Ok(())
}

/// Adds a function to initialize a single qubit in the global array.
/// This function allocates, resets, and stores a qubit at a given index.
fn add_init_qubit_fn<'ctx>(
    ctx: &'ctx Context,
    module: &Module<'ctx>,
    global_ptr: PointerValue<'ctx>,
    qubit_array_type: inkwell::types::ArrayType<'ctx>,
) -> Result<(), String> {
    let i64_type = ctx.i64_type();
    // void @qir_qis.init_qubit(i64 %index)
    let fn_type = ctx.void_type().fn_type(&[i64_type.into()], false);
    let init_qbits_fn = module.add_function(INIT_QARRAY_FN, fn_type, Some(Linkage::Private));

    let entry = ctx.append_basic_block(init_qbits_fn, "entry");
    let builder = ctx.create_builder();
    builder.position_at_end(entry);

    let index = init_qbits_fn
        .get_first_param()
        .ok_or("Function has no parameters")?
        .into_int_value();

    let fn_type = ctx.i64_type().fn_type(&[], false);
    let qalloc_fn = get_or_create_function(module, "___qalloc", fn_type);

    // Call ___qalloc
    let call_result = builder
        .build_call(qalloc_fn, &[], "qalloc")
        .map_err(|e| format!("Failed to build qalloc call: {e}"))?;
    let qid = match call_result.try_as_basic_value() {
        inkwell::values::ValueKind::Basic(bv) => bv,
        inkwell::values::ValueKind::Instruction(_) => {
            return Err("qalloc call did not return a basic value".into());
        }
    };

    process_allocation_error(ctx, module, &builder, qid)?;

    // Call ___reset
    create_reset_call(ctx, module, &builder, qid);

    // Store to global array
    let ptr = unsafe {
        builder
            .build_gep(
                qubit_array_type,
                global_ptr,
                &[i64_type.const_zero(), index],
                "qubit_ptr",
            )
            .map_err(|e| format!("Failed to build GEP for qubit: {e}"))?
    };
    builder
        .build_store(ptr, qid)
        .map_err(|e| format!("Failed to store qubit: {e}"))?;
    builder
        .build_return(None)
        .map_err(|e| format!("Failed to build return: {e}"))?;

    Ok(())
}

/// Processes a qubit allocation error by checking if the returned qubit ID
/// is equal to `u64::MAX`. If so, it calls a panic function with an error message
/// and exits the program.
fn process_allocation_error<'ctx>(
    ctx: &'ctx Context,
    module: &Module<'ctx>,
    builder: &Builder<'ctx>,
    qid: BasicValueEnum<'_>,
) -> Result<(), String> {
    let fail_val = ctx.i64_type().const_int(u64::MAX, false);
    let is_fail = builder
        .build_int_compare(
            inkwell::IntPredicate::EQ,
            qid.into_int_value(),
            fail_val,
            "is_fail",
        )
        .map_err(|e| format!("Failed to build int compare: {e}"))?;
    let parent = builder
        .get_insert_block()
        .and_then(BasicBlock::get_parent)
        .ok_or("No parent function for block")?;
    let fail_block = ctx.append_basic_block(parent, "qalloc_fail");
    let cont_block = ctx.append_basic_block(parent, "qalloc_ok");
    builder
        .build_conditional_branch(is_fail, fail_block, cont_block)
        .map_err(|e| format!("Failed to build conditional branch: {e}"))?;
    builder.position_at_end(fail_block);
    build_panic_with_message(
        ctx,
        module,
        builder,
        "e_qalloc_fail",
        "No more qubits available to allocate.",
    )?;
    builder.position_at_end(cont_block);
    Ok(())
}

pub(crate) fn build_panic_with_message<'ctx>(
    ctx: &'ctx Context,
    module: &Module<'ctx>,
    builder: &Builder<'ctx>,
    global_name: &str,
    message: &str,
) -> Result<(), String> {
    let msg_bytes = create_cl_str("EXIT", "INT", message)?;
    let arr_ty = ctx.i8_type().array_type(
        u32::try_from(msg_bytes.len()).map_err(|e| format!("Failed to create array type: {e}"))?,
    );
    let msg_const = ctx.const_string(&msg_bytes, false);
    let err_global = module.get_global(global_name).unwrap_or_else(|| {
        let g = module.add_global(arr_ty, None, global_name);
        g.set_initializer(&msg_const);
        g.set_linkage(Linkage::Private);
        g.set_constant(true);
        g
    });
    let gep = unsafe {
        builder
            .build_gep(
                arr_ty,
                err_global.as_pointer_value(),
                &[ctx.i64_type().const_zero(), ctx.i64_type().const_zero()],
                "err_gep",
            )
            .map_err(|e| format!("Failed to build GEP for panic message: {e}"))?
    };
    let fn_type = ctx.void_type().fn_type(
        &[
            ctx.i32_type().into(),
            ctx.ptr_type(AddressSpace::default()).into(),
        ],
        false,
    );
    let panic_fn = get_or_create_function(module, "panic", fn_type);
    let _ = builder
        .build_call(
            panic_fn,
            &[
                ctx.i32_type().const_int(EXIT_CODE, false).into(),
                gep.into(),
            ],
            "",
        )
        .map_err(|e| format!("Failed to build panic call: {e}"))?;
    builder
        .build_unreachable()
        .map_err(|e| format!("Failed to build unreachable: {e}"))?;
    Ok(())
}

/// Builds a load instruction for a qubit from the given pointer.
fn build_load_qbit<'a>(
    ctx: &'a Context,
    builder: &Builder<'a>,
    elem_ptr: PointerValue<'a>,
) -> Result<BasicValueEnum<'a>, String> {
    builder
        .build_load(ctx.i64_type(), elem_ptr, "qbit")
        .map_err(|e| format!("Failed to build load instruction: {e}"))
}

/// Parses and returns the `required_num_results` attribute from the entry function.
///
/// # Errors
/// Returns an error if the `required_num_results` attribute is missing or invalid.
pub fn get_required_num_results(entry_fn: FunctionValue) -> Result<usize, String> {
    let attr = entry_fn
        .get_string_attribute(AttributeLoc::Function, "required_num_results")
        .ok_or_else(|| "Missing required_num_results".to_string())?;

    let raw_value = attr.get_string_value();
    let decoded_value = decode_llvm_c_string(raw_value).ok_or_else(|| {
        format!(
            "Invalid required_num_results attribute value: {:?}",
            attr.get_string_value()
        )
    })?;

    let required_num_results = decoded_value
        .parse::<u32>()
        .map_err(|_err| format!("Invalid required_num_results attribute value: {decoded_value}"))?;

    if required_num_results > MAX_STATIC_RESULTS {
        return Err(format!(
            "required_num_results value {required_num_results} exceeds compiler limit {MAX_STATIC_RESULTS}"
        ));
    }

    Ok(required_num_results as usize)
}

pub(crate) fn validate_declared_qubit_limit(entry_fn: FunctionValue) -> Result<(), String> {
    if entry_fn
        .get_string_attribute(AttributeLoc::Function, "required_num_qubits")
        .is_some()
    {
        get_required_num_qubits_strict(entry_fn)?;
    }
    Ok(())
}

pub(crate) fn validate_declared_result_limit(entry_fn: FunctionValue) -> Result<(), String> {
    if entry_fn
        .get_string_attribute(AttributeLoc::Function, "required_num_results")
        .is_some()
    {
        get_required_num_results(entry_fn)?;
    }
    Ok(())
}

pub(crate) fn validate_declared_resource_limits(entry_fn: FunctionValue) -> Result<(), String> {
    validate_declared_qubit_limit(entry_fn)?;
    validate_declared_result_limit(entry_fn)
}

/// Retrieves the result SSA variables from the entry function.
/// The result variable count is equal to the `required_num_results` attribute.
///
/// # Returns
/// a vector of `Option<(BasicValueEnum, Option<BasicValueEnum>)>`.
/// Each element in the vector corresponds to a result variable, where:
/// - The first element stores the measurement future (if any).
/// - The second element is an optional value that can be used to store the SSA
///   variable for the result future after it is read.
///
/// # Errors
/// Returns an error if the `required_num_results` attribute is missing or invalid.
#[allow(
    clippy::type_complexity,
    reason = "result futures carry paired optional values together"
)]
pub fn get_result_vars(
    entry_fn: FunctionValue,
) -> Result<Vec<Option<(BasicValueEnum, Option<BasicValueEnum>)>>, String> {
    let num_results = get_required_num_results(entry_fn)?;
    Ok(vec![None; num_results])
}

/// Frees all qubits in the qubit array.
///
/// # Errors
/// Returns an error if the qubit array is invalid.
pub fn free_all_qubits<'a>(
    ctx: &'a Context,
    module: &Module<'a>,
    entry_fn: FunctionValue,
    qubit_array: PointerValue,
) -> Result<(), String> {
    let builder = ctx.create_builder();
    for bb in entry_fn.get_basic_blocks() {
        for instr in bb.get_instructions() {
            if instr.get_opcode() == InstructionOpcode::Return {
                builder.position_before(&instr);
                let i64_type = ctx.i64_type();
                let num_qubits = get_required_num_qubits_strict(entry_fn)?;
                let qubit_array_type = i64_type.array_type(num_qubits);
                for i in 0..num_qubits {
                    let index_val = i64_type.const_int(u64::from(i), false);
                    let elem_ptr = unsafe {
                        builder.build_gep(
                            qubit_array_type,
                            qubit_array,
                            &[i64_type.const_zero(), index_val],
                            "qbit",
                        )
                    };
                    let elem_ptr = match elem_ptr {
                        Ok(ptr) => ptr,
                        Err(e) => return Err(format!("Failed to build GEP for qubit {i}: {e}")),
                    };
                    let q_handle = build_load_qbit(ctx, &builder, elem_ptr)?;
                    create_qfree_call(ctx, module, &builder, q_handle);
                }
            }
        }
    }
    Ok(())
}

/// Adds the wrapper function `qmain` to the module.
///
/// # Errors
/// Returns an error if the wrapper function cannot be added.
pub fn add_qmain_wrapper<'ctx>(
    context: &'ctx Context,
    module: &Module<'ctx>,
    entry_fn: FunctionValue<'ctx>,
) -> Result<(), String> {
    // 1. Declare qmain function type: i64 (i64)
    let i64_type = context.i64_type();
    let qmain_type = i64_type.fn_type(&[i64_type.into()], false);
    let qmain_fn = get_or_create_function(module, "qmain", qmain_type);

    // 2. Create entry block
    let entry_block = context.append_basic_block(qmain_fn, "entry");
    let builder = context.create_builder();
    builder.position_at_end(entry_block);

    // 3. Declare setup/teardown functions
    let setup_fn = get_or_create_function(
        module,
        "setup",
        context.void_type().fn_type(&[i64_type.into()], false),
    );

    let teardown_fn = get_or_create_function(module, "teardown", i64_type.fn_type(&[], false));

    // 4. Get qmain parameter
    let arg0 = qmain_fn
        .get_first_param()
        .ok_or("qmain function has no parameters")?
        .into_int_value();

    // 5. Build function calls
    let _ = builder.build_call(setup_fn, &[arg0.into()], "");

    let _ = builder.build_call(entry_fn, &[], "");

    let teardown_call = builder
        .build_call(teardown_fn, &[], "retval")
        .map_err(|e| format!("Failed to build teardown call: {e}"))?;

    // 6. Return teardown result
    let ret_val = match teardown_call.try_as_basic_value() {
        inkwell::values::ValueKind::Basic(bv) => bv,
        inkwell::values::ValueKind::Instruction(_) => {
            return Err("Teardown call did not return a basic value".into());
        }
    };
    let _ = builder.build_return(Some(&ret_val));

    Ok(())
}

/// Helper to replace a native quantum call with a new function and mapped arguments.
///
/// # Arguments
/// - `context`: The LLVM context.
/// - `module`: The LLVM module.
/// - `old_call`: The instruction value of the old call.
/// - `new_fn_name`: The name of the new function to call.
/// - `arg_types`: The types of the new function's arguments.
/// - `arg_map`: A closure that maps the old call's arguments to the new call's arguments.
///
/// # Errors
/// Returns an error if the replacement fails.
fn replace_native_call<'ctx, F>(
    context: &'ctx Context,
    module: &Module<'ctx>,
    old_call: InstructionValue<'ctx>,
    gate_name: &str,
    arg_types: &[inkwell::types::BasicTypeEnum<'ctx>],
    arg_map: F,
) -> Result<(), Box<dyn Error>>
where
    F: for<'a> Fn(
        &[BasicValueEnum<'ctx>],
        &'a Builder<'ctx>,
    ) -> Result<Vec<BasicValueEnum<'a>>, String>,
{
    let builder = context.create_builder();
    builder.position_before(&old_call);

    let args: Result<Vec<BasicValueEnum>, String> = (0..old_call.get_num_operands())
        .map(|i| {
            let op = old_call
                .get_operand(i)
                .ok_or_else(|| format!("Operand {i} not found"))?;
            match op {
                inkwell::values::Operand::Value(bv) => Ok(bv),
                inkwell::values::Operand::Block(_) => {
                    Err(format!("Operand {i} is not a BasicValueEnum"))
                }
            }
        })
        .collect();

    let args = match args {
        Ok(a) => a,
        Err(e) => {
            log::error!("Error collecting call operands: {e}");
            return Err(Box::<dyn Error>::from(e));
        }
    };

    let mapped_args = arg_map(&args, &builder).map_err(|e| {
        log::error!("Error mapping arguments: {e}");
        e
    })?;

    let arg_metadata_types: Vec<_> = arg_types.iter().map(|t| (*t).into()).collect();
    let fn_type = context.void_type().fn_type(&arg_metadata_types, false);
    let func = get_or_create_function(module, gate_name, fn_type);

    let args_into: Vec<_> = mapped_args.into_iter().map(Into::into).collect();
    let _ = builder.build_call(func, &args_into, "");

    old_call.erase_from_basic_block();
    Ok(())
}

/// Replaces a call to `__quantum__qis__rxy__body` with a call to `___rxy`.
///
/// # Errors
/// Returns an error if the replacement fails.
pub fn replace_rxy_call<'a>(
    ctx: &'a Context,
    module: &Module<'a>,
    old_call: InstructionValue<'a>,
    dynamic_qubit_management: bool,
    required_num_qubits: u32,
) -> Result<(), String> {
    replace_native_call(
        ctx,
        module,
        old_call,
        "___rxy",
        &[
            ctx.i64_type().into(), // qubit handle
            ctx.f64_type().into(), // angle
            ctx.f64_type().into(), // angle
        ],
        |args, builder| {
            let angle1 = *args.first().ok_or_else(|| {
                "Missing first argument for __quantum__qis__rxy__body".to_string()
            })?;
            let angle2 = *args.get(1).ok_or_else(|| {
                "Missing second argument for __quantum__qis__rxy__body".to_string()
            })?;
            let qubit_ptr = args.get(2).ok_or_else(|| {
                "Missing qubit argument for __quantum__qis__rxy__body".to_string()
            })?;
            let handle = get_native_qubit_handle(
                ctx,
                module,
                builder,
                qubit_ptr.into_pointer_value(),
                dynamic_qubit_management,
                required_num_qubits,
                "qbit",
            )?;
            Ok(vec![handle, angle1, angle2])
        },
    )
    .map_err(|e| e.to_string())
}

/// Replaces a call to `__quantum__qis__rz__body` with a call to `___rz`.
///
/// # Errors
/// Returns an error if the replacement fails.
pub fn replace_rz_call<'a>(
    ctx: &'a Context,
    module: &Module<'a>,
    old_call: InstructionValue<'a>,
    dynamic_qubit_management: bool,
    required_num_qubits: u32,
) -> Result<(), String> {
    replace_native_call(
        ctx,
        module,
        old_call,
        "___rz",
        &[ctx.i64_type().into(), ctx.f64_type().into()],
        |args, builder| {
            let angle = *args
                .first()
                .ok_or_else(|| "Missing angle argument for __quantum__qis__rz__body".to_string())?;
            let qubit_ptr = args
                .get(1)
                .ok_or_else(|| "Missing qubit argument for __quantum__qis__rz__body".to_string())?;
            let handle = get_native_qubit_handle(
                ctx,
                module,
                builder,
                qubit_ptr.into_pointer_value(),
                dynamic_qubit_management,
                required_num_qubits,
                "qbit",
            )?;
            Ok(vec![handle, angle])
        },
    )
    .map_err(|e| e.to_string())
}

/// Replaces a call to `__quantum__qis__rzz__body` with a call to `___rzz`.
///
/// # Errors
/// Returns an error if the replacement fails.
pub fn replace_rzz_call<'a>(
    ctx: &'a Context,
    module: &Module<'a>,
    old_call: InstructionValue<'a>,
    dynamic_qubit_management: bool,
    required_num_qubits: u32,
) -> Result<(), String> {
    replace_native_call(
        ctx,
        module,
        old_call,
        "___rzz",
        &[
            ctx.i64_type().into(), // qubit handle
            ctx.i64_type().into(), // qubit handle
            ctx.f64_type().into(), // angle
        ],
        |args, builder| {
            let angle = *args.first().ok_or_else(|| {
                "Missing angle argument for __quantum__qis__rzz__body".to_string()
            })?;
            let q1_ptr = args.get(1).ok_or_else(|| {
                "Missing first qubit argument for __quantum__qis__rzz__body".to_string()
            })?;
            let q2_ptr = args.get(2).ok_or_else(|| {
                "Missing second qubit argument for __quantum__qis__rzz__body".to_string()
            })?;
            let q1 = get_native_qubit_handle(
                ctx,
                module,
                builder,
                q1_ptr.into_pointer_value(),
                dynamic_qubit_management,
                required_num_qubits,
                "qbit1",
            )?;
            let q2 = get_native_qubit_handle(
                ctx,
                module,
                builder,
                q2_ptr.into_pointer_value(),
                dynamic_qubit_management,
                required_num_qubits,
                "qbit2",
            )?;
            Ok(vec![q1, q2, angle])
        },
    )
    .map_err(|e| e.to_string())
}

#[allow(
    clippy::too_many_arguments,
    reason = "native gate lowering needs both dynamic/static qubit context and builder state"
)]
fn get_native_qubit_handle<'ctx>(
    ctx: &'ctx Context,
    module: &Module<'ctx>,
    builder: &inkwell::builder::Builder<'ctx>,
    qubit_ptr: inkwell::values::PointerValue<'ctx>,
    dynamic_qubit_management: bool,
    required_num_qubits: u32,
    name: &str,
) -> Result<BasicValueEnum<'ctx>, String> {
    if dynamic_qubit_management {
        return builder
            .build_ptr_to_int(qubit_ptr, ctx.i64_type(), name)
            .map(BasicValueEnum::from)
            .map_err(|e| format!("Failed to convert qubit pointer to handle: {e}"));
    }

    if let Ok(qubit_idx) = get_static_qubit_index(qubit_ptr) {
        let _ = checked_qubit_index(qubit_idx, required_num_qubits)?;
    }

    let get_idx_fn = module
        .get_function(LOAD_QUBIT_FN)
        .ok_or_else(|| format!("{LOAD_QUBIT_FN} not found"))?;
    let idx_call = builder
        .build_call(get_idx_fn, &[qubit_ptr.into()], name)
        .map_err(|e| format!("Failed to build call to {LOAD_QUBIT_FN}: {e}"))?;
    match idx_call.try_as_basic_value() {
        inkwell::values::ValueKind::Basic(bv) => Ok(bv),
        inkwell::values::ValueKind::Instruction(_) => {
            Err(format!("{LOAD_QUBIT_FN} did not return a basic value"))
        }
    }
}

/// Extracts the qubit index from an `IntToPtr` conversion string.
fn get_idx_from_pointer_repr(ir_string: &str) -> Result<u64, String> {
    for prefix in ["inttoptr (i64 ", "inttoptr i64 "] {
        if let Some((_, rest)) = ir_string.split_once(prefix)
            && let Some(num_str) = rest.split(' ').next()
            && let Ok(idx) = num_str.parse::<u64>()
        {
            return Ok(idx);
        }
    }
    Err(format!("Cannot extract pointer index from: {ir_string}"))
}

/// Extracts the index from a pointer value.
/// Assumes the pointer is a result of an `IntToPtr` conversion.
///
/// # Errors
/// Returns an error if the index cannot be extracted.
pub fn get_index(arg: PointerValue) -> Result<u64, String> {
    if arg.is_null() {
        return Ok(0);
    }
    if arg.is_const() {
        let int_type = arg.get_type().get_context().i64_type();
        if let Some(idx) = arg.const_to_int(int_type).get_zero_extended_constant() {
            return Ok(idx);
        }
    }
    // Fallback: try to extract the index from an `inttoptr` representation.
    let ir_string = arg.print_to_string().to_string();
    get_idx_from_pointer_repr(&ir_string)
}

/// Decode a literal integer-to-pointer constant expression without relying on
/// LLVM folding a subsequent pointer-to-integer conversion.
fn constant_inttoptr_index(pointer: PointerValue<'_>) -> Option<u64> {
    use llvm_sys::{
        LLVMOpcode,
        core::{LLVMGetConstOpcode, LLVMIsAConstantExpr},
    };
    let raw = pointer.as_value_ref();
    // SAFETY: inspect the opcode only after identifying a constant expression;
    // an IntToPtr expression has a single integer operand.
    let operand = unsafe {
        if LLVMIsAConstantExpr(raw).is_null() || LLVMGetConstOpcode(raw) != LLVMOpcode::LLVMIntToPtr
        {
            return None;
        }
        LLVMGetOperand(raw, 0)
    };
    // SAFETY: a verified IntToPtr expression has a non-null integer operand.
    let integer = unsafe { inkwell::values::IntValue::new(operand) };
    // Inkwell checks both ConstantInt kind and width before extracting the value.
    integer.get_zero_extended_constant()
}

/// Extract a constant static result ID without interpreting computed pointer text.
///
/// # Errors
/// Returns an error for runtime-computed pointers and unsupported constant encodings.
pub(crate) fn get_result_index(arg: PointerValue) -> Result<u64, String> {
    if arg.is_null() {
        return Ok(0);
    }
    if let Some(index) = constant_inttoptr_index(arg) {
        return Ok(index);
    }
    if arg.is_const() {
        let int_type = arg.get_type().get_context().i64_type();
        if let Some(index) = arg.const_to_int(int_type).get_zero_extended_constant() {
            return Ok(index);
        }
    }
    if let Some(instruction) = arg.as_instruction_value()
        && instruction.get_opcode() == InstructionOpcode::IntToPtr
        && let Some(inkwell::values::Operand::Value(BasicValueEnum::IntValue(value))) =
            instruction.get_operand(0)
        && value.get_type().get_bit_width() <= 64
        && let Some(index) = value.get_zero_extended_constant()
    {
        return Ok(index);
    }
    Err(format!(
        "Cannot extract pointer index from: {}",
        arg.print_to_string()
    ))
}

/// Decode a static qubit ID without treating operands of computed pointers as IDs.
pub(crate) fn get_static_qubit_index(arg: PointerValue) -> Result<u64, String> {
    get_result_index(arg).map_err(|err| format!("Unsupported computed static qubit: {err}"))
}

/// Creates a call to the `___qfree` function.
fn create_qfree_call<'ctx>(
    context: &'ctx Context,
    module: &Module<'ctx>,
    builder: &Builder,
    handle: BasicValueEnum,
) {
    let fn_type = context
        .void_type()
        .fn_type(&[context.i64_type().into()], false);
    let func = get_or_create_function(module, "___qfree", fn_type);
    let _ = builder.build_call(func, &[handle.into()], "");
}

/// Creates a call to the `___reset` function.
pub fn create_reset_call<'ctx>(
    context: &'ctx Context,
    module: &Module<'ctx>,
    builder: &Builder,
    handle: BasicValueEnum,
) {
    let fn_type = context
        .void_type()
        .fn_type(&[context.i64_type().into()], false);
    let func = get_or_create_function(module, "___reset", fn_type);
    let _ = builder.build_call(func, &[handle.into()], "");
}

/// Retrieves or creates a function in the module.
pub fn get_or_create_function<'ctx>(
    module: &Module<'ctx>,
    name: &str,
    fn_type: FunctionType<'ctx>,
) -> FunctionValue<'ctx> {
    module
        .get_function(name)
        .unwrap_or_else(|| module.add_function(name, fn_type, Some(Linkage::External)))
}

/// Records a classical output by replacing an instruction with a print call.
///
/// # Errors
/// Returns an error if the print call fails.
pub fn record_classical_output(
    ctx: &Context,
    instr: InstructionValue,
    new_global: GlobalValue,
    print_func: FunctionValue,
    val: BasicValueEnum,
) -> Result<(), String> {
    let builder = ctx.create_builder();
    builder.position_before(&instr);
    add_print_call(ctx, &builder, new_global, print_func, val)?;

    // Remove old call
    instr.erase_from_basic_block();
    Ok(())
}

/// Adds a print call to the module for the given print function and value.
///
/// # Errors
/// Returns an error if the print call fails.
pub fn add_print_call(
    ctx: &Context,
    builder: &Builder,
    new_global: GlobalValue,
    print_fn: FunctionValue,
    val: BasicValueEnum,
) -> Result<(), String> {
    // Create GEP for new global
    let zero = ctx.i64_type().const_zero();
    let global_array_type = new_global
        .get_initializer()
        .ok_or("Global has no initializer")?
        .into_array_value()
        .get_type();
    let gep = unsafe {
        builder
            .build_gep(
                global_array_type,
                new_global.as_pointer_value(),
                &[zero, zero],
                "gep",
            )
            .map_err(|e| format!("Failed to build GEP for print call: {e}"))?
    };

    let length = ctx.i64_type().const_int(
        u64::from(global_array_type.len())
            .checked_sub(1) // -1 to remove the length byte
            .ok_or("Array length must be at least 1")?,
        false,
    );

    builder
        .build_call(print_fn, &[gep.into(), length.into(), val.into()], "")
        .map_err(|e| format!("Failed to build print call: {e}"))?;
    Ok(())
}

/// Parses a `getelementptr` instruction to extract the global variable name.
///
/// # Errors
/// Returns an error if the GEP is not a pointer value.
pub fn parse_gep(gep: BasicValueEnum) -> Result<String, String> {
    match gep {
        BasicValueEnum::PointerValue(ptr) => {
            if let Some(instr) = ptr.as_instruction_value()
                && instr.get_opcode() == InstructionOpcode::GetElementPtr
            {
                let op0 = instr
                    .get_operand(0)
                    .ok_or("GEP instruction missing base operand")?;
                let inkwell::values::Operand::Value(base) = op0 else {
                    return Err("GEP base operand is not a value".to_string());
                };
                let base_ptr = base.into_pointer_value();
                let base_name = base_ptr
                    .get_name()
                    .to_str()
                    .map_err(|e| format!("Invalid UTF-8 in GEP base pointer name: {e}"))?;
                if !base_name.is_empty() {
                    return Ok(base_name.to_string());
                }
            }

            let ptr_name = ptr
                .get_name()
                .to_str()
                .map_err(|e| format!("Invalid UTF-8 in pointer name: {e}"))?;
            if !ptr_name.is_empty() {
                return Ok(ptr_name.to_string());
            }

            // Handle constant-expression GEPs by recursively walking operand values
            // via LLVM C APIs and finding either:
            // 1) a named underlying value, or
            // 2) a constant string label (for unnamed globals like @0, @1, ...).
            let mut stack = vec![ptr.as_value_ref()];
            while let Some(value_ref) = stack.pop() {
                let global_ref = unsafe { LLVMIsAGlobalVariable(value_ref) };
                if !global_ref.is_null() {
                    let global = unsafe { GlobalValue::new(global_ref) };
                    if let Ok(label) = get_string_label(global)
                        && !label.is_empty()
                    {
                        return Ok(label);
                    }
                }

                let mut len: usize = 0;
                let name_ptr = unsafe { LLVMGetValueName2(value_ref, &raw mut len) };
                if !name_ptr.is_null() && len > 0 {
                    let bytes = unsafe { std::slice::from_raw_parts(name_ptr.cast::<u8>(), len) };
                    let name = std::str::from_utf8(bytes)
                        .map_err(|e| format!("Invalid UTF-8 in LLVM value name: {e}"))?;
                    if !name.is_empty() && !name.starts_with('%') {
                        return Ok(name.to_string());
                    }
                }

                let num_operands = unsafe { LLVMGetNumOperands(value_ref) };
                for i in 0..num_operands {
                    let op = unsafe { LLVMGetOperand(value_ref, i.cast_unsigned()) };
                    if !op.is_null() {
                        stack.push(op);
                    }
                }
            }

            Err("Pointer does not reference a named global value".to_string())
        }
        BasicValueEnum::ArrayValue(_)
        | BasicValueEnum::IntValue(_)
        | BasicValueEnum::FloatValue(_)
        | BasicValueEnum::StructValue(_)
        | BasicValueEnum::VectorValue(_)
        | BasicValueEnum::ScalableVectorValue(_) => Err("GEP is not a pointer value".to_string()),
    }
}

/// Resolve a result output tag to a global string, or identify a null scalar tag.
/// Computed/helper-parameter tags cannot be identified from LLVM SSA names.
pub(crate) fn resolve_output_tag(
    value: BasicValueEnum<'_>,
) -> Result<Option<GlobalValue<'_>>, String> {
    use llvm_sys::{
        LLVMOpcode,
        core::{
            LLVMGetConstOpcode, LLVMGetInstructionOpcode, LLVMIsAConstantExpr, LLVMIsAConstantInt,
            LLVMIsAInstruction, LLVMIsNull,
        },
    };
    let BasicValueEnum::PointerValue(mut pointer) = value else {
        return Err("Result output tag must be a pointer".into());
    };
    if pointer.is_null() {
        return Ok(None);
    }
    let mut visited = HashSet::new();
    loop {
        let raw = pointer.as_value_ref();
        if !visited.insert(raw) {
            return Err("Cyclic result output tag pointer".into());
        }
        // SAFETY: `raw` is a live pointer value; string extraction is only used
        // after LLVM identifies a global variable with a constant initializer.
        if !unsafe { LLVMIsAGlobalVariable(raw) }.is_null() {
            let global = unsafe { GlobalValue::new(raw) };
            if matches!(global.get_linkage(), Linkage::Internal | Linkage::Private)
                && global.is_constant()
                && is_i8_array_type(global.get_value_type())
            {
                get_string_label(global)?;
                return Ok(Some(global));
            }
            break;
        }
        let opcode = unsafe {
            if !LLVMIsAInstruction(raw).is_null() {
                LLVMGetInstructionOpcode(raw)
            } else if !LLVMIsAConstantExpr(raw).is_null() {
                LLVMGetConstOpcode(raw)
            } else {
                break;
            }
        };
        if !matches!(
            opcode,
            LLVMOpcode::LLVMGetElementPtr | LLVMOpcode::LLVMBitCast | LLVMOpcode::LLVMAddrSpaceCast
        ) {
            break;
        }
        if opcode == LLVMOpcode::LLVMGetElementPtr {
            let count = unsafe { LLVMGetNumOperands(raw) };
            for index in 1..count {
                let index = u32::try_from(index).map_err(|e| e.to_string())?;
                let operand = unsafe { LLVMGetOperand(raw, index) };
                if unsafe { LLVMIsAConstantInt(operand).is_null() || LLVMIsNull(operand) == 0 } {
                    return Err(
                        "Result output tags require zero-index views of global strings".into(),
                    );
                }
            }
        }
        let base = unsafe { LLVMGetOperand(raw, 0) };
        if base.is_null() {
            break;
        }
        // SAFETY: verified GEPs and pointer casts have a pointer as operand zero.
        pointer = unsafe { PointerValue::new(base) };
    }
    Err("Result output tag must resolve to a constant global string; runtime or helper-parameter tags are unsupported".into())
}

/// Processes IR-defined functions that take qubits, replacing calls to QIR gates
/// with native calls.
///
/// # Errors
/// Returns an error if processing fails.
pub fn process_ir_defined_q_fns<'a>(
    ctx: &'a Context,
    module: &Module<'a>,
    entry_fn: FunctionValue,
    dynamic_qubit_management: bool,
    passthrough_calls: &BTreeSet<String>,
) -> Result<(), String> {
    let required_num_qubits = if dynamic_qubit_management {
        0
    } else {
        get_required_num_qubits_strict(entry_fn)?
    };
    for defined_fn in module
        .get_functions()
        .filter(|f| *f != entry_fn && f.count_basic_blocks() > 0)
    {
        for bb in defined_fn.get_basic_blocks() {
            for instr in bb.get_instructions() {
                if let Ok(call) = CallSiteValue::try_from(instr) {
                    let fn_name = call
                        .get_called_fn_value()
                        .and_then(|f| f.get_name().to_str().ok().map(ToOwned::to_owned))
                        .ok_or_else(|| "Function call must have a name".to_string())?;

                    native_qir_to_qis_call(
                        ctx,
                        module,
                        instr,
                        &fn_name,
                        defined_fn,
                        dynamic_qubit_management,
                        required_num_qubits,
                        passthrough_calls,
                    )?;
                }
            }
        }
    }
    Ok(())
}

/// Removes unreferenced IR-defined QIS helper functions left after decomposition lowering.
///
/// These functions are implementation details (e.g. `__quantum__qis__h__body`) and should not
/// remain in emitted QIS bitcode once all call sites are lowered.
pub fn prune_unused_ir_qis_helpers(module: &Module<'_>) {
    let mut called_names = std::collections::HashSet::<String>::new();
    for fun in module.get_functions() {
        for bb in fun.get_basic_blocks() {
            for instr in bb.get_instructions() {
                if let Ok(call) = CallSiteValue::try_from(instr)
                    && let Some(callee) = call.get_called_fn_value()
                    && let Ok(name) = callee.get_name().to_str()
                {
                    called_names.insert(name.to_string());
                }
            }
        }
    }

    let to_remove: Vec<_> = module
        .get_functions()
        .filter(|f| {
            f.count_basic_blocks() > 0
                && f.get_name().to_str().is_ok_and(|name| {
                    name.starts_with("__quantum__qis__") && !called_names.contains(name)
                })
        })
        .collect();

    for f in to_remove {
        // Safe here because we only delete fully-defined helper functions that have no
        // remaining call sites in the module.
        unsafe { f.delete() };
    }
}

/// Replaces calls to native QIR functions with equivalent QIS calls.
#[allow(
    clippy::too_many_arguments,
    reason = "IR-defined helper lowering needs function identity plus qubit-lowering context"
)]
pub(crate) fn native_qir_to_qis_call<'a>(
    ctx: &'a Context,
    module: &Module<'a>,
    instr: InstructionValue<'a>,
    fn_name: &str,
    defined_fn: FunctionValue,
    dynamic_qubit_management: bool,
    required_num_qubits: u32,
    passthrough_calls: &BTreeSet<String>,
) -> Result<(), String> {
    match fn_name {
        "__quantum__qis__rxy__body" => {
            replace_rxy_call(
                ctx,
                module,
                instr,
                dynamic_qubit_management,
                required_num_qubits,
            )?;
        }
        "__quantum__qis__rzz__body" => {
            replace_rzz_call(
                ctx,
                module,
                instr,
                dynamic_qubit_management,
                required_num_qubits,
            )?;
        }
        "__quantum__qis__rz__body" => {
            replace_rz_call(
                ctx,
                module,
                instr,
                dynamic_qubit_management,
                required_num_qubits,
            )?;
        }
        "llvm.memset.p0.i64" => {
            if !defined_fn.get_name().to_bytes().starts_with(b"qir_qis.") {
                return Err(format!(
                    "Unsupported LLVM intrinsic in user-defined function: {fn_name}"
                ));
            }
        }
        "___lazy_measure"
        | "___qalloc"
        | "___qfree"
        | "___reset"
        | "panic"
        | "___read_future_bool"
        | "___dec_future_refcount"
        | "print_int"
        | "print_bool"
        | "print_float"
        | "print_bool_arr"
        | "heap_alloc"
        | "heap_free" => {
            let defined_name = defined_fn.get_name().to_str().ok();
            if defined_name != Some(INIT_QARRAY_FN)
                && !defined_name.is_some_and(|name| name.starts_with("qir_qis."))
            {
                log::error!(
                    "Unexpected call to internal function: {fn_name} in function {}",
                    defined_fn.get_name().to_str().unwrap_or("unknown")
                );
                return Err(format!("Unexpected call to internal function: {fn_name}"));
            }
        }
        _ => {
            if module
                .get_function(fn_name)
                .is_some_and(|f| f.count_basic_blocks() > 0)
            {
                // Keep IR-defined QIS helpers (e.g. decomposition functions)
                // and process their bodies in subsequent iterations.
                return Ok(());
            }
            if passthrough_calls.contains(fn_name) {
                return validate_passthrough_name(fn_name);
            }
            let defined_fn_name = defined_fn.get_name().to_str().unwrap_or("unknown");
            log::error!("Unsupported function call: {fn_name} in function {defined_fn_name}");
            return Err(format!(
                "Unsupported function call: {fn_name} in {defined_fn_name}"
            ));
        }
    }
    Ok(())
}

/// Borrow the last component of a tag such as `USER:RESULT:label`.
pub(crate) fn extract_label_from_tag(full_tag: &str) -> &str {
    full_tag
        .rsplit_once(':')
        .map_or(full_tag, |(_, label)| label)
}

/// Records a tuple or array and updates the caller's mapping to its new global.
///
/// # Errors
/// Returns an error if the output cannot be handled.
pub fn handle_tuple_or_array_output<'a, S: BuildHasher>(
    ctx: &'a Context,
    module: &Module<'a>,
    instr: InstructionValue,
    global_mapping: &mut HashMap<String, GlobalValue<'a>, S>,
    fn_name: &str,
) -> Result<(), String> {
    let (old_name, new_global) =
        lower_tuple_or_array_output(ctx, module, instr, global_mapping, fn_name)?;
    global_mapping.insert(old_name, new_global);
    Ok(())
}

/// Internal lowering keeps the original mapping for scalar results sharing the tag.
pub(crate) fn lower_tuple_or_array_output<'a, S: BuildHasher>(
    ctx: &'a Context,
    module: &Module<'a>,
    instr: InstructionValue,
    global_mapping: &HashMap<String, GlobalValue<'a>, S>,
    fn_name: &str,
) -> Result<(String, GlobalValue<'a>), String> {
    let args: Vec<BasicValueEnum> = (0..instr.get_num_operands())
        .map(|i| {
            let op = instr
                .get_operand(i)
                .ok_or_else(|| format!("Operand {i} not found"))?;
            match op {
                inkwell::values::Operand::Value(bv) => Ok(bv),
                inkwell::values::Operand::Block(_) => {
                    Err(format!("Operand {i} is not a BasicValueEnum"))
                }
            }
        })
        .collect::<Result<_, _>>()?;
    let [length, output_ptr, ..] = args.as_slice() else {
        return Err(format!(
            "{fn_name} expected at least two operands, found {}",
            args.len()
        ));
    };
    let length = length.into_int_value().as_basic_value_enum();
    let old_name = parse_gep(*output_ptr)?;

    let full_tag = if let Some(global) = global_mapping.get(old_name.as_str()) {
        get_string_label(*global)?
    } else {
        return Err(format!("Output global `{old_name}` not found in mapping"));
    };
    let (new_const, new_name) = build_result_global(
        ctx,
        extract_label_from_tag(&full_tag),
        &old_name,
        if fn_name == "__quantum__rt__array_record_output" {
            "QIRARRAY"
        } else {
            "QIRTUPLE"
        },
        None,
    )?;

    let new_global = module.add_global(new_const.get_type(), None, &new_name);
    new_global.set_initializer(&new_const);
    new_global.set_linkage(inkwell::module::Linkage::Private);
    new_global.set_constant(true);

    let param_types = &[
        ctx.ptr_type(AddressSpace::default()).into(),
        ctx.i64_type().into(),
        ctx.i64_type().into(),
    ];
    let fn_type = ctx.void_type().fn_type(param_types, false);
    let print_func = get_or_create_function(module, "print_int", fn_type);
    record_classical_output(ctx, instr, new_global, print_func, length)?;
    Ok((old_name, new_global))
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::expect_used,
        reason = "tests use expect for direct fixture failure messages"
    )]
    #![allow(
        clippy::unwrap_used,
        reason = "tests unwrap fixed fixtures and helper outputs"
    )]
    #![allow(
        clippy::indexing_slicing,
        reason = "tests inspect fixed operand positions in known IR layouts"
    )]
    #![allow(
        clippy::unreachable,
        reason = "test-only operand matching is constrained by fixture shape"
    )]

    use inkwell::{types::AnyType, values::BasicValue};
    use proptest::prelude::*;
    use rstest::rstest;

    use std::fs;
    use std::path::Path;

    use super::*;
    use crate::{qir_ll_to_bc, qir_qis};

    // Subset of `RESERVED_PASSTHROUGH_EXACT_NAMES` that is rejected by the
    // explicit internal-helper guard in `native_qir_to_qis_call`.
    const RESERVED_NAMES_REJECTED_AS_INTERNAL_CALLS: [&str; 7] = [
        "panic",
        "print_int",
        "print_bool",
        "print_float",
        "print_bool_arr",
        "heap_alloc",
        "heap_free",
    ];

    #[test]
    fn test_is_i8_array_type_true() {
        let context = Context::create();
        let arr_ty = context.i8_type().array_type(4);
        assert!(is_i8_array_type(arr_ty.as_any_type_enum()));
    }

    #[test]
    fn test_is_i8_array_type_false() {
        let context = Context::create();
        let arr_ty = context.i32_type().array_type(4);
        assert!(!is_i8_array_type(arr_ty.as_any_type_enum()));
    }

    #[test]
    fn test_get_index_from_inttoptr() {
        // Can't test this with LLVM IR directly, but we can test the string parsing logic
        // Example IR string with inttoptr
        let ir_string = "inttoptr (i64 42 to %Qubit*)";
        let idx = get_idx_from_pointer_repr(ir_string);
        assert_eq!(idx, Ok(42));
    }

    #[test]
    fn test_get_index_from_inttoptr_opaque_ptr() {
        let ir_string = "inttoptr (i64 7 to ptr)";
        let idx = get_idx_from_pointer_repr(ir_string);
        assert_eq!(idx, Ok(7));
    }

    #[test]
    fn test_get_index_from_instruction_style_inttoptr() {
        let ir_string = "  %q0 = inttoptr i64 1 to ptr";
        let idx = get_idx_from_pointer_repr(ir_string);
        assert_eq!(idx, Ok(1));
    }

    #[test]
    fn test_result_index_folds_only_constant_pointer_values() {
        let context = Context::create();
        let module = context
            .create_module_from_ir(
                inkwell::memory_buffer::MemoryBuffer::create_from_memory_range_copy(
                    br"
define void @indices(i1 %take, i64 %runtime) {
entry:
  %literal = inttoptr i64 7 to ptr
  %small = inttoptr i32 7 to ptr
  %maximum = inttoptr i64 -1 to ptr
  %wide = inttoptr i128 -1 to ptr
  %computed = inttoptr i64 %runtime to ptr
  %selected = select i1 %take, ptr inttoptr (i64 1 to ptr), ptr null
  br i1 %take, label %yes, label %no
yes:
  br label %merge
no:
  br label %merge
merge:
  %merged = phi ptr [inttoptr (i64 1 to ptr), %yes], [null, %no]
  ret void
}",
                    "indices",
                ),
            )
            .unwrap();
        let function = module.get_function("indices").unwrap();
        for instruction in function
            .get_basic_blocks()
            .into_iter()
            .flat_map(BasicBlock::get_instructions)
        {
            let name = instruction.get_name().and_then(|name| name.to_str().ok());
            if matches!(
                name,
                Some("literal" | "small" | "maximum" | "wide" | "computed" | "selected" | "merged")
            ) {
                let pointer = instruction.as_any_value_enum().into_pointer_value();
                if matches!(name, Some("literal" | "small")) {
                    assert_eq!(get_result_index(pointer), Ok(7));
                } else if name == Some("maximum") {
                    assert_eq!(get_result_index(pointer), Ok(u64::MAX));
                } else {
                    assert!(get_result_index(pointer).is_err(), "{name:?}");
                }
            }
        }
    }

    #[test]
    fn test_result_index_from_constant_expressions_without_roundtrip_folding() {
        let context = Context::create();
        for (integer_type, literal, expected) in [
            ("i32", "7", 7),
            ("i64", "1", 1),
            ("i64", "65535", 65535),
            ("i64", "-1", u64::MAX),
        ] {
            let ir = format!(
                "define ptr @constant() {{ ret ptr inttoptr ({integer_type} {literal} to ptr) }}"
            );
            let module = context
                .create_module_from_ir(
                    inkwell::memory_buffer::MemoryBuffer::create_from_memory_range_copy(
                        ir.as_bytes(),
                        "constant_id",
                    ),
                )
                .unwrap();
            let value = module
                .get_function("constant")
                .unwrap()
                .get_first_basic_block()
                .unwrap()
                .get_terminator()
                .unwrap()
                .get_operand(0)
                .and_then(inkwell::values::Operand::value)
                .unwrap()
                .into_pointer_value();
            assert!(value.as_instruction_value().is_none());
            assert_eq!(constant_inttoptr_index(value), Some(expected));
            assert_eq!(get_result_index(value), Ok(expected));
        }
    }

    #[test]
    fn test_get_index_literal_pointers() {
        let context = Context::create();
        let null_ptr = context
            .ptr_type(inkwell::AddressSpace::from(0))
            .const_null();
        assert_eq!(get_index(null_ptr), Ok(0));
        let nonzero = context
            .i64_type()
            .const_int(42, false)
            .const_to_pointer(null_ptr.get_type());
        assert_eq!(get_index(nonzero), Ok(42));
    }

    #[test]
    fn test_get_or_create_function_adds_and_gets() {
        let context = Context::create();
        let module = context.create_module("test");
        let fn_type = context.i64_type().fn_type(&[], false);
        let func = get_or_create_function(&module, "foo", fn_type);
        assert_eq!(func.get_name().to_str().unwrap(), "foo");
        // Should return the same function if called again
        let func2 = get_or_create_function(&module, "foo", fn_type);
        assert_eq!(
            func.as_global_value().as_pointer_value(),
            func2.as_global_value().as_pointer_value()
        );
    }

    #[test]
    fn test_get_required_num_qubits_strict_returns_missing_error() {
        let context = Context::create();
        let module = context.create_module("test");
        let fn_type = context.void_type().fn_type(&[], false);
        let func = module.add_function("entry", fn_type, None);
        let entry_block = context.append_basic_block(func, "entry");
        let builder = context.create_builder();
        builder.position_at_end(entry_block);
        let _ = builder.build_return(None);

        let result = get_required_num_qubits_strict(func);
        assert_eq!(result.unwrap_err(), "Missing required_num_qubits attribute");
    }

    #[test]
    fn test_convert_globals_empty() {
        let context = Context::create();
        let module = context.create_module("test");
        let globals = convert_globals(&context, &module).unwrap();
        assert!(globals.is_empty());
    }

    #[test]
    fn test_convert_globals_ignores_non_constant_and_wrong_type_globals() {
        let context = Context::create();
        let module = context.create_module("test");

        let i8_array = context.i8_type().array_type(4);
        let i32_array = context.i32_type().array_type(4);

        let non_constant = module.add_global(i8_array, None, "mutable_i8");
        non_constant.set_initializer(&context.const_string(b"abc\0", false));
        non_constant.set_linkage(Linkage::Internal);
        non_constant.set_constant(false);

        let wrong_type = module.add_global(i32_array, None, "constant_i32");
        wrong_type.set_initializer(&i32_array.const_zero());
        wrong_type.set_linkage(Linkage::Private);
        wrong_type.set_constant(true);

        let globals = convert_globals(&context, &module).expect("conversion should succeed");
        assert!(globals.is_empty());
    }

    #[test]
    fn test_get_result_vars_returns_none_vec() {
        let context = Context::create();
        let module = context.create_module("test");
        let fn_type = context.void_type().fn_type(&[], false);
        let func = module.add_function("entry", fn_type, None);
        let attr = context.create_string_attribute("required_num_results", "3");
        func.add_attribute(AttributeLoc::Function, attr);
        let vars = get_result_vars(func).unwrap();
        assert_eq!(vars.len(), 3);
        assert!(vars.iter().all(std::option::Option::is_none));
    }

    #[test]
    fn test_get_result_vars_errors_without_attr() {
        let context = Context::create();
        let module = context.create_module("test");
        let fn_type = context.void_type().fn_type(&[], false);
        let func = module.add_function("entry", fn_type, None);
        let result = get_result_vars(func);
        assert!(result.is_err());
        assert_eq!(result.unwrap_err(), "Missing required_num_results");
    }

    #[test]
    fn test_get_required_num_results_errors_on_invalid_attr() {
        let context = Context::create();
        let module = context.create_module("test");
        let fn_type = context.void_type().fn_type(&[], false);
        let func = module.add_function("entry", fn_type, None);
        let attr = context.create_string_attribute("required_num_results", "abc");
        func.add_attribute(AttributeLoc::Function, attr);

        let result = get_required_num_results(func);
        assert!(result.is_err());
        assert_eq!(
            result.unwrap_err(),
            "Invalid required_num_results attribute value: abc"
        );
    }

    #[test]
    fn test_get_required_num_results_errors_on_out_of_range_attr() {
        let context = Context::create();
        let module = context.create_module("test");
        let fn_type = context.void_type().fn_type(&[], false);
        let func = module.add_function("entry", fn_type, None);
        let attr = context.create_string_attribute("required_num_results", "4294967296");
        func.add_attribute(AttributeLoc::Function, attr);

        let result = get_required_num_results(func);
        assert!(result.is_err());
        assert_eq!(
            result.unwrap_err(),
            "Invalid required_num_results attribute value: 4294967296"
        );
    }

    #[test]
    fn test_find_entry_function_finds_function() {
        let context = Context::create();
        let module = context.create_module("test");
        let fn_type = context.void_type().fn_type(&[], false);
        let func = module.add_function("entry", fn_type, None);
        let entry_point_attr = context.create_string_attribute("entry_point", "");
        func.add_attribute(AttributeLoc::Function, entry_point_attr);
        let found = find_entry_function(&module).unwrap();
        assert_eq!(found.get_name().to_str().unwrap(), "entry");
    }

    #[test]
    fn test_find_entry_function_errors_if_missing() {
        let context = Context::create();
        let module = context.create_module("test");
        find_entry_function(&module).unwrap_err();
    }

    #[test]
    fn test_create_qfree_call_adds_function() {
        let context = Context::create();
        let module = context.create_module("test");
        let builder = context.create_builder();
        let i64_type = context.i64_type();
        let fn_type = context.void_type().fn_type(&[], false);
        let func = module.add_function("dummy", fn_type, None);
        let block = context.append_basic_block(func, "entry");
        builder.position_at_end(block);

        let handle = i64_type.const_int(42, false).as_basic_value_enum();
        create_qfree_call(&context, &module, &builder, handle);

        let qfree = module.get_function("___qfree");
        assert!(qfree.is_some());
    }

    #[test]
    fn test_create_reset_call_adds_function() {
        let context = Context::create();
        let module = context.create_module("test");
        let builder = context.create_builder();
        let i64_type = context.i64_type();
        let fn_type = context.void_type().fn_type(&[], false);
        let func = module.add_function("dummy", fn_type, None);
        let block = context.append_basic_block(func, "entry");
        builder.position_at_end(block);

        let handle = i64_type.const_int(42, false).as_basic_value_enum();
        create_reset_call(&context, &module, &builder, handle);

        let reset = module.get_function("___reset");
        assert!(reset.is_some());
    }

    #[test]
    fn test_get_or_create_function_external_linkage() {
        let context = Context::create();
        let module = context.create_module("test");
        let fn_type = context.i64_type().fn_type(&[], false);
        let func = get_or_create_function(&module, "bar", fn_type);
        assert_eq!(func.get_name().to_str().unwrap(), "bar");
        assert_eq!(func.get_linkage(), Linkage::External);
    }

    #[test]
    fn test_translate_global_errors_on_long_string() {
        let context = Context::create();
        let module = context.create_module("test");
        let arr_ty = context.i8_type().array_type(256);
        let mut bytes = vec![b'a'; 255];
        bytes.push(0);
        let init = context.const_string(&bytes, false);
        let global = module.add_global(arr_ty, None, "longstr");
        global.set_initializer(&init);
        global.set_linkage(Linkage::Internal);
        global.set_constant(true);

        let mut mapping = HashMap::new();
        let mut empty_tag_counter = 0;
        translate_global(
            &context,
            &module,
            global,
            &mut mapping,
            &mut empty_tag_counter,
        )
        .unwrap_err();
    }

    #[test]
    fn test_add_qmain_wrapper_adds_function() {
        let context = Context::create();
        let module = context.create_module("test");
        let fn_type = context.void_type().fn_type(&[], false);
        let entry_fn = module.add_function("entry", fn_type, None);
        add_qmain_wrapper(&context, &module, entry_fn).unwrap();

        let qmain = module.get_function("qmain");
        assert!(qmain.is_some());
        let setup = module.get_function("setup");
        let teardown = module.get_function("teardown");
        assert!(setup.is_some());
        assert!(teardown.is_some());
    }

    #[test]
    fn test_replace_rz_call_replaces_call() {
        let context = Context::create();
        let module = context.create_module("test");
        let builder = context.create_builder();
        let f64_type = context.f64_type();
        let fn_type = context.void_type().fn_type(&[], false);
        let func = module.add_function("dummy", fn_type, None);
        let block = context.append_basic_block(func, "entry");

        // Add required_num_qubits attribute to function
        let attr = context.create_string_attribute("required_num_qubits", "1");
        func.add_attribute(AttributeLoc::Function, attr);

        builder.position_at_end(block);

        let angle = f64_type.const_float(1.23).as_basic_value_enum();
        let qubit_ptr = context
            .ptr_type(inkwell::AddressSpace::from(0))
            .const_null();
        let rz_fn_type = context
            .void_type()
            .fn_type(&[f64_type.into(), qubit_ptr.get_type().into()], false);
        let rz_fn = module.add_function("__quantum__qis__rz__body", rz_fn_type, None);
        let call = builder
            .build_call(
                rz_fn,
                &[angle.into(), qubit_ptr.as_basic_value_enum().into()],
                "rzcall",
            )
            .unwrap();

        create_qubit_array(&context, &module, func).unwrap();

        let instr = call.try_as_basic_value().unwrap_instruction();
        replace_rz_call(&context, &module, instr, false, 1).unwrap();

        let rz = module.get_function("___rz");
        assert!(rz.is_some());
    }

    #[test]
    fn test_translate_global_inserts_correct_mapping() {
        let context = Context::create();
        let module = context.create_module("test");
        let arr_ty = context.i8_type().array_type(6);
        let init = context.const_string(b"hello\0", false);
        let global = module.add_global(arr_ty, None, "greet");
        global.set_initializer(&init);
        global.set_linkage(Linkage::Internal);
        global.set_constant(true);

        let mut mapping = HashMap::new();
        let mut empty_tag_counter = 0;
        translate_global(
            &context,
            &module,
            global,
            &mut mapping,
            &mut empty_tag_counter,
        )
        .unwrap();

        assert!(mapping.contains_key("greet"));
        let new_global = &mapping["greet"];
        assert_eq!(
            new_global
                .get_name()
                .to_str()
                .expect("new global name should be utf8"),
            "res_hello"
        );
    }

    #[test]
    fn test_create_qubit_array() {
        let context = Context::create();
        let module = context.create_module("test");
        let fn_type = context.void_type().fn_type(&[], false);
        let entry_fn = module.add_function("entry", fn_type, None);
        let attr = context.create_string_attribute("required_num_qubits", "2");
        entry_fn.add_attribute(AttributeLoc::Function, attr);
        let _ = context.append_basic_block(entry_fn, "entry");
        let initialize_fn_type = context.void_type().fn_type(&[], false);
        let initialize_fn =
            module.add_function("__quantum__rt__initialize", initialize_fn_type, None);
        let builder = context.create_builder();
        let entry_block = entry_fn.get_first_basic_block().unwrap();
        builder.position_at_end(entry_block);
        let _ = builder.build_call(initialize_fn, &[], "");
        let _ = create_qubit_array(&context, &module, entry_fn);
        // If it doesn't panic, it's fine
    }

    #[test]
    fn test_free_all_qubits() {
        let context = Context::create();
        let module = context.create_module("test");
        let fn_type = context.void_type().fn_type(&[], false);
        let entry_fn = module.add_function("entry", fn_type, None);
        let attr = context.create_string_attribute("required_num_qubits", "2");
        entry_fn.add_attribute(AttributeLoc::Function, attr);
        let _ = context.append_basic_block(entry_fn, "entry");
        let initialize_fn_type = context.void_type().fn_type(&[], false);
        let initialize_fn =
            module.add_function("__quantum__rt__initialize", initialize_fn_type, None);
        let builder = context.create_builder();
        let entry_block = entry_fn.get_first_basic_block().unwrap();
        builder.position_at_end(entry_block);
        let _ = builder.build_call(initialize_fn, &[], "");
        let qubit_array = create_qubit_array(&context, &module, entry_fn).unwrap();
        free_all_qubits(&context, &module, entry_fn, qubit_array).unwrap();
        // If it doesn't panic, it's fine
    }

    #[test]
    fn test_build_result_global() {
        let context = Context::create();
        let (new_const, new_name) =
            build_result_global(&context, "my_label", "old_name", "TEST", None).unwrap();

        // Check new name format
        assert_eq!(new_name, "res_my_label");

        // Check encoded length (one-byte prefix + payload)
        let expected_len = "USER:TEST:my_label".len();
        assert_eq!(new_const.get_type().len() as usize, expected_len + 1);
    }

    #[test]
    fn test_build_result_global_empty_tag_name() {
        let context = Context::create();
        let (_, new_name) = build_result_global(&context, "", "old_name", "TEST", Some(2)).unwrap();
        assert_eq!(new_name, "res_empty_tag.2");
    }

    proptest! {
        #[test]
        fn prop_build_result_global_sanitizes_names(label in "[A-Za-z0-9_ ./:-]{0,64}") {
            let context = Context::create();
            let (_, new_name) = build_result_global(&context, &label, "old_name", "TEST", Some(1))
                .map_err(|err| TestCaseError::fail(format!("build_result_global failed unexpectedly: {err}")))?;

            if label.is_empty() {
                prop_assert_eq!(new_name, "res_empty_tag.1");
            } else {
                prop_assert!(new_name.starts_with("res_"));
                prop_assert!(new_name
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '.'));
            }
        }

        #[test]
        fn prop_build_result_global_is_stable_for_same_input(
            label in "[A-Za-z0-9_ ./:-]{0,32}",
            ty in prop_oneof![Just("RESULT"), Just("BOOL"), Just("INT"), Just("FLOAT"), Just("QIRARRAY"), Just("QIRTUPLE")],
            empty_tag_index in prop::option::of(0usize..8usize),
        ) {
            let context = Context::create();
            let (first_const, first_name) = build_result_global(&context, &label, "old_name", ty, empty_tag_index)
                .map_err(|err| TestCaseError::fail(format!("first build_result_global call failed unexpectedly: {err}")))?;
            let (second_const, second_name) = build_result_global(&context, &label, "old_name", ty, empty_tag_index)
                .map_err(|err| TestCaseError::fail(format!("second build_result_global call failed unexpectedly: {err}")))?;

            prop_assert_eq!(first_name, second_name);
            prop_assert_eq!(first_const.get_type().len(), second_const.get_type().len());
            let expected_len = create_cl_str(RESULT_TAG, ty, &label)
                .map_err(|err| TestCaseError::fail(format!("failed to encode expected CL string: {err}")))?
                .len();
            prop_assert_eq!(first_const.get_type().len() as usize, expected_len);

            #[cfg(not(windows))]
            prop_assert_eq!(
                first_const.print_to_string().to_string(),
                second_const.print_to_string().to_string()
            );
        }

        #[test]
        fn prop_build_result_global_empty_labels_get_distinct_names(
            first_idx in 0usize..20usize,
            second_idx in 0usize..20usize,
        ) {
            prop_assume!(first_idx != second_idx);
            let context = Context::create();
            let (_, first_name) = build_result_global(&context, "", "old_name", "TEST", Some(first_idx))
                .map_err(|err| TestCaseError::fail(format!("first empty label failed unexpectedly: {err}")))?;
            let (_, second_name) = build_result_global(&context, "", "old_name", "TEST", Some(second_idx))
                .map_err(|err| TestCaseError::fail(format!("second empty label failed unexpectedly: {err}")))?;
            prop_assert_ne!(first_name, second_name);
        }

        #[test]
        fn prop_build_result_global_length_boundary(label_len in 0usize..260usize) {
            let context = Context::create();
            let label = "a".repeat(label_len);
            let result = build_result_global(&context, &label, "old_name", "TEST", None);
            let encoded_len = "USER:TEST:".len().saturating_add(label_len);
            if encoded_len < 256 {
                prop_assert!(result.is_ok());
            } else {
                prop_assert!(result.is_err());
            }
        }

        #[test]
        fn prop_build_result_global_distinct_sanitized_labels_do_not_collide(
            first_label in "[A-Za-z0-9_ ./:-]{1,32}",
            second_label in "[A-Za-z0-9_ ./:-]{1,32}",
        ) {
            let first_sanitized = sanitize_label_for_global_name(&first_label);
            let second_sanitized = sanitize_label_for_global_name(&second_label);
            prop_assume!(first_sanitized != second_sanitized);

            let context = Context::create();
            let (_, first_name) = build_result_global(&context, &first_label, "old_name", "TEST", None)
                .map_err(|err| TestCaseError::fail(format!("first build_result_global call failed unexpectedly: {err}")))?;
            let (_, second_name) = build_result_global(&context, &second_label, "old_name", "TEST", None)
                .map_err(|err| TestCaseError::fail(format!("second build_result_global call failed unexpectedly: {err}")))?;

            prop_assert_ne!(first_name, second_name);
        }
    }

    #[test]
    fn test_handle_tuple_or_array_output_array() {
        fn test_array_output(length: u64, expected_tag: &str, name: &str) {
            let context = Context::create();
            let module = context.create_module("test");
            let builder = context.create_builder();

            // Create original global
            let arr_ty = context.i8_type().array_type(15);
            let init = context.const_string(format!("USER:RESULT:{name}\0").as_bytes(), false);
            let global = module.add_global(arr_ty, None, &format!("{name}_array"));
            global.set_initializer(&init);
            global.set_linkage(Linkage::Internal);
            global.set_constant(true);

            let mut global_mapping = HashMap::new();
            global_mapping.insert(format!("{name}_array"), global);

            // Create function and block
            let fn_type = context.void_type().fn_type(&[], false);
            let func = module.add_function("test_func", fn_type, None);
            let block = context.append_basic_block(func, "entry");
            builder.position_at_end(block);

            // Create array_record_output call instruction
            let length_val = context.i64_type().const_int(length, false);
            let gep = unsafe {
                builder
                    .build_gep(
                        arr_ty,
                        global.as_pointer_value(),
                        &[
                            context.i64_type().const_zero(),
                            context.i64_type().const_zero(),
                        ],
                        "gep",
                    )
                    .unwrap()
            };

            let record_fn_type = context
                .void_type()
                .fn_type(&[context.i64_type().into(), gep.get_type().into()], false);
            let record_fn =
                module.add_function("__quantum__rt__array_record_output", record_fn_type, None);
            let call = builder
                .build_call(record_fn, &[length_val.into(), gep.into()], "record_call")
                .unwrap();

            let instr = call.try_as_basic_value().unwrap_instruction();
            // Handle the output
            handle_tuple_or_array_output(
                &context,
                &module,
                instr,
                &mut global_mapping,
                "__quantum__rt__array_record_output",
            )
            .unwrap();

            // Check that output global mapping was updated
            let new_global = &global_mapping[&format!("{name}_array")];
            let new_name = new_global
                .get_name()
                .to_str()
                .expect("updated global name should be utf8");
            assert!(new_name.starts_with("res_"));
            assert_eq!(expected_tag, "QIRARRAY");
            let label =
                get_string_label(*new_global).expect("updated global should remain a string");
            assert!(label.contains(expected_tag));
            assert!(label.ends_with(name));

            // Verify print_int function was created for the array output
            let print_fn = module.get_function("print_int");
            assert!(print_fn.is_some());
        }

        test_array_output(0, "QIRARRAY", "empty");
        test_array_output(100, "QIRARRAY", "multi");
    }

    #[test]
    fn test_handle_tuple_or_array_output_tuple() {
        let context = Context::create();
        let module = context.create_module("test");
        let builder = context.create_builder();

        // Create original global for tuple
        let arr_ty = context.i8_type().array_type(15);
        let init = context.const_string(b"USER:RESULT:tuple\0", false);
        let global = module.add_global(arr_ty, None, "tuple_out");
        global.set_initializer(&init);
        global.set_linkage(Linkage::Internal);
        global.set_constant(true);

        let mut global_mapping = HashMap::new();
        global_mapping.insert("tuple_out".to_string(), global);

        // Create function and block
        let fn_type = context.void_type().fn_type(&[], false);
        let func = module.add_function("test_func", fn_type, None);
        let block = context.append_basic_block(func, "entry");
        builder.position_at_end(block);

        // Create tuple_record_output call instruction
        let length = context.i64_type().const_int(2, false); // Tuple size
        let gep = unsafe {
            builder
                .build_gep(
                    arr_ty,
                    global.as_pointer_value(),
                    &[
                        context.i64_type().const_zero(),
                        context.i64_type().const_zero(),
                    ],
                    "gep",
                )
                .unwrap()
        };

        let record_fn_type = context
            .void_type()
            .fn_type(&[context.i64_type().into(), gep.get_type().into()], false);
        let record_fn =
            module.add_function("__quantum__rt__tuple_record_output", record_fn_type, None);
        let call = builder
            .build_call(record_fn, &[length.into(), gep.into()], "record_call")
            .unwrap();

        let instr = call.try_as_basic_value().unwrap_instruction();
        // Handle the output
        handle_tuple_or_array_output(
            &context,
            &module,
            instr,
            &mut global_mapping,
            "__quantum__rt__tuple_record_output",
        )
        .unwrap();

        // Check that output global mapping was updated
        let new_global = &global_mapping["tuple_out"];
        let new_name = new_global
            .get_name()
            .to_str()
            .expect("updated global name should be utf8");
        assert!(new_name.starts_with("res_"));
        let label = get_string_label(*new_global).expect("updated global should remain a string");
        assert!(label.contains("QIRTUPLE"));
        assert!(label.ends_with("tuple"));
    }

    #[test]
    fn test_parse_gep() {
        let context = Context::create();
        let builder = context.create_builder();
        let module = context.create_module("test");

        // Create a global variable
        let arr_ty = context.i8_type().array_type(10);
        let init = context.const_string(b"test\0", false);
        let global = module.add_global(arr_ty, None, "test_global");
        global.set_initializer(&init);

        // Create a function to test in
        let fn_type = context.void_type().fn_type(&[], false);
        let func = module.add_function("test_func", fn_type, None);
        let block = context.append_basic_block(func, "entry");
        builder.position_at_end(block);

        // Build GEP instruction
        let gep = unsafe {
            builder
                .build_gep(
                    arr_ty,
                    global.as_pointer_value(),
                    &[
                        context.i32_type().const_zero(),
                        context.i32_type().const_zero(),
                    ],
                    "gep",
                )
                .unwrap()
        };

        // Parse the GEP
        let global_name = parse_gep(gep.as_basic_value_enum()).unwrap();
        assert_eq!(global_name, "test_global");
    }

    #[test]
    fn test_parse_gep_named_non_gep_pointer_returns_pointer_name() {
        let context = Context::create();
        let module = context.create_module("test");
        let builder = context.create_builder();

        let fn_type = context.void_type().fn_type(&[], false);
        let func = module.add_function("test_func", fn_type, None);
        let block = context.append_basic_block(func, "entry");
        builder.position_at_end(block);

        let ptr = builder
            .build_alloca(context.i8_type(), "scratch")
            .expect("alloca should succeed");

        let parsed_name = parse_gep(ptr.as_basic_value_enum()).expect("named pointer should parse");
        assert_eq!(parsed_name, "scratch");
    }

    #[test]
    fn test_parse_gep_unnamed_pointer_errors() {
        let context = Context::create();
        let module = context.create_module("test");
        let builder = context.create_builder();

        let fn_type = context.void_type().fn_type(&[], false);
        let func = module.add_function("test_func", fn_type, None);
        let block = context.append_basic_block(func, "entry");
        builder.position_at_end(block);

        let ptr = builder
            .build_alloca(context.i8_type(), "")
            .expect("alloca should succeed");

        let err = parse_gep(ptr.as_basic_value_enum()).expect_err("unnamed pointer should fail");
        assert_eq!(err, "Pointer does not reference a named global value");
    }

    #[test]
    fn test_parse_gep_unnamed_constant_string_global_returns_label() {
        let ll_text = r#"
@0 = private constant [4 x i8] c"tag\00"

declare void @use(ptr)

define void @test_func() {
entry:
  call void @use(ptr getelementptr inbounds ([4 x i8], ptr @0, i64 0, i64 0))
  ret void
}
"#;

        let context = Context::create();
        let module = crate::create_module_from_ir_text(&context, ll_text, "gep")
            .expect("Failed to parse inline IR");
        let func = module
            .get_function("test_func")
            .expect("test function should exist");
        let call_instr = func
            .get_first_basic_block()
            .expect("entry block should exist")
            .get_first_instruction()
            .expect("call instruction should exist");
        let operand = match call_instr
            .get_operand(0)
            .expect("call should have pointer operand")
        {
            inkwell::values::Operand::Value(value) => value,
            inkwell::values::Operand::Block(_) => {
                unreachable!("expected value operand")
            }
        };

        let parsed_name = parse_gep(operand).expect("constant string GEP should resolve a label");
        assert_eq!(parsed_name, "tag");
    }

    #[test]
    fn test_parse_gep_empty_constant_string_global_errors() {
        let ll_text = r#"
@0 = private constant [1 x i8] c"\00"

declare void @use(ptr)

define void @test_func() {
entry:
  call void @use(ptr getelementptr inbounds ([1 x i8], ptr @0, i64 0, i64 0))
  ret void
}
"#;

        let context = Context::create();
        let module = crate::create_module_from_ir_text(&context, ll_text, "gep_empty_label")
            .expect("Failed to parse inline IR");
        let func = module
            .get_function("test_func")
            .expect("test function should exist");
        let call_instr = func
            .get_first_basic_block()
            .expect("entry block should exist")
            .get_first_instruction()
            .expect("call instruction should exist");
        let operand = match call_instr
            .get_operand(0)
            .expect("call should have pointer operand")
        {
            inkwell::values::Operand::Value(value) => value,
            inkwell::values::Operand::Block(_) => {
                unreachable!("expected value operand")
            }
        };

        let err = parse_gep(operand).expect_err("empty constant string labels should be ignored");
        assert_eq!(err, "Pointer does not reference a named global value");
    }

    #[test]
    fn test_parse_gep_named_constant_expression_global_returns_global_name() {
        let ll_text = r#"
@named_global = private constant [6 x i8] c"value\00"

declare void @use(ptr)

define void @test_func() {
entry:
  call void @use(ptr getelementptr inbounds ([6 x i8], ptr @named_global, i64 0, i64 0))
  ret void
}
"#;

        let context = Context::create();
        let module = crate::create_module_from_ir_text(&context, ll_text, "gep_named")
            .expect("Failed to parse inline IR");
        let func = module
            .get_function("test_func")
            .expect("test function should exist");
        let call_instr = func
            .get_first_basic_block()
            .expect("entry block should exist")
            .get_first_instruction()
            .expect("call instruction should exist");
        let operand = match call_instr
            .get_operand(0)
            .expect("call should have pointer operand")
        {
            inkwell::values::Operand::Value(value) => value,
            inkwell::values::Operand::Block(_) => {
                unreachable!("expected value operand")
            }
        };

        let parsed_name =
            parse_gep(operand).expect("named constant-expression GEP should resolve a global name");
        assert_eq!(parsed_name, "named_global");
    }

    #[test]
    fn test_parse_gep_ignores_percent_prefixed_llvm_names() {
        let ll_text = r"
declare void @use(ptr)

define void @test_func() {
entry:
  %0 = alloca i8, align 1
  call void @use(ptr %0)
  ret void
}
";

        let context = Context::create();
        let module = crate::create_module_from_ir_text(&context, ll_text, "gep_percent_name")
            .expect("Failed to parse inline IR");
        let func = module
            .get_function("test_func")
            .expect("test function should exist");
        let call_instr = func
            .get_first_basic_block()
            .expect("entry block should exist")
            .get_first_instruction()
            .expect("first instruction should exist")
            .get_next_instruction()
            .expect("call instruction should exist");
        let operand = match call_instr
            .get_operand(0)
            .expect("call should have pointer operand")
        {
            inkwell::values::Operand::Value(value) => value,
            inkwell::values::Operand::Block(_) => {
                unreachable!("expected value operand")
            }
        };

        let err =
            parse_gep(operand).expect_err("percent-prefixed LLVM SSA names should be ignored");
        assert_eq!(err, "Pointer does not reference a named global value");
    }

    fn get_qir_bytes(ll_path: &Path) -> Vec<u8> {
        let ll = fs::read_to_string(ll_path).expect("Failed to read input LLVM IR file");
        qir_ll_to_bc(&ll).expect("Failed to convert LLVM IR to bitcode")
    }

    fn build_declared_call_fixture<'ctx>(
        context: &'ctx Context,
        module_name: &str,
        decl_name: &str,
    ) -> (Module<'ctx>, FunctionValue<'ctx>, InstructionValue<'ctx>) {
        let module = context.create_module(module_name);
        let builder = context.create_builder();
        let fn_type = context.void_type().fn_type(&[], false);
        let defined_fn = module.add_function("defined_fn", fn_type, None);
        let entry = context.append_basic_block(defined_fn, "entry");
        builder.position_at_end(entry);

        let decl = module.add_function(decl_name, fn_type, None);
        let call_instr = builder
            .build_call(decl, &[], "fixture_call")
            .expect("call should build")
            .try_as_basic_value()
            .unwrap_instruction();

        (module, defined_fn, call_instr)
    }

    fn run_native_qir_to_qis_call<'ctx>(
        context: &'ctx Context,
        module: &Module<'ctx>,
        call_instr: InstructionValue<'ctx>,
        fn_name: &str,
        defined_fn: FunctionValue<'ctx>,
        passthrough_calls: &BTreeSet<String>,
    ) -> Result<(), String> {
        native_qir_to_qis_call(
            context,
            module,
            call_instr,
            fn_name,
            defined_fn,
            false,
            0,
            passthrough_calls,
        )
    }

    #[test]
    fn test_ir_fn_main_errors() {
        let ll_path = Path::new("tests/data/bad/ir_fn_main.ll");
        let qir_bytes = get_qir_bytes(ll_path);

        qir_qis::qir_to_qis(qir_bytes.into(), 2, "aarch64", None)
            .expect_err("IR-defined main helper should be rejected");
    }

    #[test]
    fn test_unknown_fn_errors() {
        let ll_path = Path::new("tests/data/bad/mz_to_creg_bit.ll");
        let qir_bytes = get_qir_bytes(ll_path);

        qir_qis::validate_qir(qir_bytes.clone().into(), None)
            .expect_err("invalid QIR should fail validation");
        qir_qis::qir_to_qis(qir_bytes.into(), 2, "aarch64", None)
            .expect_err("invalid QIR should fail translation");
    }

    #[test]
    fn test_native_qir_to_qis_call_rejects_unknown_external_qis_decl() {
        let context = Context::create();
        let (module, defined_fn, call_instr) =
            build_declared_call_fixture(&context, "test", "__quantum__qis__mystery__body");

        let err = run_native_qir_to_qis_call(
            &context,
            &module,
            call_instr,
            "__quantum__qis__mystery__body",
            defined_fn,
            &BTreeSet::new(),
        )
        .expect_err("unknown external declaration should fail");
        assert!(err.contains("Unsupported function call"));
    }

    #[test]
    fn test_native_qir_to_qis_call_rejects_internal_helper_in_non_internal_function() {
        let context = Context::create();
        let (module, defined_fn, call_instr) =
            build_declared_call_fixture(&context, "test", "___qalloc");

        let err = run_native_qir_to_qis_call(
            &context,
            &module,
            call_instr,
            "___qalloc",
            defined_fn,
            &BTreeSet::new(),
        )
        .expect_err("non-internal helper should not call compiler-internal functions");
        assert!(err.contains("Unexpected call to internal function"));
    }

    #[test]
    fn test_native_qir_to_qis_call_allows_internal_calls_in_generated_helpers() {
        let context = Context::create();
        for name in [INIT_QARRAY_FN, "qir_qis.generated"] {
            let (module, defined_fn, call_instr) =
                build_declared_call_fixture(&context, "test", "___qalloc");
            defined_fn.as_global_value().set_name(name);
            run_native_qir_to_qis_call(
                &context,
                &module,
                call_instr,
                "___qalloc",
                defined_fn,
                &BTreeSet::new(),
            )
            .expect("generated helpers may call internal functions");
        }
    }

    #[test]
    fn test_native_qir_to_qis_call_rejects_reserved_passthrough_names() {
        let context = Context::create();

        for reserved_name in RESERVED_PASSTHROUGH_EXACT_NAMES
            .iter()
            .copied()
            .filter(|name| !RESERVED_NAMES_REJECTED_AS_INTERNAL_CALLS.contains(name))
        {
            let (module, defined_fn, call_instr) =
                build_declared_call_fixture(&context, reserved_name, reserved_name);
            let passthrough_calls = BTreeSet::from([reserved_name.to_string()]);

            let err = run_native_qir_to_qis_call(
                &context,
                &module,
                call_instr,
                reserved_name,
                defined_fn,
                &passthrough_calls,
            )
            .expect_err("reserved pass-through names should fail in helper bodies");

            assert!(err.contains(&format!(
                "Pass-through function `{reserved_name}` uses a reserved converter output name"
            )));
        }
    }

    #[test]
    fn test_native_qir_to_qis_call_rejects_allowlisted_internal_runtime_names() {
        let context = Context::create();

        for reserved_name in RESERVED_NAMES_REJECTED_AS_INTERNAL_CALLS {
            let (module, defined_fn, call_instr) =
                build_declared_call_fixture(&context, reserved_name, reserved_name);
            let passthrough_calls = BTreeSet::from([reserved_name.to_string()]);

            let err = run_native_qir_to_qis_call(
                &context,
                &module,
                call_instr,
                reserved_name,
                defined_fn,
                &passthrough_calls,
            )
            .expect_err("allow-listed internal runtime names should still fail in helper bodies");

            assert!(err.contains(&format!(
                "Unexpected call to internal function: {reserved_name}"
            )));
        }
    }

    #[test]
    fn test_native_qir_to_qis_call_allows_allowlisted_ir_defined_helper() {
        let context = Context::create();
        let module = context.create_module("test");
        let builder = context.create_builder();
        let fn_type = context.void_type().fn_type(&[], false);

        let defined_fn = module.add_function("defined_fn", fn_type, None);
        let entry = context.append_basic_block(defined_fn, "entry");
        builder.position_at_end(entry);

        let helper = module.add_function("__quantum__qis__h__body", fn_type, None);
        let helper_entry = context.append_basic_block(helper, "entry");
        builder.position_at_end(helper_entry);
        let _ = builder.build_return(None);

        builder.position_at_end(entry);
        let call = builder
            .build_call(helper, &[], "helper_call")
            .expect("call should build");

        let passthrough_calls = BTreeSet::from(["__quantum__qis__h__body".to_string()]);
        run_native_qir_to_qis_call(
            &context,
            &module,
            call.try_as_basic_value().unwrap_instruction(),
            "__quantum__qis__h__body",
            defined_fn,
            &passthrough_calls,
        )
        .expect("IR-defined helper should not fail due to pass-through allow-list membership");
    }

    #[test]
    fn test_process_ir_defined_q_fns_skips_entry_function() {
        let context = Context::create();
        let module = context.create_module("test");
        let builder = context.create_builder();
        let fn_type = context.void_type().fn_type(&[], false);

        let unknown_decl = module.add_function("__quantum__qis__mystery__body", fn_type, None);
        let entry_fn = module.add_function("Entry_Point_Name", fn_type, None);
        let attr = context.create_string_attribute("required_num_qubits", "1");
        entry_fn.add_attribute(AttributeLoc::Function, attr);
        let entry_block = context.append_basic_block(entry_fn, "entry");
        builder.position_at_end(entry_block);
        let _ = builder
            .build_call(unknown_decl, &[], "unknown_call")
            .expect("call should build");
        let _ = builder.build_return(None);

        process_ir_defined_q_fns(&context, &module, entry_fn, false, &BTreeSet::new())
            .expect("entry function should be excluded from IR-defined helper processing");
    }

    #[test]
    fn test_process_ir_defined_q_fns_visits_multiblock_helpers() {
        let context = Context::create();
        let module = context.create_module("test");
        let builder = context.create_builder();
        let fn_type = context.void_type().fn_type(&[], false);
        let entry_fn = module.add_function("entry", fn_type, None);
        let helper = module.add_function("helper", fn_type, None);
        let first = context.append_basic_block(helper, "first");
        let second = context.append_basic_block(helper, "second");
        let unknown = module.add_function("unknown", fn_type, None);
        builder.position_at_end(first);
        builder.build_unconditional_branch(second).unwrap();
        builder.position_at_end(second);
        builder.build_call(unknown, &[], "").unwrap();
        builder.build_return(None).unwrap();

        let error = process_ir_defined_q_fns(&context, &module, entry_fn, true, &BTreeSet::new())
            .expect_err("calls in multi-block helpers must be checked");
        assert!(
            error.contains("Unsupported function call: unknown"),
            "{error}"
        );
    }

    #[test]
    fn test_prune_unused_ir_qis_helpers_keeps_declarations() {
        let context = Context::create();
        let module = context.create_module("test");
        let fn_type = context.void_type().fn_type(&[], false);

        let decl = module.add_function("__quantum__qis__h__body", fn_type, None);
        prune_unused_ir_qis_helpers(&module);

        assert!(
            module.get_function("__quantum__qis__h__body").is_some(),
            "unused declarations should not be pruned"
        );
        assert_eq!(
            decl.count_basic_blocks(),
            0,
            "the retained helper should remain a declaration"
        );
    }

    #[test]
    fn test_missing_label_errors() {
        let ll_path = Path::new("tests/data/bad/pytket_qir_12.ll");
        let qir_bytes = get_qir_bytes(ll_path);

        qir_qis::qir_to_qis(qir_bytes.into(), 2, "aarch64", None)
            .expect_err("unsupported QIR should fail translation");
    }

    #[test]
    fn test_barrier_invalid_fails_validation() {
        let ll_path = Path::new("tests/data/bad/barrier_invalid.ll");
        let qir_bytes = get_qir_bytes(ll_path);

        assert!(qir_qis::validate_qir(qir_bytes.into(), None).is_err());
    }

    #[test]
    fn test_get_string_label() {
        let context = Context::create();
        let module = context.create_module("test");

        let arr_ty = context.i8_type().array_type(20);
        let init = context.const_string(b"USER:RESULT:my_label\0", false);
        let global = module.add_global(arr_ty, None, "my_global");
        global.set_initializer(&init);

        let label = get_string_label(global).unwrap();
        assert_eq!(label, "USER:RESULT:my_label");
    }

    #[test]
    fn test_get_string_label_empty() {
        let context = Context::create();
        let module = context.create_module("test");

        let arr_ty = context.i8_type().array_type(1);
        let init = context.const_string(b"\0", false);
        let global = module.add_global(arr_ty, None, "empty_global");
        global.set_initializer(&init);

        let label = get_string_label(global).unwrap();
        assert_eq!(label, "");
    }

    macro_rules! conversion_cases {
        ($item:item) => {
            #[rstest]
            // Base profile tests
            #[case("tests/data/base_native_only.ll")]
            #[case("tests/data/base.ll")]
            #[case("tests/data/base-16.ll")]
            #[case("tests/data/base_array.ll")]
            #[case("tests/data/barrier.ll")]
            #[case("tests/data/barrier_multi.ll")]
            #[case("tests/data/mz_leaked.ll")]
            // Adaptive profile tests
            #[case("tests/data/adaptive.ll")]
            #[case("tests/data/adaptive_ir_fns.ll")]
            #[case("tests/data/adaptive_iter.ll")]
            #[case("tests/data/adaptive_iter_fn.ll")]
            #[case("tests/data/adaptive_cond_loop.ll")]
            #[case("tests/data/adaptive_multi_ret.ll")]
            #[case("tests/data/dynamic_qubit_alloc.ll")]
            #[case("tests/data/dynamic_qubit_alloc_checked.ll")]
            #[case("tests/data/dynamic_qubit_array_checked.ll")]
            #[case("tests/data/dynamic_qubit_array_ssa.ll")]
            #[case("tests/data/dynamic_result_alloc.ll")]
            #[case("tests/data/dynamic_result_array.ll")]
            #[case("tests/data/dynamic_result_mixed_array_output.ll")]
            // QIR 2.0 (opaque pointers) tests
            #[case("tests/data/qir2_base.ll")]
            #[case("tests/data/qir2_adaptive.ll")]
            // Infinite loop test
            #[case("tests/data/bad/inf_loop.ll")]
            // RNG and get shot number test with Adaptive-profile switch
            #[case("tests/data/ArithOps_switch.ll")]
            #[trace]
            $item
        };
    }

    #[cfg(not(windows))]
    conversion_cases! {
    fn test_snapshot_conversion(#[case] llpath: &str) {
        use insta::Settings;

        let ll_path = Path::new(llpath);
        let qir_bytes = get_qir_bytes(ll_path);
        let qis_bytes = crate::qir_to_qis(&qir_bytes, 2, "aarch64", None)
            .expect("fixture should translate to QIS");

        let context = Context::create();
        let qis_text = crate::parse_bitcode_module(&context, &qis_bytes, "qis_module")
            .expect("Compiled QIS bitcode should parse");

        let mut settings = Settings::clone_current();
        settings.set_prepend_module_to_snapshot(false);
        settings.set_snapshot_path("../tests/snaps");

        let filename = llpath.split('/').skip(2).collect::<Vec<_>>().join("/");

        settings.bind(|| {
            insta::with_settings!({filters => vec![
                (r#"@gen_version = local_unnamed_addr global \[[0-9]+ x i8\] c"[^"]+", section ",generator""#,
                  r#"@gen_version = local_unnamed_addr global [5 x i8] c"0.0.0", section ",generator""#),
            ]}, {
                insta::assert_snapshot!(filename, qis_text.to_string());
            });
        });
    }}

    #[cfg(windows)]
    conversion_cases! {
    // Windows runs this as a smoke test instead of snapshot matching because
    // broad cross-target (`aarch64`) optimized codegen in CI has shown backend
    // instability and non-deterministic output differences. Re-checked on
    // Windows Arm64 on March 23, 2026: the new dynamic-allocation fixtures are
    // stable under this `-O0`/`native` conversion+parse path, and the remaining
    // instability is in the broader optimized Windows codegen path rather than
    // in dynamic qubit/result lowering specifically.
    fn test_snapshot_conversion_windows_smoke(#[case] llpath: &str) {
        let ll_path = Path::new(llpath);
        let qir_bytes = get_qir_bytes(ll_path);
        // Keep this as a pure conversion/parsing smoke test on Windows.
        // TargetMachine creation for optimized native codegen can be unstable
        // on some Windows LLVM environments and cause access violations.
        let qis_bytes = crate::qir_to_qis(&qir_bytes, 0, "native", None)
            .expect("fixture should translate to QIS on Windows");

        let context = Context::create();
        let parsed = crate::parse_bitcode_module(&context, &qis_bytes, "qis_module")
            .expect("Compiled QIS bitcode should parse on Windows");
        assert!(parsed.get_function("qmain").is_some());
    }}

    #[cfg(windows)]
    #[test]
    fn test_snapshot_conversion_windows_optimized_x86_64_smoke() {
        let ll_path = Path::new("tests/data/base.ll");
        let qir_bytes = get_qir_bytes(ll_path);
        let qis_bytes = crate::qir_to_qis(&qir_bytes, 1, "x86-64", None)
            .expect("optimized Windows x86-64 conversion should succeed");

        let context = Context::create();
        let parsed = crate::parse_bitcode_module(&context, &qis_bytes, "qis_module")
            .expect("optimized Windows QIS bitcode should parse");
        assert!(parsed.get_function("qmain").is_some());
    }
}
