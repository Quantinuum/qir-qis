//! Result storage shared by scalar and array lowering.
//!
//! Entry-only static results can use SSA or invocation-local slots. Other
//! static results index a private table, and dynamic results own heap slots.
#![allow(
    clippy::expect_used,
    reason = "builder operations construct fixed, internally checked LLVM helper layouts"
)]

use std::collections::{BTreeSet, HashMap, HashSet};
use std::ops::Range;

use inkwell::{
    AddressSpace, IntPredicate,
    attributes::{Attribute, AttributeLoc},
    basic_block::BasicBlock,
    builder::Builder,
    context::Context,
    module::{Linkage, Module},
    types::FunctionType,
    values::{
        AsValueRef, BasicValue, CallSiteValue, FunctionValue, InstructionOpcode, InstructionValue,
        LLVMTailCallKind, PointerValue,
    },
};

use crate::{
    aux::{
        build_dynamic_array_loop, build_pointer_array_release_helper, build_ptr_is_null,
        ensure_out_err_success,
    },
    convert::{build_panic_with_message, get_or_create_function, get_required_num_results},
};

pub const STATIC_RESULTS: &str = "qir_qis.static_results";

/// The QIR result contract is shared by admission and lowering selection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResultOp {
    Allocate,
    Release,
    ArrayAllocate,
    ArrayRelease,
    ArrayOutput,
    Read,
    Write,
    Output,
    Measure,
    MeasureAlias,
    MeasureReset,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ScalarAccess {
    Measure,
    Write,
    Read,
}

impl ResultOp {
    const ALL: [(&str, Self); 11] = [
        ("__quantum__rt__result_allocate", Self::Allocate),
        ("__quantum__rt__result_release", Self::Release),
        ("__quantum__rt__result_array_allocate", Self::ArrayAllocate),
        ("__quantum__rt__result_array_release", Self::ArrayRelease),
        (
            "__quantum__rt__result_array_record_output",
            Self::ArrayOutput,
        ),
        ("__quantum__rt__read_result", Self::Read),
        ("__quantum__rt__write_result", Self::Write),
        ("__quantum__rt__result_record_output", Self::Output),
        ("__quantum__qis__mz__body", Self::Measure),
        ("__quantum__qis__m__body", Self::MeasureAlias),
        ("__quantum__qis__mresetz__body", Self::MeasureReset),
    ];

    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL
            .iter()
            .find_map(|(candidate, op)| (*candidate == name).then_some(*op))
    }

    fn signature(self, ctx: &Context) -> FunctionType<'_> {
        let ptr = ctx.ptr_type(AddressSpace::default());
        match self {
            Self::Allocate => ptr.fn_type(&[ptr.into()], false),
            Self::Release => ctx.void_type().fn_type(&[ptr.into()], false),
            Self::ArrayAllocate | Self::ArrayOutput => ctx
                .void_type()
                .fn_type(&[ctx.i64_type().into(), ptr.into(), ptr.into()], false),
            Self::ArrayRelease => ctx
                .void_type()
                .fn_type(&[ctx.i64_type().into(), ptr.into()], false),
            Self::Read => ctx.bool_type().fn_type(&[ptr.into()], false),
            Self::Write => ctx
                .void_type()
                .fn_type(&[ctx.bool_type().into(), ptr.into()], false),
            Self::Output | Self::Measure | Self::MeasureAlias | Self::MeasureReset => {
                ctx.void_type().fn_type(&[ptr.into(), ptr.into()], false)
            }
        }
    }

    pub fn capability_error(
        self,
        name: &str,
        flags: crate::aux::CapabilityFlags,
    ) -> Option<String> {
        let requirement = match self {
            Self::Write if !flags.writable_results => "`writable_results=true`",
            Self::ArrayOutput if !flags.arrays => "`arrays=true`",
            Self::ArrayAllocate | Self::ArrayRelease
                if !flags.arrays || !flags.dynamic_result_management =>
            {
                "both `arrays=true` and `dynamic_result_management=true`"
            }
            Self::Allocate | Self::Release if !flags.dynamic_result_management => {
                "`dynamic_result_management=true`"
            }
            Self::Allocate
            | Self::Release
            | Self::ArrayAllocate
            | Self::ArrayRelease
            | Self::ArrayOutput
            | Self::Read
            | Self::Write
            | Self::Output
            | Self::Measure
            | Self::MeasureAlias
            | Self::MeasureReset => return None,
        };
        Some(format!("{name} requires {requirement}"))
    }

    pub(crate) const fn scalar_access(self) -> Option<(ScalarAccess, u32)> {
        match self {
            Self::Read | Self::Output => Some((ScalarAccess::Read, 0)),
            Self::Write => Some((ScalarAccess::Write, 1)),
            Self::Measure | Self::MeasureAlias | Self::MeasureReset => {
                Some((ScalarAccess::Measure, 1))
            }
            Self::Allocate
            | Self::Release
            | Self::ArrayAllocate
            | Self::ArrayRelease
            | Self::ArrayOutput => None,
        }
    }

    pub(crate) fn result_operand(self) -> Option<u32> {
        self.scalar_access().map(|(_, index)| index)
    }

    const fn tag_operand(self) -> Option<u32> {
        match self {
            Self::Output => Some(1),
            Self::ArrayOutput => Some(2),
            Self::Allocate
            | Self::Release
            | Self::ArrayAllocate
            | Self::ArrayRelease
            | Self::Read
            | Self::Write
            | Self::Measure
            | Self::MeasureAlias
            | Self::MeasureReset => None,
        }
    }

    pub const fn is_array(self) -> bool {
        matches!(
            self,
            Self::ArrayAllocate | Self::ArrayRelease | Self::ArrayOutput
        )
    }
}

/// Unlike Inkwell's type-filtered accessor, this exposes mismatched direct calls
/// so admission can reject them before any operand conversions occur.
fn direct_callee(call: CallSiteValue<'_>) -> Option<FunctionValue<'_>> {
    // SAFETY: `call` is a live call instruction; FunctionValue::new checks its kind.
    unsafe { FunctionValue::new(llvm_sys::core::LLVMGetCalledValue(call.as_value_ref())) }
}

pub fn snapshot_calls<'ctx>(
    module: &Module<'ctx>,
) -> Vec<(FunctionValue<'ctx>, InstructionValue<'ctx>)> {
    let mut calls = Vec::new();
    for function in module.get_functions() {
        for block in function.get_basic_blocks() {
            for instruction in block.get_instructions() {
                if CallSiteValue::try_from(instruction).is_ok() {
                    calls.push((function, instruction));
                }
            }
        }
    }
    calls
}

pub fn validate_call_graph(module: &Module<'_>) -> Result<(), String> {
    let mut callees = HashMap::<_, Vec<_>>::new();
    for caller in module.get_functions() {
        for block in caller.get_basic_blocks() {
            // The call graph and lowering only support ordinary calls.
            let terminator = block.get_terminator().map(InstructionValue::get_opcode);
            if terminator == Some(InstructionOpcode::Invoke) {
                return Err("Unsupported LLVM instruction: invoke".into());
            }
            if terminator == Some(InstructionOpcode::CallBr) {
                return Err("Unsupported LLVM instruction: callbr".into());
            }
            for instruction in block.get_instructions() {
                if let Ok(call) = CallSiteValue::try_from(instruction) {
                    // Lowering requires direct calls; unresolved targets could hide cycles.
                    let callee = direct_callee(call)
                        .ok_or("Function call target must be a direct function")?;
                    callees.entry(caller).or_default().push(callee);
                }
            }
        }
    }

    let mut active = HashSet::new();
    let mut completed = HashSet::new();
    for root in module.get_functions() {
        // Use an explicit DFS stack so long valid call chains cannot overflow
        // the Rust stack. Check every function, including unreachable helpers.
        let mut pending = vec![(root, false)];
        while let Some((function, exiting)) = pending.pop() {
            if exiting {
                active.remove(&function);
                completed.insert(function);
            } else if !completed.contains(&function) {
                if !active.insert(function) {
                    return Err(format!(
                        "Recursive call cycle involving `{}`",
                        function.get_name().to_string_lossy()
                    ));
                }
                pending.push((function, true));
                if let Some(children) = callees.get(&function) {
                    pending.extend(children.iter().map(|&callee| (callee, false)));
                }
            }
        }
    }
    Ok(())
}

fn remove_effect_attributes(count: u32, mut remove: impl FnMut(AttributeLoc, u32)) {
    for name in [
        "memory",
        "readnone",
        "readonly",
        "writeonly",
        "argmemonly",
        "inaccessiblememonly",
        "inaccessiblemem_or_argmemonly",
        "nofree",
        "nosync",
        "speculatable",
        "willreturn",
    ] {
        let kind = Attribute::get_named_enum_kind_id(name);
        if kind != 0 {
            remove(AttributeLoc::Function, kind);
        }
    }
    for index in 0..count {
        for name in ["readonly", "writeonly", "readnone"] {
            let kind = Attribute::get_named_enum_kind_id(name);
            if kind != 0 {
                remove(AttributeLoc::Param(index), kind);
            }
        }
    }
}

/// Result reads cache state and overwrites release old futures. Their callers
/// must not retain the input QIR's narrower memory or progress promises.
pub fn clear_result_effect_attributes(
    ctx: &Context,
    module: &Module<'_>,
    calls: &[(FunctionValue<'_>, InstructionValue<'_>)],
) {
    let mut callers = HashMap::<_, Vec<_>>::new();
    let mut pending = Vec::new();
    for &(function, instruction) in calls {
        if let Ok(call) = CallSiteValue::try_from(instruction)
            && let Some(callee) = direct_callee(call)
        {
            callers.entry(callee).or_default().push(function);
            if callee
                .get_name()
                .to_str()
                .ok()
                .and_then(ResultOp::from_name)
                .is_some()
            {
                pending.push(function);
            }
        }
    }
    // Reused downstream declarations also acquire calls from the slot helpers.
    for (name, _) in downstream_symbols(ctx) {
        if let Some(function) = module.get_function(name) {
            pending.push(function);
        }
    }
    let mut affected = HashSet::new();
    while let Some(function) = pending.pop() {
        if affected.insert(function)
            && let Some(parents) = callers.get(&function)
        {
            pending.extend(parents);
        }
    }
    for function in &affected {
        remove_effect_attributes(function.count_params(), |loc, kind| {
            function.remove_enum_attribute(loc, kind);
        });
    }
    for &(_, instruction) in calls {
        if let Ok(call) = CallSiteValue::try_from(instruction)
            && direct_callee(call).is_some_and(|callee| affected.contains(&callee))
        {
            remove_effect_attributes(call.count_arguments(), |loc, kind| {
                call.remove_enum_attribute(loc, kind);
            });
        }
    }
}

pub fn validate_input_symbols(ctx: &Context, module: &Module<'_>) -> Result<(), String> {
    validate_alias_symbols(ctx, module)?;
    validate_heap_runtime_symbols(module)?;
    for global in module.get_globals() {
        if global
            .get_name()
            .to_str()
            .ok()
            .and_then(ResultOp::from_name)
            .is_some()
        {
            return Err(format!(
                "QIR result function must be an external declaration: {}",
                global.get_name().to_string_lossy()
            ));
        }
        if global.get_name().to_bytes().starts_with(b"qir_qis.") {
            return Err("Input QIR must not define internal result storage globals".into());
        }
    }
    for function in module.get_functions() {
        if let Some(op) = function
            .get_name()
            .to_str()
            .ok()
            .and_then(ResultOp::from_name)
        {
            let name = function.get_name().to_string_lossy();
            if function.count_basic_blocks() != 0 {
                return Err(format!(
                    "QIR result function must be an external declaration: {name}"
                ));
            }
            if function.get_type() != op.signature(ctx) {
                let kind = if op.result_operand().is_some() {
                    "result"
                } else {
                    "RT"
                };
                return Err(format!("Malformed QIR {kind} function declaration: {name}"));
            }
        }
        if function.get_name().to_bytes().starts_with(b"qir_qis.") {
            return Err(format!(
                "Input QIR must not define internal helper function: {}",
                function.get_name().to_string_lossy()
            ));
        }
    }
    validate_downstream_result_symbols(ctx, module)
}

fn downstream_symbols(ctx: &Context) -> [(&str, FunctionType<'_>); 9] {
    let ptr = ctx.ptr_type(AddressSpace::default());
    [
        ("heap_alloc", ptr.fn_type(&[ctx.i64_type().into()], false)),
        ("heap_free", ctx.void_type().fn_type(&[ptr.into()], false)),
        (
            "___reset",
            ctx.void_type().fn_type(&[ctx.i64_type().into()], false),
        ),
        (
            "panic",
            ctx.void_type()
                .fn_type(&[ctx.i32_type().into(), ptr.into()], false),
        ),
        (
            "___read_future_bool",
            ctx.bool_type().fn_type(&[ctx.i64_type().into()], false),
        ),
        (
            "___dec_future_refcount",
            ctx.void_type().fn_type(&[ctx.i64_type().into()], false),
        ),
        (
            "___lazy_measure",
            ctx.i64_type().fn_type(&[ctx.i64_type().into()], false),
        ),
        (
            "print_bool",
            ctx.void_type().fn_type(
                &[ptr.into(), ctx.i64_type().into(), ctx.bool_type().into()],
                false,
            ),
        ),
        (
            "print_bool_arr",
            ctx.void_type()
                .fn_type(&[ptr.into(), ctx.i64_type().into(), ptr.into()], false),
        ),
    ]
}

fn validate_downstream_result_symbols(ctx: &Context, module: &Module<'_>) -> Result<(), String> {
    for (name, ty) in downstream_symbols(ctx) {
        if module.get_global(name).is_some()
            || module
                .get_function(name)
                .is_some_and(|f| f.get_type() != ty || f.count_basic_blocks() != 0)
        {
            return Err(format!("Invalid downstream runtime declaration: {name}"));
        }
    }
    Ok(())
}

fn validate_heap_runtime_symbols(module: &Module<'_>) -> Result<(), String> {
    // Only lowering may introduce heap calls; downstream attributes must not
    // grant input QIR access to the allocator used for result storage.
    for name in ["heap_alloc", "heap_free"] {
        if module.get_function(name).is_some() || module.get_global(name).is_some() {
            return Err(format!(
                "Input QIR uses reserved heap runtime symbol: {name}"
            ));
        }
    }
    Ok(())
}

#[derive(Default)]
pub struct ResultValidation {
    pub errors: Vec<String>,
    pub capabilities: Vec<String>,
    // Keep qubit backing diagnostics after static-qubit errors in public validation.
    pub qubit_array_backing: Vec<String>,
}

pub fn validate_result_calls(ctx: &Context, module: &Module<'_>) -> ResultValidation {
    let mut checks = ResultValidation::default();
    let flags = crate::aux::get_capability_flags(module);
    let Ok(entry) = crate::convert::find_entry_function(module) else {
        return checks;
    };
    // Missing metadata is already reported by entry validation (and required by
    // storage initialization during translation). Do not report it twice.
    let required = if flags.dynamic_result_management
        || entry
            .get_string_attribute(AttributeLoc::Function, "required_num_results")
            .is_none()
    {
        None
    } else {
        match get_required_num_results(entry) {
            Ok(count) => Some(count),
            Err(error) => {
                checks.errors.push(error);
                None
            }
        }
    };
    let computed_ids =
        required.is_some() && (flags.arrays || uses_shared_result_table(module, entry));
    for function in module.get_functions() {
        for block in function.get_basic_blocks() {
            for instruction in block.get_instructions() {
                let Ok(call) = CallSiteValue::try_from(instruction) else {
                    continue;
                };
                let Some(callee) = direct_callee(call) else {
                    continue;
                };
                let name = callee.get_name();
                if matches!(
                    name.to_str().ok(),
                    Some(
                        "__quantum__rt__qubit_array_allocate"
                            | "__quantum__rt__qubit_array_release"
                    )
                ) {
                    let backing =
                        crate::utils::extract_operands(&instruction).and_then(|mut args| {
                            args.truncate(call.count_arguments() as usize);
                            crate::aux::validate_pointer_array_call(&name.to_string_lossy(), &args)
                        });
                    if let Err(error) = backing {
                        checks.qubit_array_backing.push(error);
                    }
                    continue;
                }
                if function != entry
                    && name.to_str().is_ok_and(|name| {
                        name == "__quantum__rt__initialize"
                            || (name.starts_with("__quantum__rt__")
                                && name.ends_with("_record_output"))
                    })
                {
                    checks.errors.push(format!(
                        "Output recording and initialization are only supported in the entry point: {}",
                        name.to_string_lossy()
                    ));
                    continue;
                }
                let Some((name, op)) = name
                    .to_str()
                    .ok()
                    .and_then(|name| ResultOp::from_name(name).map(|op| (name, op)))
                else {
                    continue;
                };
                if let Some(error) = op.capability_error(name, flags) {
                    checks.capabilities.push(error);
                }
                if call.get_called_fn_type() != op.signature(ctx)
                    || call.count_arguments() != callee.count_params()
                {
                    checks
                        .errors
                        .push(format!("Malformed QIR result call: {name}"));
                    // Keep the existing backing diagnostic for malformed array
                    // operands, without interpreting a callee operand as an argument.
                    if op.is_array()
                        && let Ok(mut args) = crate::utils::extract_operands(&instruction)
                    {
                        args.truncate(call.count_arguments() as usize);
                        if let Err(error) = crate::aux::validate_pointer_array_call(name, &args) {
                            checks.errors.push(error);
                        }
                    }
                    continue;
                }
                if let Err(error) =
                    validate_result_operands(ctx, instruction, op, required, computed_ids, name)
                {
                    checks.errors.push(error);
                }
            }
        }
    }
    checks
}

/// Check direct operands only. IDs carried through memory or control flow
/// still need a checked lookup at runtime.
fn allows_computed_result_operand(result: PointerValue<'_>) -> bool {
    let Some(instruction) = result.as_instruction_value() else {
        // Helper parameters can carry IDs, but an undecodable constant cannot.
        return !result.is_const();
    };
    let opcode = instruction.get_opcode();
    if opcode == InstructionOpcode::IntToPtr {
        let Some(inkwell::values::BasicValueEnum::IntValue(value)) = instruction
            .get_operand(0)
            .and_then(inkwell::values::Operand::value)
        else {
            return false;
        };
        return value.get_type().get_bit_width() <= 64 && !value.is_const();
    }
    !matches!(
        opcode,
        InstructionOpcode::Alloca | InstructionOpcode::GetElementPtr
    )
}

fn validate_result_operands(
    ctx: &Context,
    instruction: InstructionValue<'_>,
    op: ResultOp,
    required: Option<usize>,
    computed_ids: bool,
    name: &str,
) -> Result<(), String> {
    if let (Some(count), Some(index)) = (required, op.result_operand()) {
        let result = instruction
            .get_operand(index)
            .and_then(inkwell::values::Operand::value)
            .ok_or("Missing result operand")?
            .into_pointer_value();
        match crate::convert::get_result_index(result) {
            Ok(index) => {
                crate::aux::checked_result_index(index, count)?;
            }
            Err(_) if count == 0 => {
                return Err("Scalar result operations require at least one static result".into());
            }
            Err(error) if computed_ids => {
                if !allows_computed_result_operand(result) {
                    return Err(format!("Invalid static result ID for `{name}`: {error}"));
                }
            }
            Err(error) => {
                return Err(format!(
                    "Failed to inspect result operand for `{name}`: {error}"
                ));
            }
        }
    }
    if op.is_array() {
        let args = crate::utils::extract_operands(&instruction)?;
        crate::aux::validate_pointer_array_call(name, &args)?;
    }
    let Some(index) = op.tag_operand() else {
        return Ok(());
    };
    let tag = instruction
        .get_operand(index)
        .and_then(inkwell::values::Operand::value)
        .ok_or("Missing result output tag")?;
    match crate::convert::resolve_output_tag(tag)? {
        None if op == ResultOp::ArrayOutput => {
            return Err("Result array output requires a constant global tag".into());
        }
        Some(global) => {
            let label = crate::convert::get_string_label(global)?;
            crate::convert::build_result_global(
                ctx,
                &label,
                "",
                if op == ResultOp::ArrayOutput {
                    "RESULT_ARRAY"
                } else {
                    "RESULT"
                },
                None,
            )?;
        }
        None => {}
    }
    Ok(())
}

fn validate_alias_symbols(ctx: &Context, module: &Module<'_>) -> Result<(), String> {
    use llvm_sys::core::{
        LLVMGetFirstGlobalAlias, LLVMGetFirstGlobalIFunc, LLVMGetNextGlobalAlias,
        LLVMGetNextGlobalIFunc, LLVMGetValueName2,
    };
    // Inkwell's global iterator visits variables, not aliases or indirect functions.
    for (first, next) in [
        (
            LLVMGetFirstGlobalAlias
                as unsafe extern "C" fn(
                    llvm_sys::prelude::LLVMModuleRef,
                ) -> llvm_sys::prelude::LLVMValueRef,
            LLVMGetNextGlobalAlias
                as unsafe extern "C" fn(
                    llvm_sys::prelude::LLVMValueRef,
                ) -> llvm_sys::prelude::LLVMValueRef,
        ),
        (
            LLVMGetFirstGlobalIFunc
                as unsafe extern "C" fn(
                    llvm_sys::prelude::LLVMModuleRef,
                ) -> llvm_sys::prelude::LLVMValueRef,
            LLVMGetNextGlobalIFunc
                as unsafe extern "C" fn(
                    llvm_sys::prelude::LLVMValueRef,
                ) -> llvm_sys::prelude::LLVMValueRef,
        ),
    ] {
        let mut value = unsafe { first(module.as_mut_ptr()) };
        while !value.is_null() {
            let mut len = 0;
            // SAFETY: these iterators yield live GlobalAlias/GlobalIFunc values;
            // LLVMGetValueName2 returns their borrowed name and exact byte length.
            let pointer = unsafe { LLVMGetValueName2(value, &raw mut len) };
            if !pointer.is_null() {
                let name = unsafe { std::slice::from_raw_parts(pointer.cast::<u8>(), len) };
                if name.starts_with(b"qir_qis.")
                    || downstream_symbols(ctx)
                        .iter()
                        .any(|(symbol, _)| symbol.as_bytes() == name)
                    || std::str::from_utf8(name)
                        .ok()
                        .and_then(ResultOp::from_name)
                        .is_some()
                {
                    return Err(format!(
                        "Input alias or indirect function uses reserved symbol: {}",
                        String::from_utf8_lossy(name)
                    ));
                }
            }
            value = unsafe { next(value) };
        }
    }
    Ok(())
}

fn get_bool_cl_array_type(ctx: &Context) -> inkwell::types::StructType<'_> {
    ctx.struct_type(
        &[
            ctx.i32_type().into(),
            ctx.i32_type().into(),
            ctx.ptr_type(AddressSpace::default()).into(),
            ctx.ptr_type(AddressSpace::default()).into(),
        ],
        true,
    )
}

fn build_dynamic_result_array_values<'ctx>(
    ctx: &'ctx Context,
    function: FunctionValue<'ctx>,
    builder: &inkwell::builder::Builder<'ctx>,
    len: inkwell::values::IntValue<'ctx>,
    array_ptr: PointerValue<'ctx>,
    read_fn: FunctionValue<'ctx>,
) -> Result<PointerValue<'ctx>, String> {
    let ptr_type = ctx.ptr_type(AddressSpace::default());
    let bool_arr = builder
        .build_array_alloca(ctx.bool_type(), len, "result_arr_data")
        .map_err(|e| format!("Failed to allocate result array data: {e}"))?;
    build_dynamic_array_loop(ctx, function, builder, len, |builder, idx| {
        let elem_ptr = unsafe { builder.build_gep(ptr_type, array_ptr, &[idx], "elem_ptr") }
            .map_err(|e| format!("Failed to build result record array GEP: {e}"))?;
        let result_ptr = builder
            .build_load(ptr_type, elem_ptr, "result_ptr")
            .map_err(|e| format!("Failed to load result pointer: {e}"))?;
        let bool_call = builder
            .build_call(read_fn, &[result_ptr.into()], "result_bool")
            .map_err(|e| format!("Failed to read result array element: {e}"))?;
        let bool_val = match bool_call.try_as_basic_value() {
            inkwell::values::ValueKind::Basic(bv) => bv,
            inkwell::values::ValueKind::Instruction(_) => {
                return Err("Dynamic result read helper did not return a bool".to_string());
            }
        };
        let out_ptr =
            unsafe { builder.build_gep(ctx.bool_type(), bool_arr, &[idx], "result_bool_ptr") }
                .map_err(|e| format!("Failed to index result bool array: {e}"))?;
        let _ = builder
            .build_store(out_ptr, bool_val)
            .map_err(|e| format!("Failed to store result bool array element: {e}"))?;
        Ok(())
    })?;
    Ok(bool_arr)
}

fn build_dynamic_result_array_descriptor<'ctx>(
    ctx: &'ctx Context,
    builder: &inkwell::builder::Builder<'ctx>,
    len: inkwell::values::IntValue<'ctx>,
    bool_arr: PointerValue<'ctx>,
) -> Result<PointerValue<'ctx>, String> {
    let ptr_type = ctx.ptr_type(AddressSpace::default());
    let array_desc_type = get_bool_cl_array_type(ctx);
    let array_desc = builder
        .build_alloca(array_desc_type, "result_arr_desc")
        .map_err(|e| format!("Failed to allocate result array descriptor: {e}"))?;
    let x_ptr = builder
        .build_struct_gep(array_desc_type, array_desc, 0, "result_arr_x")
        .map_err(|e| format!("Failed to build result array length GEP: {e}"))?;
    let y_ptr = builder
        .build_struct_gep(array_desc_type, array_desc, 1, "result_arr_y")
        .map_err(|e| format!("Failed to build result array rank GEP: {e}"))?;
    let data_ptr = builder
        .build_struct_gep(array_desc_type, array_desc, 2, "result_arr_data_ptr")
        .map_err(|e| format!("Failed to build result array data GEP: {e}"))?;
    let mask_ptr = builder
        .build_struct_gep(array_desc_type, array_desc, 3, "result_arr_mask_ptr")
        .map_err(|e| format!("Failed to build result array mask GEP: {e}"))?;
    let mask_zero = builder
        .build_alloca(ctx.i32_type(), "result_arr_mask")
        .map_err(|e| format!("Failed to allocate result array mask: {e}"))?;
    let _ = builder
        .build_store(mask_zero, ctx.i32_type().const_zero())
        .map_err(|e| format!("Failed to initialize result array mask: {e}"))?;
    let len_i32 = builder
        .build_int_truncate(len, ctx.i32_type(), "result_arr_len")
        .map_err(|e| format!("Failed to truncate result array length: {e}"))?;
    let _ = builder
        .build_store(x_ptr, len_i32)
        .map_err(|e| format!("Failed to store result array length: {e}"))?;
    let _ = builder
        .build_store(y_ptr, ctx.i32_type().const_int(1, false))
        .map_err(|e| format!("Failed to store result array rank: {e}"))?;
    let data_as_ptr = builder
        .build_bit_cast(bool_arr, ptr_type, "result_arr_data_cast")
        .map_err(|e| format!("Failed to cast result array data pointer: {e}"))?;
    let _ = builder
        .build_store(data_ptr, data_as_ptr)
        .map_err(|e| format!("Failed to store result array data pointer: {e}"))?;
    let mask_as_ptr = builder
        .build_bit_cast(mask_zero, ptr_type, "result_arr_mask_cast")
        .map_err(|e| format!("Failed to cast result array mask pointer: {e}"))?;
    let _ = builder
        .build_store(mask_ptr, mask_as_ptr)
        .map_err(|e| format!("Failed to store result array mask pointer: {e}"))?;
    Ok(array_desc)
}

struct DynamicResultSlotPtrs<'ctx> {
    state: PointerValue<'ctx>,
    cached: PointerValue<'ctx>,
    future: PointerValue<'ctx>,
}

fn get_dynamic_result_slot_ptrs<'ctx>(
    builder: &inkwell::builder::Builder<'ctx>,
    slot_type: inkwell::types::StructType<'ctx>,
    result_ptr: PointerValue<'ctx>,
) -> DynamicResultSlotPtrs<'ctx> {
    DynamicResultSlotPtrs {
        state: builder
            .build_struct_gep(slot_type, result_ptr, 0, "state")
            .expect("state gep"),
        cached: builder
            .build_struct_gep(slot_type, result_ptr, 1, "cached")
            .expect("cached gep"),
        future: builder
            .build_struct_gep(slot_type, result_ptr, 2, "future")
            .expect("future gep"),
    }
}

#[allow(
    clippy::unreachable,
    reason = "a runtime helper returning no basic value indicates a broken lowering invariant"
)]
fn build_dynamic_result_pending_return<'ctx>(
    ctx: &'ctx Context,
    module: &Module<'ctx>,
    builder: &Builder<'ctx>,
    fields: &DynamicResultSlotPtrs<'ctx>,
) {
    let future = builder
        .build_load(ctx.i64_type(), fields.future, "future")
        .expect("load future");
    let read_fn = get_or_create_function(
        module,
        "___read_future_bool",
        ctx.bool_type().fn_type(&[ctx.i64_type().into()], false),
    );
    let dec_fn = get_or_create_function(
        module,
        "___dec_future_refcount",
        ctx.void_type().fn_type(&[ctx.i64_type().into()], false),
    );
    let bool_call = builder
        .build_call(read_fn, &[future.into()], "bool")
        .expect("read future");
    let bool_val = match bool_call.try_as_basic_value() {
        inkwell::values::ValueKind::Basic(bv) => bv.into_int_value(),
        inkwell::values::ValueKind::Instruction(_) => unreachable!(),
    };
    let _ = builder.build_call(dec_fn, &[future.into()], "");
    store_cached_result(ctx, builder, fields, bool_val);
    builder.build_return(Some(&bool_val)).expect("ret pending");
}

fn store_cached_result<'ctx>(
    ctx: &'ctx Context,
    builder: &Builder<'ctx>,
    fields: &DynamicResultSlotPtrs<'ctx>,
    value: inkwell::values::IntValue<'ctx>,
) {
    builder
        .build_store(fields.cached, value)
        .expect("store result value");
    builder
        .build_store(fields.state, ctx.i8_type().const_int(2, false))
        .expect("mark result cached");
}

pub fn write_result_slot<'ctx>(
    ctx: &'ctx Context,
    module: &Module<'ctx>,
    builder: &Builder<'ctx>,
    slot: PointerValue<'ctx>,
    value: inkwell::values::IntValue<'ctx>,
) {
    // Drop an unread future without resolving it. Even false is an initialized result.
    builder
        .build_call(ensure_result_slot_clear(ctx, module), &[slot.into()], "")
        .expect("clear previous result");
    let fields = get_dynamic_result_slot_ptrs(builder, get_dynamic_result_slot_type(ctx), slot);
    store_cached_result(ctx, builder, &fields, value);
}

fn clear_dynamic_result_slot<'ctx>(
    ctx: &'ctx Context,
    builder: &inkwell::builder::Builder<'ctx>,
    slot_ptrs: &DynamicResultSlotPtrs<'ctx>,
) {
    let _ = builder.build_store(slot_ptrs.state, ctx.i8_type().const_zero());
    let _ = builder.build_store(slot_ptrs.cached, ctx.bool_type().const_zero());
    let _ = builder.build_store(slot_ptrs.future, ctx.i64_type().const_zero());
}

fn set_dynamic_result_pending<'ctx>(
    ctx: &'ctx Context,
    builder: &inkwell::builder::Builder<'ctx>,
    slot_ptrs: &DynamicResultSlotPtrs<'ctx>,
    future: inkwell::values::IntValue<'ctx>,
) {
    let _ = builder.build_store(slot_ptrs.state, ctx.i8_type().const_int(1, false));
    let _ = builder.build_store(slot_ptrs.future, future);
}

pub fn get_dynamic_result_slot_type(ctx: &Context) -> inkwell::types::StructType<'_> {
    ctx.struct_type(
        &[
            ctx.i8_type().into(),   // state: 0=false, 1=pending future, 2=cached bool
            ctx.bool_type().into(), // cached bool
            ctx.i64_type().into(),  // future handle
        ],
        false,
    )
}

pub fn initialize_dynamic_result_slot<'ctx>(
    ctx: &'ctx Context,
    builder: &inkwell::builder::Builder<'ctx>,
    slot_ptr: PointerValue<'ctx>,
) {
    let slot_type = get_dynamic_result_slot_type(ctx);
    let slot_ptrs = get_dynamic_result_slot_ptrs(builder, slot_type, slot_ptr);
    clear_dynamic_result_slot(ctx, builder, &slot_ptrs);
}

pub fn ensure_result_setter<'ctx>(
    ctx: &'ctx Context,
    module: &Module<'ctx>,
) -> FunctionValue<'ctx> {
    if let Some(existing) = module.get_function("qir_qis.result_set_pending") {
        return existing;
    }
    let ptr_type = ctx.ptr_type(AddressSpace::default());
    let slot_type = get_dynamic_result_slot_type(ctx);
    let function = module.add_function(
        "qir_qis.result_set_pending",
        ctx.void_type()
            .fn_type(&[ptr_type.into(), ctx.i64_type().into()], false),
        Some(Linkage::Private),
    );
    let builder = ctx.create_builder();
    let entry = ctx.append_basic_block(function, "entry");
    builder.position_at_end(entry);
    let result_ptr = function
        .get_nth_param(0)
        .expect("result")
        .into_pointer_value();
    let future = function.get_nth_param(1).expect("future").into_int_value();
    let clear = ensure_result_slot_clear(ctx, module);
    builder
        .build_call(clear, &[result_ptr.into()], "")
        .expect("clear previous measurement");
    let slot_ptrs = get_dynamic_result_slot_ptrs(&builder, slot_type, result_ptr);
    set_dynamic_result_pending(ctx, &builder, &slot_ptrs, future);
    builder.build_return(None).expect("ret");
    function
}

pub fn ensure_dynamic_result_read<'ctx>(
    ctx: &'ctx Context,
    module: &Module<'ctx>,
) -> FunctionValue<'ctx> {
    if let Some(existing) = module.get_function("qir_qis.result_read") {
        return existing;
    }
    let ptr_type = ctx.ptr_type(AddressSpace::default());
    let slot_type = get_dynamic_result_slot_type(ctx);
    let function = module.add_function(
        "qir_qis.result_read",
        ctx.bool_type().fn_type(&[ptr_type.into()], false),
        Some(Linkage::Private),
    );
    let builder = ctx.create_builder();
    let entry = ctx.append_basic_block(function, "entry");
    let ret_false = ctx.append_basic_block(function, "ret_false");
    let pending = ctx.append_basic_block(function, "pending");
    let cached = ctx.append_basic_block(function, "cached");
    builder.position_at_end(entry);
    let result_ptr = function
        .get_first_param()
        .expect("result")
        .into_pointer_value();
    let is_null = build_ptr_is_null(ctx, &builder, result_ptr, "result_int").expect("null check");
    let read_state = ctx.append_basic_block(function, "read_state");
    builder
        .build_conditional_branch(is_null, ret_false, read_state)
        .expect("branch");

    builder.position_at_end(read_state);
    let slot_ptrs = get_dynamic_result_slot_ptrs(&builder, slot_type, result_ptr);
    let state = builder
        .build_load(ctx.i8_type(), slot_ptrs.state, "state")
        .expect("load state")
        .into_int_value();
    let is_pending = builder
        .build_int_compare(
            inkwell::IntPredicate::EQ,
            state,
            ctx.i8_type().const_int(1, false),
            "is_pending",
        )
        .expect("cmp");
    let is_cached = builder
        .build_int_compare(
            inkwell::IntPredicate::EQ,
            state,
            ctx.i8_type().const_int(2, false),
            "is_cached",
        )
        .expect("cmp");
    let check_cached = ctx.append_basic_block(function, "check_cached");
    builder
        .build_conditional_branch(is_pending, pending, check_cached)
        .expect("branch");

    builder.position_at_end(check_cached);
    builder
        .build_conditional_branch(is_cached, cached, ret_false)
        .expect("branch");

    builder.position_at_end(pending);
    build_dynamic_result_pending_return(ctx, module, &builder, &slot_ptrs);

    builder.position_at_end(cached);
    let cached_val = builder
        .build_load(ctx.bool_type(), slot_ptrs.cached, "cached")
        .expect("cached load");
    builder
        .build_return(Some(&cached_val.into_int_value()))
        .expect("ret cached");

    builder.position_at_end(ret_false);
    builder
        .build_return(Some(&ctx.bool_type().const_zero()))
        .expect("ret false");
    function
}

pub fn ensure_result_slot_clear<'ctx>(
    ctx: &'ctx Context,
    module: &Module<'ctx>,
) -> FunctionValue<'ctx> {
    if let Some(existing) = module.get_function("qir_qis.result_clear") {
        return existing;
    }
    let ptr_type = ctx.ptr_type(AddressSpace::default());
    let slot_type = get_dynamic_result_slot_type(ctx);
    let function = module.add_function(
        "qir_qis.result_clear",
        ctx.void_type().fn_type(&[ptr_type.into()], false),
        Some(Linkage::Private),
    );
    let builder = ctx.create_builder();
    let entry = ctx.append_basic_block(function, "entry");
    let ret = ctx.append_basic_block(function, "ret");
    let body = ctx.append_basic_block(function, "body");
    builder.position_at_end(entry);
    let result_ptr = function
        .get_first_param()
        .expect("result")
        .into_pointer_value();
    let is_null = build_ptr_is_null(ctx, &builder, result_ptr, "result_int").expect("null check");
    builder
        .build_conditional_branch(is_null, ret, body)
        .expect("branch");
    builder.position_at_end(body);
    let slot_ptrs = get_dynamic_result_slot_ptrs(&builder, slot_type, result_ptr);
    let state = builder
        .build_load(ctx.i8_type(), slot_ptrs.state, "state")
        .expect("load state")
        .into_int_value();
    let is_pending = builder
        .build_int_compare(
            inkwell::IntPredicate::EQ,
            state,
            ctx.i8_type().const_int(1, false),
            "is_pending",
        )
        .expect("cmp");
    let dec_block = ctx.append_basic_block(function, "dec_future");
    let clear_block = ctx.append_basic_block(function, "clear");
    builder
        .build_conditional_branch(is_pending, dec_block, clear_block)
        .expect("branch");
    builder.position_at_end(dec_block);
    let future = builder
        .build_load(ctx.i64_type(), slot_ptrs.future, "future")
        .expect("load future");
    let dec_fn = get_or_create_function(
        module,
        "___dec_future_refcount",
        ctx.void_type().fn_type(&[ctx.i64_type().into()], false),
    );
    let _ = builder.build_call(dec_fn, &[future.into()], "");
    builder
        .build_unconditional_branch(clear_block)
        .expect("jump");
    builder.position_at_end(clear_block);
    clear_dynamic_result_slot(ctx, &builder, &slot_ptrs);
    builder.build_unconditional_branch(ret).expect("jump");
    builder.position_at_end(ret);
    builder.build_return(None).expect("ret");
    function
}

pub fn ensure_dynamic_result_array_release<'ctx>(
    ctx: &'ctx Context,
    module: &Module<'ctx>,
) -> FunctionValue<'ctx> {
    if let Some(existing) = module.get_function("qir_qis.result_array_release") {
        return existing;
    }
    let ptr_type = ctx.ptr_type(AddressSpace::default());
    let function = module.add_function(
        "qir_qis.result_array_release",
        ctx.void_type()
            .fn_type(&[ctx.i64_type().into(), ptr_type.into()], false),
        Some(Linkage::Private),
    );
    let builder = ctx.create_builder();
    let entry = ctx.append_basic_block(function, "entry");
    builder.position_at_end(entry);
    let len = function.get_nth_param(0).expect("len").into_int_value();
    let array_ptr = function
        .get_nth_param(1)
        .expect("array")
        .into_pointer_value();
    let release_fn = ensure_dynamic_result_release(ctx, module);
    build_pointer_array_release_helper(ctx, &builder, function, len, array_ptr, release_fn)
        .expect("build dynamic result release loop");
    builder.build_return(None).expect("ret");
    function
}

pub fn ensure_dynamic_result_array_record_output<'ctx>(
    ctx: &'ctx Context,
    module: &Module<'ctx>,
) -> Result<FunctionValue<'ctx>, String> {
    if let Some(existing) = module.get_function("qir_qis.result_array_record_output") {
        return Ok(existing);
    }
    let ptr_type = ctx.ptr_type(AddressSpace::default());
    let function = module.add_function(
        "qir_qis.result_array_record_output",
        ctx.void_type().fn_type(
            &[
                ctx.i64_type().into(),
                ptr_type.into(),
                ptr_type.into(),
                ctx.i64_type().into(),
            ],
            false,
        ),
        Some(Linkage::Private),
    );
    // Keep variable-size output scratch in its own call frame inside loops.
    function.add_attribute(
        AttributeLoc::Function,
        ctx.create_enum_attribute(
            inkwell::attributes::Attribute::get_named_enum_kind_id("noinline"),
            0,
        ),
    );
    let builder = ctx.create_builder();
    let entry = ctx.append_basic_block(function, "entry");
    builder.position_at_end(entry);
    let len = function.get_nth_param(0).expect("len").into_int_value();
    let array_ptr = function
        .get_nth_param(1)
        .expect("array")
        .into_pointer_value();
    let tag_ptr = function.get_nth_param(2).expect("tag").into_pointer_value();
    let tag_len = function.get_nth_param(3).expect("tag_len").into_int_value();
    let print_bool_arr = get_or_create_function(
        module,
        "print_bool_arr",
        ctx.void_type().fn_type(
            &[ptr_type.into(), ctx.i64_type().into(), ptr_type.into()],
            false,
        ),
    );
    let read_fn = result_read_function(ctx, module, true).ok_or("Missing result array reader")?;
    let bool_arr =
        build_dynamic_result_array_values(ctx, function, &builder, len, array_ptr, read_fn)?;
    let array_desc = build_dynamic_result_array_descriptor(ctx, &builder, len, bool_arr)?;
    let _ = builder
        .build_call(
            print_bool_arr,
            &[tag_ptr.into(), tag_len.into(), array_desc.into()],
            "",
        )
        .map_err(|e| format!("Failed to print result array: {e}"))?;
    builder.build_return(None).expect("ret");
    Ok(function)
}

fn report_allocation_failure<'ctx>(
    ctx: &'ctx Context,
    module: &Module<'ctx>,
) -> FunctionValue<'ctx> {
    if let Some(f) = module.get_function("qir_qis.result_allocation_failed") {
        return f;
    }
    let ptr = ctx.ptr_type(AddressSpace::default());
    let f = module.add_function(
        "qir_qis.result_allocation_failed",
        ctx.void_type().fn_type(&[ptr.into()], false),
        Some(Linkage::Private),
    );
    let b = ctx.create_builder();
    let entry = ctx.append_basic_block(f, "entry");
    let terminate = ctx.append_basic_block(f, "terminate");
    let flag = ctx.append_basic_block(f, "flag");
    b.position_at_end(entry);
    let out_err = f.get_first_param().expect("out_err").into_pointer_value();
    let null = b
        .build_is_null(out_err, "null_out_err")
        .expect("null check");
    b.build_conditional_branch(null, terminate, flag)
        .expect("failure dispatch");
    b.position_at_end(terminate);
    build_panic_with_message(
        ctx,
        module,
        &b,
        "qir_qis.result_allocation_error",
        "No memory available for result allocation.",
    )
    .expect("allocation panic message");
    b.position_at_end(flag);
    b.build_store(out_err, ctx.bool_type().const_all_ones())
        .expect("failure flag");
    b.build_return(None).expect("return failure");
    f
}

pub fn ensure_dynamic_result_allocate<'ctx>(
    ctx: &'ctx Context,
    module: &Module<'ctx>,
) -> FunctionValue<'ctx> {
    if let Some(f) = module.get_function("qir_qis.result_allocate") {
        return f;
    }
    let ptr = ctx.ptr_type(AddressSpace::default());
    let f = module.add_function(
        "qir_qis.result_allocate",
        ptr.fn_type(&[ptr.into()], false),
        Some(Linkage::Private),
    );
    let b = ctx.create_builder();
    let entry = ctx.append_basic_block(f, "entry");
    let failure = ctx.append_basic_block(f, "failure");
    let success = ctx.append_basic_block(f, "success");
    b.position_at_end(entry);
    let out_err = f.get_first_param().expect("out_err").into_pointer_value();
    let heap = get_or_create_function(
        module,
        "heap_alloc",
        ptr.fn_type(&[ctx.i64_type().into()], false),
    );
    // LLVM computes the allocation size using the eventual target's struct layout.
    let size = get_dynamic_result_slot_type(ctx)
        .size_of()
        .expect("sized result slot");
    let slot = b
        .build_call(heap, &[size.into()], "slot")
        .expect("allocate slot")
        .try_as_basic_value()
        .basic()
        .expect("heap pointer")
        .into_pointer_value();
    let failed = b.build_is_null(slot, "failed").expect("allocation check");
    b.build_conditional_branch(failed, failure, success)
        .expect("allocation dispatch");
    b.position_at_end(failure);
    b.build_call(
        report_allocation_failure(ctx, module),
        &[out_err.into()],
        "",
    )
    .expect("report failure");
    b.build_return(Some(&ptr.const_null()))
        .expect("return null");
    b.position_at_end(success);
    initialize_dynamic_result_slot(ctx, &b, slot);
    b.build_call(ensure_out_err_success(ctx, module), &[out_err.into()], "")
        .expect("success flag");
    b.build_return(Some(&slot)).expect("return slot");
    f
}

pub fn ensure_dynamic_result_release<'ctx>(
    ctx: &'ctx Context,
    module: &Module<'ctx>,
) -> FunctionValue<'ctx> {
    if let Some(f) = module.get_function("qir_qis.result_release") {
        return f;
    }
    let ptr = ctx.ptr_type(AddressSpace::default());
    let f = module.add_function(
        "qir_qis.result_release",
        ctx.void_type().fn_type(&[ptr.into()], false),
        Some(Linkage::Private),
    );
    let b = ctx.create_builder();
    b.position_at_end(ctx.append_basic_block(f, "entry"));
    let slot = f.get_first_param().expect("slot");
    // QIR requires non-null handles to name live allocations. Repeated release
    // and use after release are caller-side undefined behavior, not tracked here.
    b.build_call(ensure_result_slot_clear(ctx, module), &[slot.into()], "")
        .expect("clear slot");
    let free = get_or_create_function(
        module,
        "heap_free",
        ctx.void_type().fn_type(&[ptr.into()], false),
    );
    // Both slot cleanup and heap_free accept null.
    b.build_call(free, &[slot.into()], "").expect("free slot");
    b.build_return(None).expect("return release");
    f
}

pub fn ensure_dynamic_result_array_allocate<'ctx>(
    ctx: &'ctx Context,
    module: &Module<'ctx>,
) -> FunctionValue<'ctx> {
    if let Some(f) = module.get_function("qir_qis.result_array_allocate") {
        return f;
    }
    let ptr = ctx.ptr_type(AddressSpace::default());
    let i64t = ctx.i64_type();
    let f = module.add_function(
        "qir_qis.result_array_allocate",
        ctx.void_type()
            .fn_type(&[i64t.into(), ptr.into(), ptr.into()], false),
        Some(Linkage::Private),
    );
    let b = ctx.create_builder();
    let entry = ctx.append_basic_block(f, "entry");
    let header = ctx.append_basic_block(f, "header");
    let body = ctx.append_basic_block(f, "body");
    let next = ctx.append_basic_block(f, "next");
    let rollback = ctx.append_basic_block(f, "rollback");
    let done = ctx.append_basic_block(f, "done");
    b.position_at_end(entry);
    let len = f.get_nth_param(0).expect("length").into_int_value();
    let array = f.get_nth_param(1).expect("array").into_pointer_value();
    let out_err = f.get_nth_param(2).expect("out_err").into_pointer_value();
    // Force recoverable per-element failures so rollback also precedes panic.
    let local_error = b
        .build_alloca(ctx.bool_type(), "allocation_error")
        .expect("local error flag");
    b.build_call(ensure_out_err_success(ctx, module), &[out_err.into()], "")
        .expect("success flag");
    b.build_unconditional_branch(header).expect("start loop");
    b.position_at_end(header);
    let index = b.build_phi(i64t, "index").expect("index phi");
    index.add_incoming(&[(&i64t.const_zero(), entry)]);
    let idx = index.as_basic_value().into_int_value();
    let more = b
        .build_int_compare(IntPredicate::ULT, idx, len, "more")
        .expect("length check");
    b.build_conditional_branch(more, body, done)
        .expect("loop branch");
    b.position_at_end(body);
    let slot = b
        .build_call(
            ensure_dynamic_result_allocate(ctx, module),
            &[local_error.into()],
            "slot",
        )
        .expect("allocate element")
        .try_as_basic_value()
        .basic()
        .expect("result pointer")
        .into_pointer_value();
    let element = unsafe { b.build_gep(ptr, array, &[idx], "element") }.expect("element pointer");
    b.build_store(element, slot).expect("store element");
    let failed = b.build_is_null(slot, "failed").expect("allocation check");
    b.build_conditional_branch(failed, rollback, next)
        .expect("element dispatch");
    b.position_at_end(next);
    let next_idx = b
        .build_int_add(idx, i64t.const_int(1, false), "next_index")
        .expect("increment");
    b.build_unconditional_branch(header).expect("next element");
    index.add_incoming(&[(&next_idx, next)]);
    b.position_at_end(rollback);
    b.build_call(
        ensure_dynamic_result_array_release(ctx, module),
        &[idx.into(), array.into()],
        "",
    )
    .expect("rollback elements");
    b.build_call(
        report_allocation_failure(ctx, module),
        &[out_err.into()],
        "",
    )
    .expect("report bulk failure");
    b.build_return(None).expect("return bulk failure");
    b.position_at_end(done);
    b.build_return(None).expect("return bulk success");
    f
}

pub fn validate_translation_input(ctx: &Context, module: &Module<'_>) -> Result<(), String> {
    validate_call_graph(module)?;
    validate_input_symbols(ctx, module)?;
    let checks = validate_result_calls(ctx, module);
    let mut errors = checks.errors;
    errors.extend(checks.capabilities);
    errors.extend(checks.qubit_array_backing);
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

fn uses_shared_result_table(module: &Module<'_>, entry: FunctionValue<'_>) -> bool {
    if module
        .get_function("__quantum__rt__result_array_record_output")
        .is_some_and(|output| {
            output
                .as_global_value()
                .as_pointer_value()
                .get_first_use()
                .is_some()
        })
    {
        return true;
    }
    helpers_use_results(module, entry)
}

pub fn helpers_use_results(module: &Module<'_>, entry: FunctionValue<'_>) -> bool {
    module
        .get_functions()
        .filter(|function| {
            *function != entry && !function.get_name().to_bytes().starts_with(b"qir_qis.")
        })
        .any(|function| {
            function.get_basic_blocks().into_iter().any(|block| {
                block.get_instructions().any(|instruction| {
                    CallSiteValue::try_from(instruction)
                        .ok()
                        .and_then(CallSiteValue::get_called_fn_value)
                        .is_some_and(|callee| {
                            callee
                                .get_name()
                                .to_str()
                                .ok()
                                .and_then(ResultOp::from_name)
                                .is_some_and(|op| op.result_operand().is_some())
                        })
                })
            })
        })
}

struct LiteralResultCall<'ctx> {
    access: ScalarAccess,
    id: u64,
    instruction: InstructionValue<'ctx>,
}

/// A computed result can name any declared ID, so compact indexing is unavailable.
fn entry_literal_result_calls(
    block: BasicBlock<'_>,
) -> Result<Option<Vec<LiteralResultCall<'_>>>, String> {
    use inkwell::values::{BasicValueEnum, Operand};

    let mut calls = Vec::new();
    for instruction in block.get_instructions() {
        let Some(callee) = CallSiteValue::try_from(instruction)
            .ok()
            .and_then(CallSiteValue::get_called_fn_value)
        else {
            continue;
        };
        let name = callee.get_name();
        let Some(op) = name.to_str().ok().and_then(ResultOp::from_name) else {
            continue;
        };
        let Some((access, index)) = op.scalar_access() else {
            continue;
        };
        let Some(BasicValueEnum::PointerValue(pointer)) =
            instruction.get_operand(index).and_then(Operand::value)
        else {
            return Err("Missing result pointer operand".into());
        };
        let Ok(id) = crate::convert::get_result_index(pointer) else {
            return Ok(None);
        };
        calls.push(LiteralResultCall {
            access,
            id,
            instruction,
        });
    }
    Ok(Some(calls))
}

type ScalarCallsByBlock<'ctx> = HashMap<BasicBlock<'ctx>, (usize, Vec<LiteralResultCall<'ctx>>)>;

fn result_cfg_successors(block: BasicBlock<'_>) -> impl Iterator<Item = BasicBlock<'_>> {
    block.get_terminator().into_iter().flat_map(|terminator| {
        // SAFETY: LLVM only accepts terminators here. The successor API
        // avoids interpreting operands such as exception-handling tokens.
        let count = unsafe { llvm_sys::core::LLVMGetNumSuccessors(terminator.as_value_ref()) };
        (0..count).filter_map(move |index| {
            // SAFETY: index is in LLVM's reported range. The block belongs
            // to the same function and has the same context lifetime.
            unsafe {
                BasicBlock::new(llvm_sys::core::LLVMGetSuccessor(
                    terminator.as_value_ref(),
                    index,
                ))
            }
        })
    })
}
fn entry_literal_result_blocks(
    entry: FunctionValue<'_>,
) -> Result<Option<ScalarCallsByBlock<'_>>, String> {
    let mut blocks = HashMap::new();
    for block in entry.get_basic_blocks() {
        let Some(calls) = entry_literal_result_calls(block)? else {
            return Ok(None);
        };
        if !calls.is_empty() {
            blocks.insert(block, (blocks.len(), calls));
        }
    }
    Ok(Some(blocks))
}

fn literal_successor(term: InstructionValue<'_>) -> Option<usize> {
    use inkwell::values::BasicValueEnum;

    if !matches!(
        term.get_opcode(),
        InstructionOpcode::Br | InstructionOpcode::Switch
    ) {
        return None;
    }
    let BasicValueEnum::IntValue(selector) = term.get_operand(0)?.value()? else {
        return None;
    };
    if !selector.is_constant_int() {
        return None;
    }
    if term.get_opcode() == InstructionOpcode::Br {
        // LLVM lists the true successor first.
        return Some(usize::from(selector.is_null()));
    }
    // Switch operands are (selector, default), then (literal, destination)
    // pairs. LLVM interns integer constants, so identity works at any width.
    for (index, case) in term.get_operands().step_by(2).enumerate().skip(1) {
        if case?.value()? == selector {
            return Some(index);
        }
    }
    Some(0)
}

// Only result availability can ignore untaken edges. LLVM verification
// and cleanup still need the structural CFG.
fn measurement_successors(block: BasicBlock<'_>) -> impl Iterator<Item = BasicBlock<'_>> {
    let taken = block.get_terminator().and_then(literal_successor);
    result_cfg_successors(block)
        .enumerate()
        .filter_map(move |(index, next)| taken.is_none_or(|arm| arm == index).then_some(next))
}

fn reachable_predecessors<'ctx, I: Iterator<Item = BasicBlock<'ctx>>>(
    entry: BasicBlock<'ctx>,
    successors: impl Fn(BasicBlock<'ctx>) -> I,
) -> HashMap<BasicBlock<'ctx>, Vec<BasicBlock<'ctx>>> {
    let mut predecessors = HashMap::<_, Vec<_>>::from([(entry, Vec::new())]);
    let mut work = vec![entry];
    while let Some(block) = work.pop() {
        for successor in successors(block) {
            let incoming = predecessors.entry(successor).or_insert_with(|| {
                work.push(successor);
                Vec::new()
            });
            incoming.push(block);
        }
    }
    predecessors
}

pub fn remove_unreachable_scalar_result_calls(
    module: &Module<'_>,
    entry: FunctionValue<'_>,
    flags: crate::aux::CapabilityFlags,
) -> Result<bool, String> {
    let mut removed = false;
    if !flags.dynamic_result_management
        && let Some(first) = entry.get_first_basic_block()
        && first.get_next_basic_block().is_some()
        && !uses_shared_result_table(module, entry)
    {
        let reachable = reachable_predecessors(first, result_cfg_successors);
        for block in entry.get_basic_blocks() {
            if reachable.contains_key(&block) {
                continue;
            }
            let calls: Vec<_> = block
                .get_instructions()
                .filter_map(|instruction| {
                    let callee = CallSiteValue::try_from(instruction)
                        .ok()?
                        .get_called_fn_value()?;
                    let op = ResultOp::from_name(callee.get_name().to_str().ok()?)?;
                    op.result_operand()?;
                    Some((instruction, op))
                })
                .collect();
            for (instruction, op) in calls {
                if op == ResultOp::Read {
                    let value = inkwell::values::IntValue::try_from(instruction)
                        .map_err(|()| "Expected integer result read")?;
                    value.replace_all_uses_with(value.get_type().get_undef());
                }
                // Keep other calls available to normal lowering and its diagnostics.
                instruction.erase_from_basic_block();
                removed = true;
            }
        }
    }
    Ok(removed)
}

// After lowering, handle_qtm_call also preserves unknown triple-underscore
// declarations. Only the converter's runtime ABI has implicit guarantees.
fn is_native_passthrough(name: &str, passthrough_calls: &BTreeSet<String>) -> bool {
    if !name.starts_with("___") {
        return passthrough_calls.contains(name);
    }
    !matches!(
        name,
        "___get_wasm_context"
            | "___barrier"
            | "___qalloc"
            | "___qfree"
            | "___reset"
            | "___rxy"
            | "___rz"
            | "___rzz"
            | "___lazy_measure"
            | "___lazy_measure_leaked"
            | "___read_future_bool"
            | "___read_future_uint"
            | "___dec_future_refcount"
    )
}

#[derive(Clone, Copy)]
pub enum NativeResultContract {
    BeforeLocalCleanup,
    AfterSharedCleanup,
}

pub fn validate_result_passthrough_calls(
    module: &Module<'_>,
    entry: FunctionValue<'_>,
    passthrough_calls: &BTreeSet<String>,
    contract: NativeResultContract,
) -> Result<(), String> {
    let loc = AttributeLoc::Function;
    let (attribute, context) = match contract {
        NativeResultContract::BeforeLocalCleanup => ("nounwind", "with local static results"),
        NativeResultContract::AfterSharedCleanup => {
            ("nocallback", "after shared static result cleanup")
        }
    };
    let kind = Attribute::get_named_enum_kind_id(attribute);
    let unchecked: HashSet<_> = module
        .get_functions()
        .filter(|function| {
            function.count_basic_blocks() == 0
                && function.get_enum_attribute(loc, kind).is_none()
                // These tags identify calls lowered by a downstream adapter.
                // That adapter is responsible for returning through the QIR entry.
                && function.get_string_attribute(loc, "cudaq-fnid").is_none()
                && function.get_string_attribute(loc, "wasm").is_none()
                && function
                    .get_name()
                    .to_str()
                    .is_ok_and(|name| is_native_passthrough(name, passthrough_calls))
        })
        .collect();
    if unchecked.is_empty() {
        return Ok(());
    }
    let mut work = vec![entry];
    let mut visited = HashSet::new();
    while let Some(function) = work.pop() {
        if !visited.insert(function) {
            continue;
        }
        let Some(first) = function.get_first_basic_block() else {
            continue;
        };
        let reachable = reachable_predecessors(first, result_cfg_successors);
        for block in function
            .get_basic_blocks()
            .into_iter()
            .filter(|block| reachable.contains_key(block))
        {
            for instruction in block.get_instructions() {
                let Ok(call) = CallSiteValue::try_from(instruction) else {
                    continue;
                };
                // Only an entry musttail crosses the cleanup boundary. Calls
                // inside its callee inherit that side of the boundary.
                if function == entry {
                    let after_cleanup =
                        call.get_tail_call_kind() == LLVMTailCallKind::LLVMTailCallKindMustTail;
                    if after_cleanup != matches!(contract, NativeResultContract::AfterSharedCleanup)
                    {
                        continue;
                    }
                }
                if let Some(callee) = call.get_called_fn_value() {
                    if unchecked.contains(&callee) && call.get_enum_attribute(loc, kind).is_none() {
                        return Err(format!(
                            "Pass-through function `{}` must be {attribute} {context}",
                            callee.get_name().to_string_lossy()
                        ));
                    }
                    if callee.get_first_basic_block().is_some() {
                        work.push(callee);
                    }
                }
            }
        }
    }
    Ok(())
}

/// Cooper–Harvey–Kennedy immediate dominators, followed by a tree walk that
/// makes each dominance query a range containment check.
fn result_dominance_ranges(entry: BasicBlock<'_>) -> Option<HashMap<BasicBlock<'_>, Range<usize>>> {
    let mut predecessors = HashMap::<_, Vec<_>>::new();
    let mut visited = HashSet::new();
    let mut order = Vec::new();
    let mut work = vec![(entry, false)];
    while let Some((block, finished)) = work.pop() {
        if finished {
            order.push(block);
        } else if visited.insert(block) {
            work.push((block, true));
            for successor in measurement_successors(block) {
                predecessors.entry(successor).or_default().push(block);
                work.push((successor, false));
            }
        }
    }
    order.reverse();
    let ranks: HashMap<_, _> = order
        .iter()
        .copied()
        .enumerate()
        .map(|(rank, block)| (block, rank))
        .collect();
    for incoming in predecessors.values_mut() {
        // Merge later reverse-postorder predecessors first to avoid repeated
        // walks of long, overlapping dominator chains at shared exits.
        incoming.sort_unstable_by_key(|pred| std::cmp::Reverse(ranks.get(pred)));
    }
    let mut parents = HashMap::from([(entry, entry)]);
    loop {
        let mut changed = false;
        for block in order.iter().copied().skip(1) {
            let mut incoming = predecessors.get(&block)?.iter().copied();
            let mut parent = incoming.find(|pred| parents.contains_key(pred))?;
            for mut pred in incoming {
                if !parents.contains_key(&pred) {
                    continue;
                }
                // Walk up the two dominator chains in reverse postorder.
                while pred != parent {
                    if ranks.get(&pred)?.cmp(ranks.get(&parent)?).is_gt() {
                        pred = *parents.get(&pred)?;
                    } else {
                        parent = *parents.get(&parent)?;
                    }
                }
            }
            changed |= parents.insert(block, parent) != Some(parent);
        }
        if !changed {
            break;
        }
    }
    parents.remove(&entry);
    let mut children = HashMap::<_, Vec<_>>::new();
    for (block, parent) in parents {
        children.entry(parent).or_default().push(block);
    }
    let mut ranges = HashMap::<_, Range<usize>>::new();
    work.push((entry, false));
    while let Some((block, finished)) = work.pop() {
        let index = ranges.len();
        if finished {
            ranges.get_mut(&block)?.end = index;
        } else {
            ranges.insert(block, index..index);
            work.push((block, true));
            if let Some(children) = children.get(&block) {
                work.extend(children.iter().map(|child| (*child, false)));
            }
        }
    }
    Some(ranges)
}

/// Each path to a read or output must first measure or write the same result ID.
/// Both operations stop the backward search for an uninitialized path.
fn validate_entry_result_definitions<'ctx>(
    entry: FunctionValue<'ctx>,
    blocks: &ScalarCallsByBlock<'ctx>,
) -> Result<(), String> {
    let mut definitions = HashMap::<u64, HashSet<_>>::new();
    let mut early_uses = HashMap::<u64, HashSet<_>>::new();
    for (&block, (_, calls)) in blocks {
        for &LiteralResultCall { access, id, .. } in calls {
            if access != ScalarAccess::Read {
                definitions.entry(id).or_default().insert(block);
            } else if !definitions
                .get(&id)
                .is_some_and(|sites| sites.contains(&block))
            {
                early_uses.entry(id).or_default().insert(block);
            }
        }
    }
    let entry = entry.get_first_basic_block().ok_or("Missing entry block")?;
    let mut dominance = None;
    let mut uses_by_sites = HashMap::<Vec<_>, HashSet<_>>::new();
    for (id, uses) in early_uses {
        let sites = definitions.remove(&id).unwrap_or_default();
        if sites.len() == 1
            && let Some(site) = sites.iter().next()
        {
            if *site == entry {
                if uses.contains(site) {
                    return Err("Expected measurement handle".into());
                }
                continue;
            }
            let ranges = dominance
                .get_or_insert_with(|| result_dominance_ranges(entry))
                .as_ref()
                .ok_or("Failed to compute result dominance")?;
            let definition_range = ranges.get(site);
            if !uses.iter().any(|block| {
                ranges.get(block).is_some_and(|use_range| {
                    block == site
                        || !definition_range.is_some_and(|range| range.contains(&use_range.start))
                })
            }) {
                continue;
            }
        }
        // Results defined in the same blocks share the same uninitialized paths.
        let mut sites: Vec<_> = sites.into_iter().collect();
        sites.sort_unstable_by_key(BasicBlock::as_mut_ptr);
        uses_by_sites.entry(sites).or_default().extend(uses);
    }
    validate_grouped_measurement_paths(entry, uses_by_sites.into_iter())
}

/// A conditional edge fixes the value of its SSA condition. Neither a
/// constant (including undef) nor two edges to the same block give a guard.
fn branch_guard<'ctx>(
    from: BasicBlock<'ctx>,
    to: BasicBlock<'ctx>,
) -> Option<(InstructionValue<'ctx>, bool)> {
    let branch = from.get_terminator()?;
    if branch.get_opcode() != InstructionOpcode::Br {
        return None;
    }
    let condition = branch.get_operand(0)?.value()?.as_instruction_value()?;
    let mut successors = result_cfg_successors(from);
    let yes = successors.next()?;
    let no = successors.next()?;
    (yes != no).then_some((condition, yes == to))
}

type Guard<'ctx> = (InstructionValue<'ctx>, bool);

struct GuardedCfg<'ctx> {
    entry: BasicBlock<'ctx>,
    incoming: HashMap<BasicBlock<'ctx>, Vec<(BasicBlock<'ctx>, Option<Guard<'ctx>>)>>,
    repeated: HashSet<InstructionValue<'ctx>>,
}

impl<'ctx> GuardedCfg<'ctx> {
    fn from_predecessors(
        entry: BasicBlock<'ctx>,
        predecessors: HashMap<BasicBlock<'ctx>, Vec<BasicBlock<'ctx>>>,
    ) -> Self {
        let mut seen = HashSet::new();
        let mut repeated = HashSet::new();
        let mut incoming = HashMap::with_capacity(predecessors.len());
        for (block, preds) in predecessors {
            let mut edges = Vec::with_capacity(preds.len());
            for pred in preds {
                let guard = branch_guard(pred, block);
                // Count each conditional branch once, on its true edge.
                // Only another branch on the same SSA value can contradict it.
                if let Some((condition, true)) = guard
                    && !seen.insert(condition)
                {
                    repeated.insert(condition);
                }
                edges.push((pred, guard));
            }
            incoming.insert(block, edges);
        }
        Self {
            entry,
            incoming,
            repeated,
        }
    }
}

#[derive(PartialEq, Eq)]
enum MeasurementCheck {
    Measured,
    Unmeasured,
    Exhausted,
}

// Share proofs across results with the same definitions. Only split
// an inconclusive group, so unrelated reads cannot spend each other's budget.
fn has_unmeasured_path<'ctx>(
    cfg: &GuardedCfg<'ctx>,
    sites: &[BasicBlock<'ctx>],
    uses: &HashSet<BasicBlock<'ctx>>,
) -> bool {
    match check_measurement_paths(cfg, sites, uses.iter().copied()) {
        MeasurementCheck::Measured => false,
        MeasurementCheck::Unmeasured => true,
        MeasurementCheck::Exhausted => {
            uses.len() == 1
                || uses.iter().any(|&block| {
                    check_measurement_paths(cfg, sites, std::iter::once(block))
                        != MeasurementCheck::Measured
                })
        }
    }
}

/// Intersect outer requirements first. If that loses information and exposes
/// a path to entry, retry with the alternatives kept separate.
fn check_measurement_paths<'ctx>(
    cfg: &GuardedCfg<'ctx>,
    sites: &[BasicBlock<'ctx>],
    uses: impl Iterator<Item = BasicBlock<'ctx>> + Clone,
) -> MeasurementCheck {
    // Bound the extra search even when each diamond doubles the alternatives.
    const REFINEMENT_BUDGET: usize = 65_536;
    let mut merged = false;
    let mut seen = HashMap::<_, Vec<Guard<'ctx>>>::new();
    let result = walk_unmeasured_paths(
        cfg,
        sites,
        uses.clone(),
        usize::MAX,
        |block, guard, outer| {
            match seen.entry((block, guard)) {
                std::collections::hash_map::Entry::Vacant(slot) => {
                    slot.insert(outer.clone());
                }
                std::collections::hash_map::Entry::Occupied(mut slot) => {
                    let common = slot.get_mut();
                    let old_len = common.len();
                    common.retain(|fact| outer.contains(fact));
                    if common.len() == old_len {
                        return false;
                    }
                    merged = true;
                    outer.clone_from(common);
                }
            }
            true
        },
    );
    if result != MeasurementCheck::Unmeasured || !merged {
        return result;
    }
    drop(seen);
    let mut alternatives = HashSet::new();
    walk_unmeasured_paths(
        cfg,
        sites,
        uses,
        REFINEMENT_BUDGET,
        |block, guard, outer| alternatives.insert((block, guard, outer.clone())),
    )
}

fn walk_unmeasured_paths<'ctx>(
    cfg: &GuardedCfg<'ctx>,
    sites: &[BasicBlock<'ctx>],
    uses: impl Iterator<Item = BasicBlock<'ctx>>,
    mut budget: usize,
    mut visit: impl FnMut(BasicBlock<'ctx>, Option<Guard<'ctx>>, &mut Vec<Guard<'ctx>>) -> bool,
) -> MeasurementCheck {
    let mut work: Vec<_> = uses.map(|block| (block, None, Vec::new())).collect();
    while let Some((block, guard, mut outer)) = work.pop() {
        if block == cfg.entry {
            return MeasurementCheck::Unmeasured;
        }
        if !visit(block, guard, &mut outer) {
            continue;
        }
        for &(pred, edge) in cfg.incoming.get(&block).into_iter().flatten() {
            if sites
                .binary_search_by_key(&pred.as_mut_ptr(), BasicBlock::as_mut_ptr)
                .is_ok()
            {
                continue;
            }
            // Charge the edge and its facts before copying them.
            let Some(remaining) = budget.checked_sub(outer.len().saturating_add(1)) else {
                return MeasurementCheck::Exhausted;
            };
            budget = remaining;
            // Crossing a definition can reach a different loop iteration.
            // Let a still-live edge replace an expired inner guard.
            let live_upstream = |(condition, _): &Guard<'ctx>| condition.get_parent() != Some(pred);
            let upstream_guard = guard
                .filter(live_upstream)
                .or_else(|| edge.filter(live_upstream));
            let mut required = outer.clone();
            if let Some((condition, outcome)) = edge {
                let opposite = (condition, !outcome);
                if guard == Some(opposite) || required.contains(&opposite) {
                    continue;
                }
                if upstream_guard != edge
                    && cfg.repeated.contains(&condition)
                    && !required.contains(&(condition, outcome))
                {
                    required.push((condition, outcome));
                }
            }
            required.retain(live_upstream);
            work.push((pred, upstream_guard, required));
        }
    }
    MeasurementCheck::Measured
}

#[allow(
    clippy::indexing_slicing,
    reason = "all block indices address arrays sized to the same reachable CFG"
)]
fn validate_grouped_measurement_paths<'ctx>(
    entry: BasicBlock<'ctx>,
    groups: impl Iterator<Item = (Vec<BasicBlock<'ctx>>, HashSet<BasicBlock<'ctx>>)>,
) -> Result<(), String> {
    let mut groups = groups.peekable();
    if groups.peek().is_none() {
        return Ok(());
    }

    let function = entry.get_parent().ok_or("Missing parent of entry block")?;
    let mut reachable = reachable_predecessors(entry, measurement_successors);
    let blocks: Vec<_> = function
        .get_basic_blocks()
        .into_iter()
        .filter(|block| reachable.contains_key(block))
        .collect();
    let indices: HashMap<_, _> = blocks
        .iter()
        .enumerate()
        .map(|(index, &block)| (block, index))
        .collect();
    let entry_index = indices[&entry];
    let predecessors: Vec<Vec<_>> = blocks
        .into_iter()
        .map(|block| reachable[&block].iter().map(|pred| indices[pred]).collect())
        .collect();

    let mut pending = vec![0; predecessors.len()];
    let mut unexplored = vec![u64::MAX; predecessors.len()];
    let mut work = Vec::new();
    let enqueue = |block, mask, pending: &mut [u64], work: &mut Vec<usize>| {
        let queued = &mut pending[block];
        if *queued == 0 {
            work.push(block);
        }
        *queued |= mask;
    };
    // A word tracks uninitialized paths for a batch of site groups. Bits stop
    // propagating at a definition or after they have visited a block.
    let mut guarded_cfg = None;
    let mut batch = Vec::new();
    while groups.peek().is_some() {
        unexplored.fill(u64::MAX);
        batch.clear();
        for (bit, (sites, uses)) in (0..u64::BITS).zip(groups.by_ref()) {
            let mask = 1_u64.rotate_left(bit);
            for site in &sites {
                if let Some(&index) = indices.get(site) {
                    unexplored[index] &= !mask;
                }
            }
            for use_block in &uses {
                let Some(&index) = indices.get(use_block) else {
                    continue;
                };
                if index == entry_index {
                    return Err("Expected measurement handle".into());
                }
                // Start before the use block so a later definition in that
                // block cannot satisfy the use.
                for &predecessor in &predecessors[index] {
                    enqueue(predecessor, mask, &mut pending, &mut work);
                }
            }
            batch.push((sites, uses));
        }
        while let Some(block) = work.pop() {
            let mask = std::mem::take(&mut pending[block]) & unexplored[block];
            if mask == 0 {
                continue;
            }
            if block == entry_index {
                // Only groups that reached the entry need a guard-aware walk.
                let cfg = guarded_cfg.get_or_insert_with(|| {
                    GuardedCfg::from_predecessors(entry, std::mem::take(&mut reachable))
                });
                for (bit, (sites, uses)) in (0..u64::BITS).zip(&batch) {
                    if mask & 1_u64.rotate_left(bit) != 0 && has_unmeasured_path(cfg, sites, uses) {
                        return Err("Expected measurement handle".into());
                    }
                }
            }
            unexplored[block] &= !mask;
            for &predecessor in &predecessors[block] {
                enqueue(predecessor, mask, &mut pending, &mut work);
            }
        }
    }
    Ok(())
}

enum EntryResultLowering<'ctx> {
    Ssa(Option<HashMap<BasicBlock<'ctx>, usize>>),
    Slots,
    ValidateSlots,
}

/// Each definition is consumed in its own block before any intervening call or branch.
fn all_result_calls_are_adjacent_pairs(blocks: &ScalarCallsByBlock<'_>) -> bool {
    blocks.values().all(|(_, calls)| {
        calls.chunks(2).all(|pair| {
            let [definition, read] = pair else {
                return false;
            };
            definition.access != ScalarAccess::Read
                && read.access == ScalarAccess::Read
                && definition.id == read.id
                && definition.instruction.get_next_instruction() == Some(read.instruction)
        })
    })
}

fn entry_result_lowering<'ctx>(
    entry: FunctionValue<'ctx>,
    blocks: &ScalarCallsByBlock<'ctx>,
) -> EntryResultLowering<'ctx> {
    let lowering = straight_line_result_lowering(entry, blocks);
    if matches!(lowering, EntryResultLowering::ValidateSlots)
        && all_result_calls_are_adjacent_pairs(blocks)
    {
        EntryResultLowering::Ssa(None)
    } else {
        lowering
    }
}

/// A complete straight-line scan proves result availability even when
/// pending futures require slots. SSA lowering follows this execution order.
fn straight_line_result_lowering<'ctx>(
    entry: FunctionValue<'ctx>,
    blocks: &ScalarCallsByBlock<'ctx>,
) -> EntryResultLowering<'ctx> {
    use inkwell::values::Operand;

    if blocks.is_empty() {
        return EntryResultLowering::Ssa(None);
    }
    let mut pending = HashMap::new();
    let mut overwritten = false;
    let mut lexical_order = true;
    let mut seen_result_blocks = 0_usize;
    let mut block_order = HashMap::new();
    let mut next = entry.get_first_basic_block();
    while let Some(block) = next {
        if block_order.insert(block, block_order.len()).is_some() {
            break;
        }
        if let Some((lexical_index, calls)) = blocks.get(&block) {
            // Original calls are lowered in block-list order. Only blocks
            // with result operations can change the order of the SSA cache.
            lexical_order &= *lexical_index == seen_result_blocks;
            seen_result_blocks = seen_result_blocks.saturating_add(1);
            for &LiteralResultCall { access, id, .. } in calls {
                match access {
                    ScalarAccess::Measure | ScalarAccess::Write => {
                        // Only measurements create futures. Either definition can
                        // replace a pending one, which needs slot cleanup.
                        overwritten |=
                            pending.insert(id, access == ScalarAccess::Measure) == Some(true);
                    }
                    ScalarAccess::Read => {
                        let Some(future) = pending.get_mut(&id) else {
                            return EntryResultLowering::ValidateSlots;
                        };
                        *future = false;
                    }
                }
            }
        }
        let Some(terminator) = block.get_terminator() else {
            return EntryResultLowering::ValidateSlots;
        };
        let opcode = terminator.get_opcode();
        if opcode == InstructionOpcode::Return {
            if seen_result_blocks != blocks.len() {
                return EntryResultLowering::ValidateSlots;
            }
            return if !overwritten && !pending.values().any(|pending| *pending) {
                EntryResultLowering::Ssa((!lexical_order).then_some(block_order))
            } else {
                EntryResultLowering::Slots
            };
        }
        if opcode != InstructionOpcode::Br {
            return EntryResultLowering::ValidateSlots;
        }
        // A br's first operand is a block only for an unconditional branch.
        next = terminator.get_operand(0).and_then(Operand::block);
    }
    EntryResultLowering::ValidateSlots
}

enum LocalResultIndex {
    Compact(Vec<u64>),
    Declared,
}

pub struct LocalResultSlots<'ctx> {
    table: PointerValue<'ctx>,
    ty: inkwell::types::ArrayType<'ctx>,
    index: LocalResultIndex,
}

// At most 4 KiB of result slots on the supported 64-bit targets.
const STACK_RESULT_SLOTS: u32 = 256;

fn allocate_local_result_table<'ctx>(
    ctx: &'ctx Context,
    module: &Module<'ctx>,
    builder: &Builder<'ctx>,
    size: inkwell::values::IntValue<'ctx>,
) -> Result<PointerValue<'ctx>, String> {
    let ptr = ctx.ptr_type(AddressSpace::default());
    let ty = ptr.fn_type(&[ctx.i64_type().into()], false);
    let allocate = module.add_function(
        "qir_qis.allocate_static_results",
        ty,
        Some(Linkage::Private),
    );
    let b = ctx.create_builder();
    let entry = ctx.append_basic_block(allocate, "entry");
    let failure = ctx.append_basic_block(allocate, "failure");
    let success = ctx.append_basic_block(allocate, "success");
    b.position_at_end(entry);
    let heap = get_or_create_function(module, "heap_alloc", ty);
    let size_arg = allocate.get_first_param().ok_or("Missing table size")?;
    let table = b
        .build_call(heap, &[size_arg.into()], "table")
        .map_err(|e| e.to_string())?
        .try_as_basic_value()
        .basic()
        .ok_or("Missing result table pointer")?
        .into_pointer_value();
    let failed = b
        .build_is_null(table, "failed")
        .map_err(|e| e.to_string())?;
    b.build_conditional_branch(failed, failure, success)
        .map_err(|e| e.to_string())?;
    b.position_at_end(failure);
    b.build_call(
        report_allocation_failure(ctx, module),
        &[ptr.const_null().into()],
        "",
    )
    .map_err(|e| e.to_string())?;
    b.build_unreachable().map_err(|e| e.to_string())?;
    b.position_at_end(success);
    b.build_return(Some(&table)).map_err(|e| e.to_string())?;
    Ok(builder
        .build_call(allocate, &[size.into()], "static_results")
        .map_err(|e| e.to_string())?
        .try_as_basic_value()
        .basic()
        .ok_or("Missing result table pointer")?
        .into_pointer_value())
}

impl<'ctx> LocalResultSlots<'ctx> {
    pub fn slot(
        &self,
        ctx: &'ctx Context,
        module: &Module<'ctx>,
        builder: &Builder<'ctx>,
        result: PointerValue<'ctx>,
        access: ScalarAccess,
    ) -> Result<PointerValue<'ctx>, String> {
        let LocalResultIndex::Compact(ids) = &self.index else {
            let lookup =
                ensure_static_result_lookup(ctx, module, self.ty, StaticLookup::Local(access))?;
            return checked_slot_call(builder, lookup, &[result.into(), self.table.into()]);
        };
        let id = crate::convert::get_result_index(result)?;
        let index = ids
            .binary_search(&id)
            .map_err(|_insertion_index| "Missing local result slot")?;
        let index = u64::try_from(index).map_err(|e| e.to_string())?;
        let i64_type = ctx.i64_type();
        // SAFETY: the index is within the allocated table.
        unsafe {
            builder.build_gep(
                self.ty,
                self.table,
                &[i64_type.const_zero(), i64_type.const_int(index, false)],
                "result_slot",
            )
        }
        .map_err(|e| e.to_string())
    }
}

#[allow(
    clippy::too_many_lines,
    reason = "keep result table selection, allocation and matching cleanup together"
)]
pub fn initialize_static_results<'ctx>(
    ctx: &'ctx Context,
    module: &Module<'ctx>,
    entry: FunctionValue<'ctx>,
    flags: crate::aux::CapabilityFlags,
    original_calls: &mut [(FunctionValue<'ctx>, InstructionValue<'ctx>)],
) -> Result<Option<LocalResultSlots<'ctx>>, String> {
    if flags.dynamic_result_management {
        return Ok(None);
    }
    let mut count = u32::try_from(get_required_num_results(entry)?).map_err(|e| e.to_string())?;
    let local_index = if uses_shared_result_table(module, entry) {
        None
    } else if let Some(blocks) = entry_literal_result_blocks(entry)? {
        match entry_result_lowering(entry, &blocks) {
            EntryResultLowering::Ssa(order) => {
                if let Some(order) = order
                    && let Some(calls) = original_calls
                        .chunk_by_mut(|(left, _), (right, _)| left == right)
                        .find(|calls| {
                            calls
                                .first()
                                .is_some_and(|(function, _)| *function == entry)
                        })
                {
                    // Keep instruction order within each block and keep dead calls
                    // for their usual lowering diagnostics.
                    calls.sort_by_key(|(_, call)| {
                        call.get_parent()
                            .and_then(|block| order.get(&block).copied())
                            .unwrap_or(usize::MAX)
                    });
                }
                return Ok(None);
            }
            EntryResultLowering::Slots => {}
            EntryResultLowering::ValidateSlots => {
                validate_entry_result_definitions(entry, &blocks)?;
            }
        }
        // Entry-only scalar results belong to the invocation, even when
        // other resources (such as static qubits) use shared storage.
        let mut ids: Vec<_> = blocks
            .into_values()
            .flat_map(|(_, calls)| calls.into_iter().map(|call| call.id))
            .collect();
        ids.sort_unstable();
        ids.dedup();
        count = u32::try_from(ids.len()).map_err(|e| e.to_string())?;
        Some(LocalResultIndex::Compact(ids))
    } else {
        Some(LocalResultIndex::Declared)
    };
    let ty = get_dynamic_result_slot_type(ctx).array_type(count);
    let size = ty
        .size_of()
        .ok_or("Static result table must have a sized LLVM type")?;
    let heap_backed = local_index.is_some() && count > STACK_RESULT_SLOTS;
    let b = ctx.create_builder();
    let ptr = ctx.ptr_type(AddressSpace::default());
    let first = entry
        .get_first_basic_block()
        .and_then(|block| {
            block
                .get_instructions()
                .find(|instruction| instruction.get_opcode() != InstructionOpcode::Phi)
        })
        .ok_or("Missing non-PHI entry instruction")?;
    let table = if local_index.is_some() {
        b.position_before(&first);
        if heap_backed {
            allocate_local_result_table(ctx, module, &b, size)?
        } else {
            b.build_alloca(ty, "static_results")
                .map_err(|e| e.to_string())?
        }
    } else {
        let global = module.add_global(ty, None, STATIC_RESULTS);
        global.set_linkage(Linkage::Private);
        global.set_initializer(&ty.const_zero());
        global.as_pointer_value()
    };
    // Keep the empty table for static-ID bounds checks, but no lifecycle calls
    // are needed. In particular, do not split a musttail call from its return.
    if count == 0 {
        return Ok(None);
    }
    let initialize = local_index.is_none().then(|| {
        module.add_function(
            "qir_qis.init_static_results",
            ctx.void_type().fn_type(&[], false),
            Some(Linkage::Private),
        )
    });
    if let Some(initialize) = initialize {
        b.position_at_end(ctx.append_basic_block(initialize, "entry"));
    }
    // An aggregate zero store expands into hundreds of thousands of scalar
    // stores in downstream -O0 codegen at the static-result resource limit.
    b.build_memset(table, 1, ctx.i8_type().const_zero(), size)
        .map_err(|e| e.to_string())?;
    if let Some(initialize) = initialize {
        b.build_return(None).map_err(|e| e.to_string())?;
        b.position_before(&first);
        b.build_call(initialize, &[], "")
            .map_err(|e| e.to_string())?;
    }
    // Shared storage for result arrays and helper operations keeps their ABI.
    let cleanup = module.add_function(
        "qir_qis.clear_static_results",
        if local_index.is_some() {
            ctx.void_type().fn_type(&[ptr.into()], false)
        } else {
            ctx.void_type().fn_type(&[], false)
        },
        Some(Linkage::Private),
    );
    b.position_at_end(ctx.append_basic_block(cleanup, "entry"));
    let cleanup_table = cleanup
        .get_first_param()
        .map_or(table, |param| param.into_pointer_value());
    build_dynamic_array_loop(
        ctx,
        cleanup,
        &b,
        ctx.i64_type().const_int(u64::from(count), false),
        |b, i| {
            let slot = unsafe {
                b.build_gep(ty, cleanup_table, &[ctx.i64_type().const_zero(), i], "slot")
            }
            .map_err(|e| e.to_string())?;
            b.build_call(ensure_result_slot_clear(ctx, module), &[slot.into()], "")
                .map_err(|e| e.to_string())?;
            Ok(())
        },
    )?;
    if heap_backed {
        let free = get_or_create_function(
            module,
            "heap_free",
            ctx.void_type().fn_type(&[ptr.into()], false),
        );
        b.build_call(free, &[cleanup_table.into()], "")
            .map_err(|e| e.to_string())?;
    }
    b.build_return(None).map_err(|e| e.to_string())?;
    let cleanup_arg = local_index.as_ref().map(|_| table.into());
    insert_static_result_cleanup(module, entry, &b, cleanup, cleanup_arg.as_slice())?;
    Ok(local_index.map(|index| LocalResultSlots { table, ty, index }))
}

fn insert_static_result_cleanup<'ctx>(
    module: &Module<'ctx>,
    entry: FunctionValue<'ctx>,
    b: &Builder<'ctx>,
    cleanup: FunctionValue<'ctx>,
    args: &[inkwell::values::BasicMetadataValueEnum<'ctx>],
) -> Result<(), String> {
    let mut result_users = None;
    for bb in entry.get_basic_blocks() {
        if let Some(ret) = bb
            .get_terminator()
            .filter(|i| i.get_opcode() == inkwell::values::InstructionOpcode::Return)
        {
            // A result-free tail callee cannot observe the slots, so cleanup
            // can precede the call without breaking musttail/ret adjacency.
            let musttail = ret.get_previous_instruction().and_then(|instruction| {
                let instruction =
                    if instruction.get_opcode() == inkwell::values::InstructionOpcode::BitCast {
                        instruction.get_previous_instruction()?
                    } else {
                        instruction
                    };
                let call = CallSiteValue::try_from(instruction).ok()?;
                (call.get_tail_call_kind() == LLVMTailCallKind::LLVMTailCallKindMustTail)
                    .then_some((instruction, call))
            });
            let exit = if let Some((instruction, call)) = musttail {
                let callee =
                    direct_callee(call).ok_or("Function call target must be a direct function")?;
                if result_users
                    .get_or_insert_with(|| functions_reaching_result_calls(module))
                    .contains(&callee)
                {
                    return Err(
                        "Entry-point musttail calls are unsupported when the callee can use static results"
                            .into(),
                    );
                }
                instruction
            } else {
                ret
            };
            b.position_before(&exit);
            b.build_call(cleanup, args, "").map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

fn functions_reaching_result_calls<'ctx>(module: &Module<'ctx>) -> HashSet<FunctionValue<'ctx>> {
    let mut callers = HashMap::<_, Vec<_>>::new();
    for caller in module.get_functions() {
        let Some(first) = caller.get_first_basic_block() else {
            continue;
        };
        for block in reachable_predecessors(first, result_cfg_successors).into_keys() {
            for instruction in block.get_instructions() {
                if let Ok(call) = CallSiteValue::try_from(instruction)
                    && let Some(callee) = direct_callee(call)
                {
                    callers.entry(callee).or_default().push(caller);
                }
            }
        }
    }
    // Walk back through reachable calls once, even when the entry has many tail exits.
    let mut work: Vec<_> = ResultOp::ALL
        .into_iter()
        .filter_map(|(name, _)| module.get_function(name))
        .collect();
    let mut users = HashSet::new();
    while let Some(callee) = work.pop() {
        if users.insert(callee)
            && let Some(callers) = callers.get(&callee)
        {
            work.extend(callers.iter().copied());
        }
    }
    users
}

pub fn result_slot_pointer<'ctx>(
    ctx: &'ctx Context,
    module: &Module<'ctx>,
    builder: &Builder<'ctx>,
    result: PointerValue<'ctx>,
) -> Result<PointerValue<'ctx>, String> {
    let Some(table) = module.get_global(STATIC_RESULTS) else {
        return Ok(result);
    };
    let ty = table.get_value_type().into_array_type();
    let lookup = ensure_static_result_lookup(
        ctx,
        module,
        ty,
        StaticLookup::Shared(table.as_pointer_value()),
    )?;
    checked_slot_call(builder, lookup, &[result.into()])
}

fn checked_slot_call<'ctx>(
    builder: &Builder<'ctx>,
    lookup: FunctionValue<'ctx>,
    args: &[inkwell::values::BasicMetadataValueEnum<'ctx>],
) -> Result<PointerValue<'ctx>, String> {
    Ok(builder
        .build_call(lookup, args, "result_slot")
        .map_err(|e| e.to_string())?
        .try_as_basic_value()
        .basic()
        .ok_or("Missing static result slot")?
        .into_pointer_value())
}

#[derive(Clone, Copy)]
enum StaticLookup<'ctx> {
    Shared(PointerValue<'ctx>),
    Local(ScalarAccess),
}

fn freeze_result_id<'ctx>(
    b: &Builder<'ctx>,
    id: inkwell::values::IntValue<'ctx>,
) -> inkwell::values::IntValue<'ctx> {
    // An undef ID must resolve identically for the bounds check and the GEP.
    // SAFETY: the builder is positioned in the lookup entry and id is an i64.
    unsafe {
        inkwell::values::IntValue::new(llvm_sys::core::LLVMBuildFreeze(
            b.as_mut_ptr(),
            id.as_value_ref(),
            c"checked_id".as_ptr(),
        ))
    }
}

fn ensure_static_result_lookup<'ctx>(
    ctx: &'ctx Context,
    module: &Module<'ctx>,
    ty: inkwell::types::ArrayType<'ctx>,
    lookup: StaticLookup<'ctx>,
) -> Result<FunctionValue<'ctx>, String> {
    let ptr = ctx.ptr_type(AddressSpace::default());
    let (name, signature) = match lookup {
        StaticLookup::Shared(_) => (
            "qir_qis.static_result_slot",
            ptr.fn_type(&[ptr.into()], false),
        ),
        StaticLookup::Local(access) => {
            let name = match access {
                ScalarAccess::Measure | ScalarAccess::Write => "qir_qis.local_static_result_slot",
                ScalarAccess::Read => "qir_qis.measured_static_result_slot",
            };
            (name, ptr.fn_type(&[ptr.into(), ptr.into()], false))
        }
    };
    if let Some(f) = module.get_function(name) {
        return Ok(f);
    }
    let f = module.add_function(name, signature, Some(Linkage::Private));
    let table = match lookup {
        StaticLookup::Shared(table) => table,
        StaticLookup::Local(_) => f
            .get_nth_param(1)
            .ok_or("Missing local result table")?
            .into_pointer_value(),
    };
    let b = ctx.create_builder();
    b.position_at_end(ctx.append_basic_block(f, "entry"));
    let valid = ctx.append_basic_block(f, "valid");
    let invalid = ctx.append_basic_block(f, "invalid");
    let id = b
        .build_ptr_to_int(
            f.get_first_param()
                .ok_or("Missing result ID")?
                .into_pointer_value(),
            ctx.i64_type(),
            "id",
        )
        .map_err(|e| e.to_string())?;
    let id = freeze_result_id(&b, id);
    let in_range = b
        .build_int_compare(
            IntPredicate::ULT,
            id,
            ctx.i64_type().const_int(u64::from(ty.len()), false),
            "in_range",
        )
        .map_err(|e| e.to_string())?;
    b.build_conditional_branch(in_range, valid, invalid)
        .map_err(|e| e.to_string())?;
    b.position_at_end(invalid);
    build_panic_with_message(
        ctx,
        module,
        &b,
        "qir_qis.static_result_bounds_error",
        "Static result index out of bounds.",
    )?;
    b.position_at_end(valid);
    let slot = unsafe { b.build_gep(ty, table, &[ctx.i64_type().const_zero(), id], "slot") }
        .map_err(|e| e.to_string())?;
    if matches!(lookup, StaticLookup::Local(ScalarAccess::Read)) {
        // With a computed ID, only the runtime slot tells us whether the result was initialized.
        let state = b
            .build_load(ctx.i8_type(), slot, "state")
            .map_err(|e| e.to_string())?
            .into_int_value();
        let empty = b
            .build_int_compare(
                IntPredicate::EQ,
                state,
                ctx.i8_type().const_zero(),
                "unmeasured",
            )
            .map_err(|e| e.to_string())?;
        let missing = ctx.append_basic_block(f, "missing_measurement");
        let measured = ctx.append_basic_block(f, "measured");
        b.build_conditional_branch(empty, missing, measured)
            .map_err(|e| e.to_string())?;
        b.position_at_end(missing);
        build_panic_with_message(
            ctx,
            module,
            &b,
            "qir_qis.missing_measurement",
            "Expected measurement handle",
        )?;
        b.position_at_end(measured);
    }
    b.build_return(Some(&slot)).map_err(|e| e.to_string())?;
    Ok(f)
}

pub fn result_read_function<'ctx>(
    ctx: &'ctx Context,
    module: &Module<'ctx>,
    dynamic: bool,
) -> Option<FunctionValue<'ctx>> {
    if module.get_global(STATIC_RESULTS).is_none() {
        return dynamic.then(|| ensure_dynamic_result_read(ctx, module));
    }
    if let Some(f) = module.get_function("qir_qis.static_result_read") {
        return Some(f);
    }
    let ptr = ctx.ptr_type(AddressSpace::default());
    let f = module.add_function(
        "qir_qis.static_result_read",
        ctx.bool_type().fn_type(&[ptr.into()], false),
        Some(Linkage::Private),
    );
    let b = ctx.create_builder();
    b.position_at_end(ctx.append_basic_block(f, "entry"));
    let slot = result_slot_pointer(
        ctx,
        module,
        &b,
        f.get_first_param().expect("result ID").into_pointer_value(),
    )
    .expect("static slot lookup");
    let value = b
        .build_call(
            ensure_dynamic_result_read(ctx, module),
            &[slot.into()],
            "value",
        )
        .expect("read static slot")
        .try_as_basic_value()
        .basic()
        .expect("result bool");
    b.build_return(Some(&value)).expect("return bool");
    Some(f)
}

#[cfg(test)]
mod tests;
