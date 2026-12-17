//! Execution and conformance regressions for QIR result storage.
#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "test failures should report the violated contract"
)]
#![allow(
    clippy::arithmetic_side_effects,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "small deterministic test workloads and native callback ABI conversions"
)]

use crate::{qir_ll_to_bc, qir_to_qis, validate_qir};
use inkwell::{
    OptimizationLevel,
    attributes::{Attribute, AttributeLoc},
    context::Context,
    memory_buffer::MemoryBuffer,
    module::Module,
    targets::{InitializationConfig, Target},
    values::BasicValue,
};
use std::{
    alloc::{Layout, alloc, dealloc},
    cell::RefCell,
    collections::{HashMap, HashSet},
    fmt::Write,
    sync::Mutex,
};

static JIT_LOCK: Mutex<()> = Mutex::new(());

#[derive(Default, Debug)]
struct Runtime {
    allocations: HashMap<usize, Layout>,
    allocated: usize,
    freed: usize,
    peak: usize,
    fail_after: Option<usize>,
    futures: HashMap<u64, bool>,
    next_future: u64,
    reads: usize,
    decrements: usize,
    next_qubit: u64,
    live_qubits: HashSet<u64>,
    outputs: Vec<(String, Vec<bool>)>,
    int_outputs: Vec<(String, u64)>,
    errors: Vec<String>,
    reenter_on_qubit_release: bool,
    entry: Option<unsafe extern "C" fn() -> u64>,
}
thread_local! { static RUNTIME: RefCell<Runtime> = RefCell::default(); }

extern "C" fn heap_alloc(size: u64) -> *mut u8 {
    RUNTIME.with_borrow_mut(|rt| {
        if rt.fail_after.is_some_and(|limit| rt.allocated >= limit) {
            return std::ptr::null_mut();
        }
        let layout = Layout::from_size_align(size as usize, 8).unwrap();
        // SAFETY: LLVM asks for the concrete slot size; tracked layouts match dealloc.
        let ptr = unsafe { alloc(layout) };
        if !ptr.is_null() {
            rt.allocations.insert(ptr as usize, layout);
            rt.allocated += 1;
            rt.peak = rt.peak.max(rt.allocations.len());
        }
        ptr
    })
}
extern "C" fn heap_free(ptr: *mut u8) {
    if ptr.is_null() {
        return;
    }
    RUNTIME.with_borrow_mut(|rt| {
        if let Some(layout) = rt.allocations.remove(&(ptr as usize)) {
            // SAFETY: this address was allocated with exactly this layout.
            unsafe {
                dealloc(ptr, layout);
            }
            rt.freed += 1;
        } else {
            rt.errors.push("free of unowned slot".into());
        }
    });
}
extern "C" fn measure(qubit: u64) -> u64 {
    RUNTIME.with_borrow_mut(|rt| {
        rt.next_future += 1;
        rt.futures.insert(rt.next_future, qubit % 2 == 1);
        rt.next_future
    })
}
extern "C" fn read_future(future: u64) -> bool {
    RUNTIME.with_borrow_mut(|rt| {
        rt.reads += 1;
        rt.futures.get(&future).copied().unwrap_or_else(|| {
            rt.errors.push("read of dead future".into());
            false
        })
    })
}
extern "C" fn decrement(future: u64) {
    RUNTIME.with_borrow_mut(|rt| {
        rt.decrements += 1;
        if rt.futures.remove(&future).is_none() {
            rt.errors.push("double decrement".into());
        }
    });
}
extern "C" fn qubit_allocate() -> u64 {
    RUNTIME.with_borrow_mut(|rt| {
        let q = rt.next_qubit;
        rt.next_qubit += 1;
        rt.live_qubits.insert(q);
        q
    })
}
extern "C" fn runtime_panic(code: u32, message: *const u8) {
    // SAFETY: generated panic strings carry the exact payload length in their first byte.
    let length = unsafe { message.read() };
    let diagnostic = label(message, u64::from(length));
    eprintln!("diagnostic: {diagnostic}");
    let live = RUNTIME.with_borrow(|rt| rt.allocations.len());
    eprintln!("qir-qis runtime panic: {code}, live slots: {live}");
    std::process::exit(77);
}
extern "C" fn noop_qubit(_: u64) {}
extern "C" fn release_qubit(qubit: u64) {
    let entry = RUNTIME.with_borrow_mut(|rt| {
        if !rt.live_qubits.remove(&qubit) {
            rt.errors.push(format!("release of unowned qubit {qubit}"));
        }
        if std::mem::take(&mut rt.reenter_on_qubit_release) {
            rt.entry
        } else {
            None
        }
    });
    if let Some(entry) = entry {
        // SAFETY: execute_inner keeps the JIT engine alive during this callback.
        let _ = unsafe { entry() };
    }
}
extern "C" fn setup(_: u64) {}
extern "C" fn teardown() -> u64 {
    0
}
extern "C" fn rxy(_: u64, _: f64, _: f64) {}
extern "C" fn rz(_: u64, _: f64) {}
extern "C" fn rzz(_: u64, _: u64, _: f64) {}
fn label(ptr: *const u8, len: u64) -> String {
    // SAFETY: print calls pass a length-prefixed compiler-generated string.
    String::from_utf8_lossy(unsafe { std::slice::from_raw_parts(ptr.add(1), len as usize) })
        .into_owned()
}
extern "C" fn print_bool(tag: *const u8, len: u64, value: bool) {
    RUNTIME.with_borrow_mut(|rt| rt.outputs.push((label(tag, len), vec![value])));
}
extern "C" fn print_int(tag: *const u8, len: u64, value: u64) {
    RUNTIME.with_borrow_mut(|rt| rt.int_outputs.push((label(tag, len), value)));
}
#[repr(C, packed)]
struct BoolArray {
    len: i32,
    rank: i32,
    data: *const u8,
    mask: *const i32,
}
extern "C" fn print_array(tag: *const u8, len: u64, array: *const BoolArray) {
    // SAFETY: the compiler passes a packed descriptor and initialized i1 storage.
    let descriptor = unsafe { array.read_unaligned() };
    let values = unsafe { std::slice::from_raw_parts(descriptor.data, descriptor.len as usize) }
        .iter()
        .map(|v| *v != 0)
        .collect();
    RUNTIME.with_borrow_mut(|rt| rt.outputs.push((label(tag, len), values)));
}

fn qir(body: &str, helpers: &str, dynamic: bool, arrays: bool) -> String {
    qir_with_result_count(body, helpers, dynamic, arrays, 2)
}

fn qir_with_result_count(
    body: &str,
    helpers: &str,
    dynamic: bool,
    arrays: bool,
    result_count: u32,
) -> String {
    format!(
        r#"
@tag = private constant [4 x i8] c"out\00"
define i64 @entry() #0 {{
{body}
}}
{helpers}
declare ptr @__quantum__rt__result_allocate(ptr)
declare void @__quantum__rt__result_release(ptr)
declare void @__quantum__rt__result_array_allocate(i64, ptr, ptr)
declare void @__quantum__rt__result_array_release(i64, ptr)
declare void @__quantum__rt__result_array_record_output(i64, ptr, ptr)
declare void @__quantum__rt__result_record_output(ptr, ptr)
declare i1 @__quantum__rt__read_result(ptr)
declare void @__quantum__qis__mz__body(ptr, ptr) #1
attributes #0 = {{ "entry_point" "qir_profiles"="adaptive_profile" "output_labeling_schema"="schema_id" "required_num_qubits"="2" "required_num_results"="{result_count}" }}
attributes #1 = {{ "irreversible" }}
!llvm.module.flags = !{{!0, !1, !2, !3, !4, !5, !6}}
!0 = !{{i32 1, !"qir_major_version", i32 2}}
!1 = !{{i32 7, !"qir_minor_version", i32 1}}
!2 = !{{i32 1, !"dynamic_qubit_management", i1 false}}
!3 = !{{i32 1, !"dynamic_result_management", i1 {dynamic}}}
!4 = !{{i32 1, !"arrays", i1 {arrays}}}
!5 = !{{i32 1, !"ir_functions", i1 true}}
!6 = !{{i32 1, !"backwards_branching", i1 true}}
"#
    )
}

fn assert_rejected(ll: &str, expected: &str) {
    let bc = qir_ll_to_bc(ll).expect("LLVM-valid rejection fixture");
    for result in [
        validate_qir(&bc, None),
        qir_to_qis(&bc, 0, "native", None).map(|_| ()),
    ] {
        let error = result.expect_err("both public APIs must reject the input");
        assert!(
            error.contains(expected),
            "expected {expected:?}, got {error}"
        );
    }
}

#[test]
fn result_calls_must_match_their_correct_declarations() {
    // Independent of ResultOp: changing the production catalog must not change
    // the expected QIR signatures in this contract test.
    for (name, result, arguments) in [
        ("result_allocate", "ptr", "ptr null"),
        ("result_release", "void", "ptr null"),
        ("result_array_allocate", "void", "i64 0, ptr null, ptr null"),
        ("result_array_release", "void", "i64 0, ptr null"),
        (
            "result_array_record_output",
            "void",
            "i64 0, ptr null, ptr null",
        ),
        ("read_result", "i1", "ptr null"),
        ("result_record_output", "void", "ptr null, ptr null"),
        ("mz__body", "void", "ptr null, ptr null"),
        ("m__body", "void", "ptr null, ptr null"),
        ("mresetz__body", "void", "ptr null, ptr null"),
    ] {
        let namespace = if name.ends_with("__body") {
            "qis"
        } else {
            "rt"
        };
        let name = format!("__quantum__{namespace}__{name}");
        let wrong_result = if result == "void" { "i64" } else { "void" };
        let kinds = arguments.replace(" null", "").replace(" 0", "");
        let wrong_kind = if arguments.starts_with("ptr") {
            arguments.replacen("ptr null", "i64 0", 1)
        } else {
            arguments.replacen("i64 0", "ptr null", 1)
        };
        let wrong_width = arguments
            .replacen("i64 0", "i32 0", 1)
            .replacen("ptr null", "i32 0", 1);
        for call in [
            format!("call {wrong_result} @{name}({arguments})"),
            format!("call {result} @{name}()"),
            format!("call {result} @{name}({arguments}, ptr null)"),
            format!("call {result} @{name}({wrong_kind})"),
            format!("call {result} @{name}({wrong_width})"),
            format!("call {result} ({kinds}, ...) @{name}({arguments})"),
        ] {
            let extra = if name.contains("__m__") || name.contains("__mresetz__") {
                format!("declare {result} @{name}({kinds})")
            } else {
                String::new()
            };
            let ll = qir(&format!("entry:\n {call}\n ret i64 0"), &extra, true, true);
            assert_rejected(&ll, "Malformed QIR result call");
        }
    }
}

#[test]
fn qubit_array_backing_is_checked_by_validation_and_direct_translation() {
    for (declaration, call) in [
        (
            "declare void @__quantum__rt__qubit_array_allocate(i64, ptr, ptr)",
            "call void @__quantum__rt__qubit_array_allocate(i64 2, ptr %a, ptr null)",
        ),
        (
            "declare void @__quantum__rt__qubit_array_release(i64, ptr)",
            "call void @__quantum__rt__qubit_array_release(i64 2, ptr %a)",
        ),
    ] {
        let body = format!("entry:\n %a = alloca [1 x ptr]\n {call}\n ret i64 0");
        let ll = qir(&body, declaration, false, true).replace(
            "\"dynamic_qubit_management\", i1 false",
            "\"dynamic_qubit_management\", i1 true",
        );
        assert_rejected(
            &ll,
            "requested length 2 does not match backing array length 1",
        );
    }
}

#[test]
fn backing_pointer_walks_handle_cycles_and_long_valid_chains() {
    for call in [
        "call void @__quantum__rt__result_array_allocate(i64 0, ptr %p, ptr null)",
        "call void @__quantum__rt__result_array_release(i64 0, ptr %p)",
        "call void @__quantum__rt__result_array_record_output(i64 0, ptr %p, ptr @tag)",
    ] {
        for views in [
            "%p = getelementptr i8, ptr %p, i64 0",
            "%p = getelementptr i8, ptr %q, i64 0\n %q = getelementptr i8, ptr %p, i64 0",
            "%p = bitcast ptr %q to ptr\n %q = getelementptr i8, ptr %p, i64 0",
            "%p = addrspacecast ptr addrspace(1) %q to ptr\n %q = addrspacecast ptr %p to ptr addrspace(1)",
        ] {
            let ll = qir(
                &format!("entry:\n ret i64 0\ndead:\n {views}\n {call}\n unreachable"),
                "",
                true,
                true,
            );
            assert_rejected(&ll, "requires a fixed-size backing array");
        }
        let mut body = String::from("entry:\n %v0 = alloca [0 x ptr]\n");
        for index in 1..=2048 {
            writeln!(
                body,
                " %v{index} = getelementptr i8, ptr %v{}, i64 0",
                index - 1
            )
            .unwrap();
        }
        write!(body, " %p = bitcast ptr %v2048 to ptr\n {call}\n ret i64 0").unwrap();
        let bc = qir_ll_to_bc(&qir(&body, "", true, true)).unwrap();
        validate_qir(&bc, None).unwrap();
        qir_to_qis(&bc, 0, "native", None).unwrap();
    }
}

#[test]
fn static_constant_bounds_are_checked_even_with_table_storage() {
    for operation in [
        "call void @__quantum__qis__mz__body(ptr null, ptr inttoptr (i64 2 to ptr))",
        "%v = call i1 @__quantum__rt__read_result(ptr inttoptr (i64 2 to ptr))",
        "call void @__quantum__rt__result_record_output(ptr inttoptr (i64 2 to ptr), ptr @tag)",
    ] {
        for helper in [false, true] {
            if helper && operation.contains("record_output") {
                continue;
            }
            let setup = "%a = alloca [0 x ptr]\n call void @__quantum__rt__result_array_record_output(i64 0, ptr %a, ptr @tag)";
            let (body, helpers) = if helper {
                (
                    format!("entry:\n {setup}\n call void @helper()\n ret i64 0"),
                    format!("define void @helper() {{\n {operation}\n ret void\n}}"),
                )
            } else {
                (
                    format!("entry:\n {setup}\n {operation}\n ret i64 0"),
                    String::new(),
                )
            };
            assert_rejected(
                &qir(&body, &helpers, false, true),
                "Result index 2 exceeds required_num_results (2)",
            );
        }
    }
}

#[test]
fn annotated_helpers_and_transitive_callers_preserve_slot_effects() {
    let helpers = r"
define void @measure(ptr writeonly %r) memory(argmem: write) nofree nosync willreturn {
  call void @__quantum__qis__mz__body(ptr inttoptr (i64 1 to ptr), ptr %r)
  ret void
}
define i1 @read(ptr noundef readonly %r) noinline nounwind memory(argmem: read) nofree nosync willreturn {
  %v = call i1 @__quantum__rt__read_result(ptr %r)
  ret i1 %v
}
define i1 @outer(ptr readonly %r) memory(argmem: read) nofree nosync willreturn {
  %v = call i1 @read(ptr readonly %r) memory(argmem: read) nofree nosync willreturn
  ret i1 %v
}
";
    for dynamic in [false, true] {
        let (allocate, result, release) = if dynamic {
            (
                "%r = call ptr @__quantum__rt__result_allocate(ptr null)",
                "%r",
                "call void @__quantum__rt__result_release(ptr %r)",
            )
        } else {
            ("", "null", "")
        };
        let body = format!(
            r"entry:
  {allocate}
  call void @measure(ptr writeonly {result}) memory(argmem: write) nofree nosync willreturn
  %a = call i1 @outer(ptr readonly {result}) memory(argmem: read) nofree nosync willreturn
  %b = call i1 @outer(ptr readonly {result}) memory(argmem: read) nofree nosync willreturn
  call void @measure(ptr writeonly {result}) memory(argmem: write) nofree nosync willreturn
  call void @measure(ptr writeonly {result}) memory(argmem: write) nofree nosync willreturn
  %c = call i1 @outer(ptr readonly {result}) memory(argmem: read) nofree nosync willreturn
  {release}
  %ab = and i1 %a, %b
  %abc = and i1 %ab, %c
  %answer = zext i1 %abc to i64
  ret i64 %answer"
        );
        let ll = qir(&body, helpers, dynamic, false);
        let output = qir_to_qis(&qir_ll_to_bc(&ll).unwrap(), 0, "native", None).unwrap();
        let ctx = Context::create();
        let module = Module::parse_bitcode_from_buffer(
            &MemoryBuffer::create_from_memory_range_copy(&output, "qis"),
            &ctx,
        )
        .unwrap();
        for name in ["read", "outer", "measure"] {
            let function = module.get_function(name).unwrap();
            for effect in ["memory", "nofree", "nosync", "willreturn"] {
                assert!(
                    function
                        .get_enum_attribute(
                            AttributeLoc::Function,
                            Attribute::get_named_enum_kind_id(effect)
                        )
                        .is_none()
                );
            }
            for effect in ["readonly", "writeonly"] {
                assert!(
                    function
                        .get_enum_attribute(
                            AttributeLoc::Param(0),
                            Attribute::get_named_enum_kind_id(effect)
                        )
                        .is_none()
                );
            }
        }
        let reader = module.get_function("read").unwrap();
        for preserved in ["noinline", "nounwind"] {
            assert!(
                reader
                    .get_enum_attribute(
                        AttributeLoc::Function,
                        Attribute::get_named_enum_kind_id(preserved)
                    )
                    .is_some()
            );
        }
        assert!(
            reader
                .get_enum_attribute(
                    AttributeLoc::Param(0),
                    Attribute::get_named_enum_kind_id("noundef")
                )
                .is_some()
        );
        for level in 0..=3 {
            let rt = execute(&ll, level, None, 1);
            assert_eq!((rt.reads, rt.decrements), (2, 3));
            assert_eq!(
                (rt.allocated, rt.freed),
                if dynamic { (1, 1) } else { (0, 0) }
            );
        }
    }
}

#[test]
fn reused_runtime_declarations_do_not_constrain_generated_calls() {
    let ll = qir(
        r"entry:
  %r = call ptr @__quantum__rt__result_allocate(ptr null)
  call void @__quantum__qis__mz__body(ptr inttoptr (i64 1 to ptr), ptr %r)
  %a = call i1 @__quantum__rt__read_result(ptr %r)
  %b = call i1 @__quantum__rt__read_result(ptr %r)
  call void @__quantum__rt__result_release(ptr %r)
  %both = and i1 %a, %b
  %answer = zext i1 %both to i64
  ret i64 %answer",
        r"declare i1 @___read_future_bool(i64) memory(none) nofree nosync speculatable willreturn
declare void @___dec_future_refcount(i64) memory(none) nofree nosync willreturn",
        true,
        false,
    );
    // Direct translation accepts these existing runtime declarations; public QIR
    // validation intentionally keeps its narrower external-function policy.
    for level in 0..=3 {
        let rt = execute_inner(&ll, level, None, 1, false, false, |_| {});
        assert_eq!(
            (rt.reads, rt.decrements, rt.allocated, rt.freed),
            (1, 1, 1, 1)
        );
    }
}

#[test]
fn fixture_lowering_has_expected_storage_without_snapshotting_entire_modules() {
    for (ll, dynamic) in [
        (
            include_str!("../../tests/data/static_result_array.ll"),
            false,
        ),
        (
            include_str!("../../tests/data/dynamic_result_lifetimes.ll"),
            true,
        ),
    ] {
        let bc = qir_ll_to_bc(ll).unwrap();
        validate_qir(&bc, None).unwrap();
        let output = qir_to_qis(&bc, 0, "native", None).unwrap();
        let ctx = Context::create();
        let module = Module::parse_bitcode_from_buffer(
            &MemoryBuffer::create_from_memory_range_copy(&output, "qis"),
            &ctx,
        )
        .unwrap();
        module.verify().unwrap();
        assert_eq!(module.get_function("heap_alloc").is_some(), dynamic);
        assert_eq!(module.get_function("heap_free").is_some(), dynamic);
        assert_eq!(module.get_global(super::STATIC_RESULTS).is_some(), !dynamic);
    }
}

fn execute(ll: &str, optimization: u32, fail_after: Option<usize>, expected_exit: u64) -> Runtime {
    execute_inner(
        ll,
        optimization,
        fail_after,
        expected_exit,
        true,
        false,
        |_| {},
    )
}

fn test_target(optimization: u32) -> &'static str {
    if cfg!(windows) && optimization > 0 {
        "x86-64"
    } else {
        "native"
    }
}

fn execute_inner(
    ll: &str,
    optimization: u32,
    fail_after: Option<usize>,
    expected_exit: u64,
    validate: bool,
    reenter_on_release: bool,
    inspect: impl FnOnce(&Module<'_>),
) -> Runtime {
    let _guard = JIT_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    RUNTIME.with_borrow_mut(|rt| {
        *rt = Runtime {
            fail_after,
            // Dynamic release treats a null handle as a no-op. Start at an
            // even nonzero ID to preserve the fixtures' measurement parity.
            next_qubit: 2,
            ..Runtime::default()
        }
    });
    let bc = qir_ll_to_bc(ll).expect("parse QIR");
    if validate {
        validate_qir(&bc, None).expect("spec-valid QIR");
    }
    let compiled =
        qir_to_qis(&bc, optimization, test_target(optimization), None).expect("translate QIR");
    let ctx = Context::create();
    let buffer = MemoryBuffer::create_from_memory_range_copy(&compiled, "qis");
    let module = Module::parse_bitcode_from_buffer(&buffer, &ctx).unwrap();
    module.verify().expect("LLVM-verifiable translation");
    inspect(&module);
    Target::initialize_native(&InitializationConfig::default()).unwrap();
    let engine = module
        .create_jit_execution_engine(OptimizationLevel::None)
        .unwrap();
    for (name, address) in [
        ("heap_alloc", heap_alloc as *const () as usize),
        ("heap_free", heap_free as *const () as usize),
        ("___lazy_measure", measure as *const () as usize),
        ("___read_future_bool", read_future as *const () as usize),
        ("___dec_future_refcount", decrement as *const () as usize),
        ("___qalloc", qubit_allocate as *const () as usize),
        ("___qfree", release_qubit as *const () as usize),
        ("___reset", noop_qubit as *const () as usize),
        ("print_bool", print_bool as *const () as usize),
        ("print_bool_arr", print_array as *const () as usize),
        ("print_int", print_int as *const () as usize),
        ("___rxy", rxy as *const () as usize),
        ("___rz", rz as *const () as usize),
        ("___rzz", rzz as *const () as usize),
        ("panic", runtime_panic as *const () as usize),
        ("setup", setup as *const () as usize),
        ("teardown", teardown as *const () as usize),
    ] {
        if let Some(function) = module.get_function(name) {
            engine.add_global_mapping(&function, address);
        }
    }
    // SAFETY: the fixture entry has exactly the declared C ABI and runtime stubs.
    let result = unsafe {
        let entry = engine
            .get_function::<unsafe extern "C" fn() -> u64>("___user_qir_entry")
            .unwrap();
        if reenter_on_release {
            RUNTIME.with_borrow_mut(|rt| {
                rt.next_qubit = 1;
                rt.reenter_on_qubit_release = true;
                rt.entry = Some(entry.as_raw());
            });
        }
        entry.call()
    };
    assert_eq!(result, expected_exit);
    let runtime = RUNTIME.with_borrow_mut(std::mem::take);
    assert!(runtime.errors.is_empty(), "{:?}", runtime.errors);
    assert!(
        runtime.live_qubits.is_empty(),
        "leaked qubits: {:?}",
        runtime.live_qubits
    );
    assert!(
        runtime.allocations.is_empty(),
        "leaked result slots: {runtime:?}"
    );
    assert!(runtime.futures.is_empty(), "leaked futures: {runtime:?}");
    runtime
}

const WRITABLE_SCALAR: &str = include_str!("../../tests/data/writable_scalar.ll");
const WRITABLE_CONDITIONAL: &str = include_str!("../../tests/data/writable_conditional.ll");
const WRITABLE_STATIC: &str = include_str!("../../tests/data/writable_static_id.ll");
const WRITABLE_DYNAMIC: &str = include_str!("../../tests/data/writable_dynamic_array.ll");

fn writable_qir(body: &str, helpers: &str) -> String {
    let declarations = format!("declare void @__quantum__rt__write_result(i1, ptr)\n{helpers}");
    let ll = qir(body, &declarations, false, false).replace("!5, !6}", "!5, !6, !7}");
    format!("{ll}\n!7 = !{{i32 1, !\"writable_results\", i1 true}}")
}

#[test]
fn writable_results_require_an_enabled_boolean_flag_only_for_calls() {
    let flag = r#""writable_results", i1 true"#;
    for disabled in [r#""writable_results", i1 false"#, r#""unused", i1 true"#] {
        assert_rejected(
            &WRITABLE_SCALAR.replace(flag, disabled),
            "__quantum__rt__write_result requires `writable_results=true`",
        );
        let unused = writable_qir("entry:\n  ret i64 0", "").replace(flag, disabled);
        validate_qir(&qir_ll_to_bc(&unused).unwrap(), None).unwrap();
    }
    let invalid = WRITABLE_SCALAR.replace(flag, r#""writable_results", i32 1"#);
    let bc = qir_ll_to_bc(&invalid).unwrap();
    assert!(
        validate_qir(&bc, None)
            .unwrap_err()
            .contains("Unsupported writable_results: expected one of i1 false, i1 true")
    );
    qir_to_qis(&bc, 0, "native", None).expect_err("malformed flag cannot enable writes");
}

#[test]
fn writable_results_preserve_supported_qir_versions() {
    let v2 = WRITABLE_SCALAR.replace(
        "\"qir_minor_version\", i32 1",
        "\"qir_minor_version\", i32 0",
    );
    let v1 = format!(
        "%Result = type opaque\n{}",
        v2.replace(
            "\"qir_major_version\", i32 2",
            "\"qir_major_version\", i32 1"
        )
        .replace("ptr", "%Result*")
        .replace("%Result* @tag", "i8* @tag")
        .replace(
            "record_output(%Result*, %Result*)",
            "record_output(%Result*, i8*)"
        )
    );
    for ll in [&v1, &v2] {
        for level in [0, 2] {
            let rt = execute(ll, level, None, 0);
            assert_eq!(rt.outputs, [("USER:RESULT:bit".into(), vec![true])]);
        }
    }
}

#[test]
fn writable_result_contract_rejects_bad_types_and_ids() {
    for signature in [
        "i1 @__quantum__rt__write_result(i1, ptr)",
        "void @__quantum__rt__write_result(ptr)",
        "void @__quantum__rt__write_result(i8, ptr)",
        "void @__quantum__rt__write_result(i1, i64)",
        "void @__quantum__rt__write_result(i1, ptr, ...)",
    ] {
        let ll = WRITABLE_SCALAR.replace("void @__quantum__rt__write_result(i1, ptr)", signature);
        assert_rejected(&ll, "Malformed QIR result function declaration");
    }
    for args in [
        "i8 1, ptr null",
        "i1 true",
        "i1 true, i64 0",
        "ptr null, i1 true",
    ] {
        let ll = WRITABLE_SCALAR.replace("i1 false, ptr null", args);
        assert_rejected(&ll, "Malformed QIR result call");
    }
    let out_of_bounds = WRITABLE_SCALAR.replace(
        "i1 false, ptr null",
        "i1 false, ptr inttoptr (i64 1 to ptr)",
    );
    assert_rejected(
        &out_of_bounds,
        "Result index 1 exceeds required_num_results (1)",
    );
    assert_rejected(
        &WRITABLE_STATIC.replace("i1 true, ptr %id", "i1 true, ptr @tag"),
        "Invalid static result ID",
    );
}

#[test]
fn writable_results_execute_with_expected_future_lifetimes() {
    // The JIT measures odd qubit IDs as true. Swap the guard to exercise the skipped path too.
    let skipped = WRITABLE_CONDITIONAL.replace(
        "mz__body(ptr inttoptr (i64 1 to ptr),",
        "mz__body(ptr null,",
    );
    let computed_false = WRITABLE_STATIC.replace("i1 true, ptr %id", "i1 false, ptr %id");
    for (ll, label, bits, reads, decrements) in [
        (WRITABLE_SCALAR, "USER:RESULT:bit", vec![true], 0, 0),
        (
            WRITABLE_CONDITIONAL,
            "USER:RESULT:default",
            vec![false],
            2,
            2,
        ),
        (&skipped, "USER:RESULT:default", vec![true], 1, 1),
        (WRITABLE_STATIC, "USER:RESULT:slot", vec![true], 1, 1),
        (&computed_false, "USER:RESULT:slot", vec![false], 1, 1),
        (
            WRITABLE_DYNAMIC,
            "USER:RESULT_ARRAY:bits",
            vec![true, false],
            0,
            1,
        ),
    ] {
        for level in [0, 2] {
            let rt = execute(ll, level, None, 0);
            assert_eq!(rt.outputs, [(label.into(), bits.clone())]);
            assert_eq!((rt.reads, rt.decrements), (reads, decrements));
        }
    }
}

#[test]
fn writable_results_preserve_ssa_and_reject_missing_definitions() {
    let bc = qir_ll_to_bc(WRITABLE_SCALAR).unwrap();
    let out = qir_to_qis(&bc, 0, "native", None).unwrap();
    let ctx = Context::create();
    let module = Module::parse_bitcode_from_buffer(
        &MemoryBuffer::create_from_memory_range_copy(&out, "scalar"),
        &ctx,
    )
    .unwrap();
    assert_no_result_slots(&module);
    assert!(module.get_function("___read_future_bool").is_none());
    let missing_default = WRITABLE_CONDITIONAL.replace(
        "call void @__quantum__rt__write_result(i1 true, ptr null)",
        "",
    );
    assert_measurement_proof_fails(&missing_default);
}

fn writable_branch(take_then: bool, then_body: &str, else_body: &str, join: &str) -> String {
    // Use a measured guard so the optimizer cannot fold away the untaken path.
    let guard = u64::from(take_then);
    writable_qir(
        &format!(
            "entry:
  call void @__quantum__qis__mz__body(ptr inttoptr (i64 {guard} to ptr), ptr inttoptr (i64 1 to ptr))
  %cond = call i1 @__quantum__rt__read_result(ptr inttoptr (i64 1 to ptr))
  br i1 %cond, label %then, label %else
then:
  {then_body}
  br label %join
else:
  {else_body}
  br label %join
join:
  {join}
  %exit = zext i1 %value to i64
  ret i64 %exit"
        ),
        "declare void @__quantum__rt__bool_record_output(i1, ptr)",
    )
}

#[test]
fn writable_results_require_a_definition_on_each_path_to_a_join() {
    let write = "call void @__quantum__rt__write_result(i1 false, ptr null)";
    let join = "%value = call i1 @__quantum__rt__read_result(ptr null)
  call void @__quantum__rt__result_record_output(ptr null, ptr @tag)";
    for (otherwise, measures) in [
        (
            "call void @__quantum__rt__write_result(i1 true, ptr null)",
            false,
        ),
        (
            "call void @__quantum__qis__mz__body(ptr inttoptr (i64 1 to ptr), ptr null)",
            true,
        ),
    ] {
        for take_then in [false, true] {
            let ll = writable_branch(take_then, write, otherwise, join);
            let futures = 1 + usize::from(measures && !take_then);
            for level in [0, 2] {
                let rt = execute(&ll, level, None, u64::from(!take_then));
                assert_eq!(rt.outputs, [("USER:RESULT:out".into(), vec![!take_then])]);
                assert_eq!((rt.reads, rt.decrements), (futures, futures));
            }
        }
    }
    assert_measurement_proof_fails(&writable_branch(false, write, "", join));
}

#[test]
fn adjacent_writable_result_pairs_across_a_branch_avoid_slots() {
    for take_then in [false, true] {
        let ll = writable_branch(
            take_then,
            "call void @__quantum__rt__write_result(i1 false, ptr null)
  %a = call i1 @__quantum__rt__read_result(ptr null)",
            "call void @__quantum__rt__write_result(i1 true, ptr null)
  %b = call i1 @__quantum__rt__read_result(ptr null)",
            "%value = phi i1 [ %a, %then ], [ %b, %else ]
  call void @__quantum__rt__bool_record_output(i1 %value, ptr @tag)",
        );
        for level in [0, 2] {
            let rt = execute_inner(
                &ll,
                level,
                None,
                u64::from(!take_then),
                true,
                false,
                assert_no_result_slots,
            );
            assert_eq!(rt.outputs, [("USER:BOOL:out".into(), vec![!take_then])]);
            assert_eq!((rt.reads, rt.decrements), (1, 1));
        }
    }
}

#[test]
fn writable_results_drop_pending_but_never_cached_futures() {
    for (read, reads) in [
        ("", 0),
        ("%old = call i1 @__quantum__rt__read_result(ptr null)", 1),
    ] {
        let ll = writable_qir(
            &format!(
                "entry:
  call void @__quantum__qis__mz__body(ptr null, ptr null)
  {read}
  call void @__quantum__rt__write_result(i1 true, ptr null)
  call void @__quantum__rt__result_record_output(ptr null, ptr @tag)
  ret i64 0"
            ),
            "",
        );
        for level in [0, 2] {
            let rt = execute(&ll, level, None, 0);
            assert_eq!(rt.outputs, [("USER:RESULT:out".into(), vec![true])]);
            assert_eq!((rt.reads, rt.decrements), (reads, 1));
        }
    }
}

#[test]
fn writable_results_share_helper_slots_and_release_overwritten_measurements() {
    let ll = writable_qir(
        "entry:
  call void @__quantum__qis__mz__body(ptr null, ptr null)
  call void @set(ptr null, i1 true)
  call void @__quantum__rt__result_record_output(ptr null, ptr @tag)
  ret i64 0",
        "define void @set(ptr %id, i1 %bit) {
  call void @__quantum__rt__write_result(i1 %bit, ptr %id)
  ret void
}",
    );
    for level in [0, 2] {
        let rt = execute(&ll, level, None, 0);
        assert_eq!(rt.outputs, [("USER:RESULT:out".into(), vec![true])]);
        assert_eq!((rt.reads, rt.decrements), (0, 1));
    }
    assert_rejected(
        &ll.replace("writable_results", "disabled"),
        "writable_results=true",
    );
}

#[test]
fn result_capabilities_follow_spec_matrix() {
    // QIR Memory_Management.md: array output is independent of dynamic allocation.
    // https://github.com/qir-alliance/qir-spec/blob/b5e157ca399538f83f570fb49eab5fa5db474c83/specification/Memory_Management.md
    for arrays in [false, true] {
        for dynamic in [false, true] {
            for (call, expected) in [
                (
                    "call void @__quantum__rt__result_array_record_output(i64 1, ptr %a, ptr @tag)",
                    arrays,
                ),
                (
                    "%r = call ptr @__quantum__rt__result_allocate(ptr null)",
                    dynamic,
                ),
                (
                    "call void @__quantum__rt__result_release(ptr null)",
                    dynamic,
                ),
                (
                    "call void @__quantum__rt__result_array_allocate(i64 1, ptr %a, ptr null)",
                    arrays && dynamic,
                ),
                (
                    "call void @__quantum__rt__result_array_release(i64 1, ptr %a)",
                    arrays && dynamic,
                ),
            ] {
                let ll = qir(
                    &format!("entry:\n %a = alloca [1 x ptr]\n {call}\n ret i64 0"),
                    "",
                    dynamic,
                    arrays,
                );
                assert_eq!(
                    validate_qir(&qir_ll_to_bc(&ll).unwrap(), None).is_ok(),
                    expected,
                    "{call}, arrays={arrays}, dynamic={dynamic}"
                );
                assert_eq!(
                    qir_to_qis(&qir_ll_to_bc(&ll).unwrap(), 0, "native", None).is_ok(),
                    expected,
                    "direct translation: {call}, arrays={arrays}, dynamic={dynamic}"
                );
            }
        }
    }
}

#[test]
fn entry_scalar_storage_is_isolated_across_overlapping_invocations() {
    let ll = qir(
        r"entry:
  %q = call ptr @__quantum__rt__qubit_allocate(ptr null)
  call void @__quantum__qis__mz__body(ptr %q, ptr null)
  call void @__quantum__rt__qubit_release(ptr %q)
  br i1 true, label %output, label %unread
output:
  call void @__quantum__rt__result_record_output(ptr null, ptr @tag)
  ret i64 0
unread:
  ret i64 0",
        r"declare ptr @__quantum__rt__qubit_allocate(ptr)
declare void @__quantum__rt__qubit_release(ptr)",
        false,
        false,
    )
    .replace(
        "\"dynamic_qubit_management\", i1 false",
        "\"dynamic_qubit_management\", i1 true",
    );
    let loaded = ll
        .replace("\"arrays\", i1 false", "\"arrays\", i1 true")
        .replace("ptr %q, ptr null)", "ptr %q, ptr %id)")
        .replace(
            "%q = call",
            "%a = alloca [1 x ptr]\n store ptr null, ptr %a\n %id = load ptr, ptr %a\n %q = call",
        );
    for (ll, level) in [&ll, &loaded]
        .into_iter()
        .flat_map(|ll| [0, 2].map(|level| (ll, level)))
    {
        let rt = execute_inner(ll, level, None, 0, true, true, |_| {});
        assert_eq!(
            rt.outputs,
            vec![
                ("USER:RESULT:out".into(), vec![false]),
                ("USER:RESULT:out".into(), vec![true]),
            ]
        );
        assert_eq!((rt.reads, rt.decrements), (2, 2));
    }
}

#[test]
fn branching_static_qubit_entry_uses_local_result_slots() {
    let ll = qir(
        r"entry:
  call void @__quantum__qis__mz__body(ptr null, ptr null)
  %value = call i1 @__quantum__rt__read_result(ptr null)
  br i1 %value, label %out, label %skip
out:
  call void @__quantum__rt__result_record_output(ptr null, ptr @tag)
  ret i64 0
skip:
  ret i64 0",
        "",
        false,
        false,
    );
    let bc = qir_ll_to_bc(&ll).unwrap();
    validate_qir(&bc, None).unwrap();
    let output = qir_to_qis(&bc, 0, "native", None).unwrap();
    let ctx = Context::create();
    let buffer = MemoryBuffer::create_from_memory_range_copy(&output, "local_result_slots");
    let module = Module::parse_bitcode_from_buffer(&buffer, &ctx).unwrap();
    module.verify().unwrap();
    assert!(module.get_global(super::STATIC_RESULTS).is_none());
    assert!(
        has_local_result_table(&module),
        "expected stack-backed result slots in the static-qubit entry"
    );
}

fn assert_no_result_slots(module: &Module<'_>) {
    assert!(module.get_function("qir_qis.result_clear").is_none());
    assert!(module.get_global(super::STATIC_RESULTS).is_none());
    assert!(!has_local_result_table(module));
}

fn has_local_result_table(module: &Module<'_>) -> bool {
    module
        .get_function("___user_qir_entry")
        .unwrap()
        .get_first_basic_block()
        .unwrap()
        .get_instructions()
        .any(|instruction| {
            instruction.get_opcode() == inkwell::values::InstructionOpcode::Alloca
                && instruction
                    .get_name()
                    .is_some_and(|name| name.to_bytes() == b"static_results")
        })
}

fn unread_static_measurements(count: u32, musttail: bool) -> String {
    let mut body = String::from("entry:\n");
    let helpers = if musttail {
        body.push_str("  %q = call ptr @__quantum__rt__qubit_allocate(ptr null)\n");
        "declare ptr @__quantum__rt__qubit_allocate(ptr)\ndeclare void @__quantum__rt__qubit_release(ptr)\ndefine i64 @helper() { ret i64 0 }"
    } else {
        ""
    };
    let qubit = if musttail { "%q" } else { "null" };
    for id in 0..count {
        writeln!(
            body,
            "  call void @__quantum__qis__mz__body(ptr {qubit}, ptr inttoptr (i64 {id} to ptr))"
        )
        .unwrap();
    }
    if musttail {
        body.push_str("  call void @__quantum__rt__qubit_release(ptr %q)\n  %value = musttail call i64 @helper()\n  ret i64 %value");
    } else {
        body.push_str("  ret i64 0");
    }
    qir(&body, helpers, false, false)
        .replace(
            "\"required_num_results\"=\"2\"",
            &format!("\"required_num_results\"=\"{count}\""),
        )
        .replace(
            "\"dynamic_qubit_management\", i1 false",
            &format!("\"dynamic_qubit_management\", i1 {musttail}"),
        )
}

fn unread_computed_result(count: u32, musttail: bool) -> String {
    unread_static_measurements(1, musttail)
        .replace("\"arrays\", i1 false", "\"arrays\", i1 true")
        .replace(
            "\"required_num_results\"=\"1\"",
            &format!("\"required_num_results\"=\"{count}\""),
        )
        .replace(
            "entry:\n",
            "entry:\n %a = alloca [1 x ptr]\n store ptr null, ptr %a\n %id = load ptr, ptr %a\n",
        )
        .replace("ptr inttoptr (i64 0 to ptr)", "ptr %id")
}

#[test]
fn sparse_literal_with_arrays_uses_only_one_local_slot() {
    let ll = unread_static_measurements(1, false)
        .replace("\"arrays\", i1 false", "\"arrays\", i1 true")
        .replace(
            "\"required_num_results\"=\"1\"",
            "\"required_num_results\"=\"257\"",
        )
        .replace("i64 0 to ptr", "i64 256 to ptr");
    for level in [0, 2] {
        let rt = execute(&ll, level, Some(0), 0);
        assert_eq!((rt.allocated, rt.decrements), (0, 1));
    }
}

#[test]
fn computed_result_cleanup_precedes_musttail() {
    for (count, allocations) in [(256, 0), (257, 1)] {
        for level in [0, 2] {
            let rt = execute(&unread_computed_result(count, true), level, None, 0);
            assert_eq!((rt.allocated, rt.freed), (allocations, allocations));
            assert_eq!((rt.reads, rt.decrements), (0, 1));
        }
    }
}

#[test]
fn local_result_tables_use_heap_above_stack_budget() {
    for musttail in [false, true] {
        for (count, allocations) in [
            (super::STACK_RESULT_SLOTS, 0),
            (super::STACK_RESULT_SLOTS + 1, 1),
        ] {
            let rt = execute(&unread_static_measurements(count, musttail), 0, None, 0);
            assert_eq!((rt.allocated, rt.freed), (allocations, allocations));
            assert_eq!((rt.reads, rt.decrements), (0, count as usize));
        }
    }
}

#[test]
fn static_result_storage_preserves_leading_entry_phi() {
    let ll = qir(
        r"entry:
  %unused = phi i64
  %q = call ptr @__quantum__rt__qubit_allocate(ptr null)
  call void @__quantum__qis__mz__body(ptr %q, ptr null)
  call void @__quantum__rt__qubit_release(ptr %q)
  ret i64 0",
        "declare ptr @__quantum__rt__qubit_allocate(ptr)\ndeclare void @__quantum__rt__qubit_release(ptr)",
        false,
        false,
    )
    .replace(
        "\"dynamic_qubit_management\", i1 false",
        "\"dynamic_qubit_management\", i1 true",
    );
    for level in [0, 2] {
        let rt = execute(&ll, level, None, 0);
        assert_eq!((rt.reads, rt.decrements), (0, 1));
    }
}

#[rstest::rstest]
fn reordered_straight_line_blocks_keep_the_ssa_fast_path_above_stack_budget(
    #[values(false, true)] arrays: bool,
) {
    let count = super::STACK_RESULT_SLOTS + 1;
    for split_reads_into_exit in [false, true] {
        let mut measure = String::new();
        let mut exit = String::new();
        for id in 0..count {
            let qubit = (id + 1) % 2;
            writeln!(
                measure,
                "  call void @__quantum__qis__mz__body(ptr inttoptr (i64 {qubit} to ptr), ptr inttoptr (i64 {id} to ptr))"
            )
            .unwrap();
            let reads = if split_reads_into_exit {
                &mut exit
            } else {
                &mut measure
            };
            writeln!(
                reads,
                "  %r{id} = call i1 @__quantum__rt__read_result(ptr inttoptr (i64 {id} to ptr))"
            )
            .unwrap();
        }
        let body = format!(
            "entry:\n  br label %measure\nexit:\n{exit}  %out = zext i1 %r0 to i64\n  ret i64 %out\nmeasure:\n{measure}  br label %exit"
        );
        let ll = qir(&body, "", false, arrays).replace(
            "\"required_num_results\"=\"2\"",
            &format!("\"required_num_results\"=\"{count}\""),
        );
        let ll = if arrays {
            ll.replace("exit:\n", "dead:\n %id = select i1 true, ptr null, ptr null\n call void @__quantum__qis__mz__body(ptr null, ptr %id)\n unreachable\nexit:\n")
        } else {
            ll
        };
        let bc = qir_ll_to_bc(&ll).unwrap();
        validate_qir(&bc, None).unwrap();
        let output = qir_to_qis(&bc, 0, "native", None).unwrap();
        let ctx = Context::create();
        let buffer = MemoryBuffer::create_from_memory_range_copy(&output, "reordered_blocks");
        let module = Module::parse_bitcode_from_buffer(&buffer, &ctx).unwrap();
        module.verify().unwrap();
        assert!(module.get_function("heap_alloc").is_none());
        assert!(module.get_function("heap_free").is_none());
        assert!(module.get_function("qir_qis.result_set_pending").is_none());
        for level in [0, 2] {
            let rt = execute(&ll, level, None, 1);
            assert_eq!(
                (rt.reads, rt.decrements, rt.allocated),
                (count as usize, count as usize, 0)
            );
        }
    }
}

#[test]
fn unreachable_static_measurements_do_not_allocate_result_slots() {
    let count = super::STACK_RESULT_SLOTS + 1;
    let reachable = unread_static_measurements(count, false);
    let dead = reachable.replacen("entry:\n", "entry:\n ret i64 0\ndead:\n", 1);
    for attrs in ["", "noinline optnone "] {
        let ll = dead.replacen("\"entry_point\"", &format!("{attrs}\"entry_point\""), 1);
        let bc = qir_ll_to_bc(&ll).unwrap();
        validate_qir(&bc, None).unwrap();
        for level in [0, 2] {
            let output = qir_to_qis(&bc, level, test_target(level), None).unwrap();
            let ctx = Context::create();
            let buffer = MemoryBuffer::create_from_memory_range_copy(&output, "dead_measurements");
            let module = Module::parse_bitcode_from_buffer(&buffer, &ctx).unwrap();
            module.verify().unwrap();
            if level == 0 && !attrs.is_empty() {
                let entry = module.get_function("___user_qir_entry").unwrap();
                let kind = inkwell::attributes::Attribute::get_named_enum_kind_id("optnone");
                assert!(
                    entry
                        .get_enum_attribute(inkwell::attributes::AttributeLoc::Function, kind)
                        .is_some()
                );
            }
            assert!(module.get_function("heap_alloc").is_none());
            assert!(module.get_function("heap_free").is_none());
            let rt = execute(&ll, level, Some(0), 0);
            assert_eq!((rt.reads, rt.decrements, rt.allocated), (0, 0, 0));
        }
    }
}

#[test]
fn unreachable_measurements_do_not_make_the_entry_call_removable() {
    let ll = qir(
        r"entry:
  ret i64 0
dead:
  call void @__quantum__qis__mz__body(ptr null, ptr null)
  unreachable",
        "",
        false,
        false,
    )
    .replacen(
        "\"entry_point\"",
        "noinline nounwind willreturn memory(none) \"entry_point\"",
        1,
    );
    let bc = qir_ll_to_bc(&ll).unwrap();
    validate_qir(&bc, None).unwrap();
    for level in [2, 0] {
        let output = qir_to_qis(&bc, level, test_target(level), None).unwrap();
        let ctx = Context::create();
        let buffer = MemoryBuffer::create_from_memory_range_copy(&output, "entry_effects");
        let module = Module::parse_bitcode_from_buffer(&buffer, &ctx).unwrap();
        if level == 0 {
            let entry = module.get_function("___user_qir_entry").unwrap();
            for effect in ["memory", "willreturn"] {
                assert!(
                    entry
                        .get_enum_attribute(
                            AttributeLoc::Function,
                            Attribute::get_named_enum_kind_id(effect),
                        )
                        .is_none(),
                    "entry still promises {effect} after lowering"
                );
            }
        }
        let qmain = module.get_function("qmain").unwrap();
        assert!(
            qmain
                .get_basic_blocks()
                .into_iter()
                .flat_map(inkwell::basic_block::BasicBlock::get_instructions)
                .filter_map(
                    |instruction| inkwell::values::CallSiteValue::try_from(instruction).ok()
                )
                .filter_map(inkwell::values::CallSiteValue::get_called_fn_value)
                .any(|callee| callee.get_name().to_bytes() == b"___user_qir_entry"),
            "qmain must invoke the entry to allocate and release its static qubits"
        );
    }
}

#[test]
fn unreachable_measurements_do_not_hide_unsupported_calls() {
    for measurement in [
        "",
        "measure:\n call void @__quantum__qis__mz__body(ptr null, ptr null)\n ret i64 0",
    ] {
        let ll = qir(
            &format!(
                "entry:\n ret i64 0\nexternal:\n call void @external_counter()\n ret i64 0\n{measurement}"
            ),
            "declare void @external_counter()",
            false,
            false,
        );
        let bc = qir_ll_to_bc(&ll).unwrap();
        let error = qir_to_qis(&bc, 0, "native", None)
            .map(|_| ())
            .expect_err("lowering must diagnose the unsupported external");
        assert_eq!(error, "Unsupported function: external_counter");
    }
}

#[test]
fn implicit_native_calls_require_nounwind_before_local_cleanup() {
    for count in [1, super::STACK_RESULT_SLOTS + 1] {
        for base in [
            unread_static_measurements(count, false),
            unread_computed_result(count, false),
        ] {
            for (call, declaration) in [("", ""), (" nounwind", ""), ("", " nounwind")] {
                let mut ll = base.replace(
                    "ret i64 0",
                    &format!("call void @___foreign(){call}\n  ret i64 0"),
                );
                writeln!(ll, "declare void @___foreign(){declaration}").unwrap();
                let bc = qir_ll_to_bc(&ll).unwrap();
                for level in [0, 2] {
                    let result = qir_to_qis(&bc, level, test_target(level), None);
                    if call.is_empty() && declaration.is_empty() {
                        assert_eq!(
                            result.err().as_deref(),
                            Some(
                                "Pass-through function `___foreign` must be nounwind with local static results"
                            )
                        );
                    } else {
                        result.unwrap();
                    }
                }
            }
        }
    }
}

#[test]
fn heap_backed_result_entries_require_nounwind_for_forwarded_calls() {
    let count = super::STACK_RESULT_SLOTS + 1;
    let base = unread_static_measurements(count, false);
    for (in_helper, call_attrs, declaration_attrs) in [
        (false, "", ""),
        (true, "", ""),
        (false, " nounwind", ""),
        (true, "", " nounwind"),
    ] {
        let foreign = format!("call void @foreign(){call_attrs}");
        let entry_call = if in_helper {
            "call void @forward()"
        } else {
            foreign.as_str()
        };
        let mut ll = base.replacen("entry:\n", &format!("entry:\n {entry_call}\n"), 1);
        writeln!(ll, "declare void @foreign(){declaration_attrs}").unwrap();
        if in_helper {
            writeln!(ll, "define void @forward() {{ {foreign}\n ret void }}").unwrap();
        }
        let bc = qir_ll_to_bc(&ll).unwrap();
        let output = crate::qir_to_qis_with_passthrough_calls(&bc, 0, "native", None, &["foreign"]);
        if call_attrs.is_empty() && declaration_attrs.is_empty() {
            let error = output.map(|_| ()).expect_err("forwarded call may unwind");
            assert_eq!(
                error,
                "Pass-through function `foreign` must be nounwind with local static results"
            );
        } else {
            assert!(output.is_ok(), "{:?}", output.err());
        }
    }
}

#[test]
fn stack_backed_results_check_native_calls_in_shared_helpers() {
    for attrs in ["", " nounwind"] {
        let ll = qir(
            r"entry:
  call void @__quantum__qis__mz__body(ptr null, ptr null)
  call void @left()
  call void @right()
  ret i64 0",
            &format!(
                "declare void @foreign(){attrs}
define void @left() {{
  call void @shared()
  ret void
}}
define void @right() {{
  call void @shared()
  ret void
}}
define void @shared() {{
  call void @foreign()
  ret void
}}"
            ),
            false,
            false,
        );
        let bc = qir_ll_to_bc(&ll).unwrap();
        validate_qir(&bc, None).unwrap();
        let result = crate::qir_to_qis_with_passthrough_calls(&bc, 0, "native", None, &["foreign"]);
        if attrs.is_empty() {
            let error = result
                .map(|_| ())
                .expect_err("native call can unwind past stack-backed result cleanup");
            assert_eq!(
                error,
                "Pass-through function `foreign` must be nounwind with local static results"
            );
        } else {
            let output = result.unwrap();
            let context = Context::create();
            let buffer = MemoryBuffer::create_from_memory_range_copy(&output, "shared_helpers");
            let module = Module::parse_bitcode_from_buffer(&buffer, &context).unwrap();
            module.verify().unwrap();
            assert!(
                module
                    .get_function("qir_qis.clear_static_results")
                    .is_some()
            );
            assert!(module.get_function("heap_alloc").is_none());
        }
    }
}

#[test]
fn unreachable_native_calls_can_omit_nounwind_with_local_results() {
    for (entry_exit, helper) in [
        ("ret i64 0\ndead:\n  call void @foreign()\n  ret i64 0", ""),
        (
            "ret i64 0",
            "define void @helper() { call void @foreign()\n  ret void }",
        ),
        (
            "call void @helper()\n  ret i64 0",
            "define void @helper() { ret void\ndead:\n  call void @foreign()\n  ret void }",
        ),
    ] {
        let ll = qir(
            &format!(
                "entry:\n  call void @__quantum__qis__mz__body(ptr null, ptr null)\n  {entry_exit}"
            ),
            &format!("declare void @foreign()\n{helper}"),
            false,
            false,
        );
        let bc = qir_ll_to_bc(&ll).unwrap();
        let output = crate::qir_to_qis_with_passthrough_calls(&bc, 0, "native", None, &["foreign"])
            .expect("an unreachable call cannot unwind through local result cleanup");
        let ctx = Context::create();
        let buffer = MemoryBuffer::create_from_memory_range_copy(&output, "unreachable_calls");
        let module = Module::parse_bitcode_from_buffer(&buffer, &ctx).unwrap();
        assert!(
            module
                .get_function("qir_qis.clear_static_results")
                .is_some()
        );
    }
}

#[test]
fn callbr_is_rejected_before_lowering_pending_static_results() {
    let ll = qir(
        r#"entry:
  call void @__quantum__qis__mz__body(ptr null, ptr null)
  callbr void asm sideeffect "", "!i"() to label %fallthrough [label %indirect]
fallthrough:
  ret i64 0
indirect:
  ret i64 0"#,
        "",
        false,
        false,
    );
    let bc = qir_ll_to_bc(&ll).unwrap();
    let diagnostic = "Unsupported LLVM instruction: callbr";
    let error = validate_qir(&bc, None).expect_err("callbr is outside supported QIR");
    assert!(error.contains(diagnostic), "{error}");
    assert_eq!(
        qir_to_qis(&bc, 0, "native", None)
            .map(|_| ())
            .expect_err("callbr must be rejected before lowering"),
        diagnostic
    );
}

#[test]
fn invokes_are_rejected_before_lowering_pending_static_results() {
    let count = super::STACK_RESULT_SLOTS + 1;
    let base = unread_static_measurements(count, false).replace(
        "define i64 @entry() #0",
        "define i64 @entry() #0 personality ptr @personality",
    );
    let error = "Unsupported LLVM instruction: invoke";
    for invocation in [
        "invoke void @foreign()",
        "invoke void @foreign(i64 1)",
        "%target = load ptr, ptr @foreign_ptr\n invoke void %target()",
    ] {
        let ll = base.replacen(
            "ret i64 0",
            &format!(
                "{invocation} to label %done unwind label %exception
done:
  ret i64 0
exception:
  %error = landingpad {{ ptr, i32 }} cleanup
  resume {{ ptr, i32 }} %error"
            ),
            1,
        ) + "\n@foreign_ptr = internal global ptr @foreign\ndeclare void @foreign()\ndeclare i32 @personality(...)\n";
        let bc = qir_ll_to_bc(&ll).unwrap();
        for level in [0, 2] {
            let actual = qir_to_qis(&bc, level, test_target(level), None)
                .map(|_| ())
                .expect_err("invoke can bypass return cleanup");
            assert_eq!(actual, error);
        }
        let actual = validate_qir(&bc, None).expect_err("invoke is outside supported QIR");
        assert!(actual.contains(error), "{actual}");
    }
}

#[test]
fn branching_static_result_entries_preserve_wasm_and_cudaq_calls() {
    for attrs in [r#""wasm""#, r#""cudaq-fnid"="1""#, r#"nounwind "wasm""#] {
        let ll = qir(
            r"entry:
  call void @__quantum__qis__mz__body(ptr null, ptr null)
  br label %read
read:
  %cond = call i1 @__quantum__rt__read_result(ptr null)
  br i1 %cond, label %then, label %done
then:
  %answer = call i64 @add(i64 2, i64 3)
  ret i64 %answer
done:
  ret i64 0",
            &format!("declare i64 @add(i64, i64) {attrs}"),
            false,
            false,
        );
        assert!(entry_uses_result_slots(&ll));
        let bc = qir_ll_to_bc(&ll).unwrap();
        validate_qir(&bc, None).unwrap();
        for level in [0, 2] {
            for passthrough in [&[][..], &["add"][..]] {
                let output = crate::qir_to_qis_with_passthrough_calls(
                    &bc,
                    level,
                    test_target(level),
                    None,
                    passthrough,
                )
                .unwrap();
                let ctx = Context::create();
                let buffer = MemoryBuffer::create_from_memory_range_copy(&output, "tagged_call");
                let module = Module::parse_bitcode_from_buffer(&buffer, &ctx).unwrap();
                module.verify().unwrap();
                let add = module.get_function("add").unwrap();
                assert!(
                    super::snapshot_calls(&module)
                        .into_iter()
                        .filter_map(|(_, instruction)| inkwell::values::CallSiteValue::try_from(
                            instruction
                        )
                        .ok())
                        .any(|call| call.get_called_fn_value() == Some(add))
                );
            }
        }
    }
}

fn entry_uses_result_slots(ll: &str) -> bool {
    let bc = qir_ll_to_bc(ll).unwrap();
    let output = qir_to_qis(&bc, 0, "native", None).unwrap();
    let ctx = Context::create();
    let buffer = MemoryBuffer::create_from_memory_range_copy(&output, "entry_result_slots");
    let module = Module::parse_bitcode_from_buffer(&buffer, &ctx).unwrap();
    assert!(module.get_global(super::STATIC_RESULTS).is_none());
    module
        .get_function("___user_qir_entry")
        .unwrap()
        .get_basic_blocks()
        .into_iter()
        .flat_map(inkwell::basic_block::BasicBlock::get_instructions)
        .filter_map(|i| inkwell::values::CallSiteValue::try_from(i).ok())
        .filter_map(inkwell::values::CallSiteValue::get_called_fn_value)
        .any(|callee| callee.get_name().to_bytes() == b"qir_qis.result_set_pending")
}

#[test]
fn straight_line_static_results_keep_the_ssa_fast_path() {
    let ll = qir(
        r"entry:
  br label %measure
measure:
  call void @__quantum__qis__mz__body(ptr inttoptr (i64 1 to ptr), ptr null)
  br label %output
output:
  %value = call i1 @__quantum__rt__read_result(ptr null)
  %cached = call i1 @__quantum__rt__read_result(ptr null)
  call void @__quantum__rt__result_record_output(ptr null, ptr @tag)
  ret i64 0",
        "",
        false,
        false,
    );
    for level in [0, 2] {
        let rt = execute(&ll, level, None, 0);
        assert_eq!(rt.outputs, vec![("USER:RESULT:out".into(), vec![true])]);
        assert_eq!((rt.reads, rt.decrements, rt.allocated), (1, 1, 0));
    }
    for (ll, uses_slots) in [(ll, false), (unread_static_measurements(1, false), true)] {
        assert_eq!(
            entry_uses_result_slots(&ll),
            uses_slots,
            "unexpected slot use at -O0"
        );
    }
}

#[test]
fn entry_without_static_results_preserves_musttail() {
    let ll = qir(
        r"entry:
  %value = musttail call i64 @helper()
  ret i64 %value",
        r"define i64 @helper() {
entry:
  ret i64 0
}",
        false,
        false,
    )
    .replace(
        "\"required_num_qubits\"=\"2\"",
        "\"required_num_qubits\"=\"0\"",
    )
    .replace(
        "\"required_num_results\"=\"2\"",
        "\"required_num_results\"=\"0\"",
    );
    for dynamic_qubits in [false, true] {
        let ll = ll.replace(
            "\"dynamic_qubit_management\", i1 false",
            &format!("\"dynamic_qubit_management\", i1 {dynamic_qubits}"),
        );
        for level in [0, 2] {
            // Direct translation accepts zero-qubit entries; validate_qir
            // requires dynamic qubit management for them.
            let rt = execute_inner(&ll, level, None, 0, dynamic_qubits, false, |_| {});
            assert_eq!((rt.reads, rt.decrements, rt.allocated), (0, 0, 0));
        }
    }
}

#[test]
fn result_free_entry_musttail_preserves_main_acceptance() {
    let ll = qir(
        "entry:\n %value = musttail call i64 @helper()\n ret i64 %value",
        "define i64 @helper() {\n ret i64 0\n}",
        false,
        false,
    )
    .replace(
        "\"required_num_results\"=\"2\"",
        "\"required_num_results\"=\"1\"",
    );
    let ll = ll.replace(
        "\"dynamic_qubit_management\", i1 false",
        "\"dynamic_qubit_management\", i1 true",
    );
    for level in [0, 2] {
        let rt = execute(&ll, level, None, 0);
        assert_eq!((rt.reads, rt.decrements, rt.allocated), (0, 0, 0));
    }
}

#[test]
fn storage_cleanup_precedes_a_result_free_musttail_call() {
    let ll = qir(
        r"entry:
  %q = call ptr @__quantum__rt__qubit_allocate(ptr null)
  call void @__quantum__qis__mz__body(ptr %q, ptr null)
  call void @__quantum__rt__qubit_release(ptr %q)
  %value = musttail call i64 @helper()
  ret i64 %value",
        r"declare ptr @__quantum__rt__qubit_allocate(ptr)
declare void @__quantum__rt__qubit_release(ptr)
define i64 @helper() {
entry:
  ret i64 0
}",
        false,
        false,
    )
    .replace(
        "\"dynamic_qubit_management\", i1 false",
        "\"dynamic_qubit_management\", i1 true",
    );
    for level in [0, 2] {
        let rt = execute(&ll, level, None, 0);
        assert_eq!((rt.reads, rt.decrements, rt.allocated), (0, 1, 0));
    }
}

#[test]
fn native_calls_after_entry_musttail_cleanup_can_omit_nounwind() {
    let ll = unread_static_measurements(1, true).replace(
        "define i64 @helper() { ret i64 0 }",
        r"declare void @foreign()
define i64 @helper() {
  call void @foreign()
  ret i64 0
}
define i64 @relay() {
  %nested = musttail call i64 @helper()
  ret i64 %nested
}",
    );
    for earlier_call in ["", "  %unused = call i64 @relay()\n"] {
        let ll = ll.replace(
            "  %value = musttail",
            &format!("{earlier_call}  %value = musttail"),
        );
        let bc = qir_ll_to_bc(&ll).unwrap();
        validate_qir(&bc, None).unwrap();
        for level in [0, 2] {
            let result = crate::qir_to_qis_with_passthrough_calls(
                &bc,
                level,
                test_target(level),
                None,
                &["foreign"],
            );
            if !earlier_call.is_empty() {
                assert_eq!(
                    result.unwrap_err(),
                    "Pass-through function `foreign` must be nounwind with local static results"
                );
                continue;
            }
            let output = result.expect("the entry releases its results before the tail call");
            if level == 0 {
                let ctx = Context::create();
                let buffer = MemoryBuffer::create_from_memory_range_copy(&output, "tail_cleanup");
                let module = Module::parse_bitcode_from_buffer(&buffer, &ctx).unwrap();
                let entry = module.get_function("___user_qir_entry").unwrap();
                let mut calls: Vec<_> = entry
                    .get_first_basic_block()
                    .unwrap()
                    .get_instructions()
                    .filter_map(|instr| inkwell::values::CallSiteValue::try_from(instr).ok())
                    .filter_map(inkwell::values::CallSiteValue::get_called_fn_value)
                    .collect();
                assert_eq!(calls.pop().unwrap().get_name().to_bytes(), b"helper");
                assert_eq!(
                    calls.pop().unwrap().get_name().to_bytes(),
                    b"qir_qis.clear_static_results"
                );
            }
        }
    }
}

#[test]
fn entry_musttail_allows_callbacks_without_result_helpers() {
    let ll = unread_static_measurements(1, true)
        .replace(
            "define i64 @helper() { ret i64 0 }",
            "declare i64 @helper()",
        )
        .replace("\"arrays\", i1 false", "\"arrays\", i1 true")
        .replace(
            "  %value = musttail",
            r"  %a = alloca [1 x ptr]
  store ptr null, ptr %a
  call void @__quantum__rt__result_array_record_output(i64 1, ptr %a, ptr @tag)
  %value = musttail",
        );
    let bc = qir_ll_to_bc(&ll).unwrap();
    for level in [0, 2] {
        crate::qir_to_qis_with_passthrough_calls(&bc, level, test_target(level), None, &["helper"])
            .unwrap();
    }
}

#[test]
fn entry_musttail_cannot_expose_cleared_results_to_a_native_callback() {
    let base = unread_static_measurements(1, true)
        .replace(
            "  %value = musttail",
            "  call void @register(ptr @read)\n  %value = musttail",
        )
        .replace(
            "define i64 @helper() { ret i64 0 }",
            r"declare void @register(ptr)
declare i64 @foreign() nounwind
define i64 @helper() {
  %v = call i64 @foreign()
  ret i64 %v
}
define i1 @read() {
  %v = call i1 @__quantum__rt__read_result(ptr null)
  ret i1 %v
}",
        );
    for target in ["helper", "foreign"] {
        let ll = base.replace(
            "musttail call i64 @helper()",
            &format!("musttail call i64 @{target}()"),
        );
        for (ir, accepted) in [
            (ll.clone(), false),
            (ll.replace("nounwind", "nounwind nocallback"), true),
            (
                ll.replace("call i64 @foreign()", "call i64 @foreign() nocallback"),
                true,
            ),
        ] {
            let bc = qir_ll_to_bc(&ir).unwrap();
            for level in [0, 2] {
                let result = crate::qir_to_qis_with_passthrough_calls(
                    &bc,
                    level,
                    test_target(level),
                    None,
                    &["register", "foreign"],
                );
                if accepted {
                    result.unwrap();
                } else {
                    assert_eq!(
                        result.err().as_deref(),
                        Some(
                            "Pass-through function `foreign` must be nocallback after shared static result cleanup"
                        )
                    );
                }
            }
        }
    }
}

#[test]
fn entry_musttail_with_result_using_helpers_fails_explicitly() {
    let ll = qir(
        "entry:\n %value = musttail call i64 @helper()\n ret i64 %value",
        r"define i64 @helper() {
entry:
  %value = call i1 @__quantum__rt__read_result(ptr null)
  %code = zext i1 %value to i64
  ret i64 %code
}",
        false,
        false,
    )
    .replace(
        "\"dynamic_qubit_management\", i1 false",
        "\"dynamic_qubit_management\", i1 true",
    );
    let bc = qir_ll_to_bc(&ll).unwrap();
    validate_qir(&bc, None).unwrap();
    for level in [0, 2] {
        assert_eq!(
            qir_to_qis(&bc, level, "native", None).unwrap_err(),
            "Entry-point musttail calls are unsupported when the callee can use static results"
        );
    }
}

#[test]
fn entry_musttail_checks_result_use_from_its_callee() {
    let ll = unread_static_measurements(2, true)
        .replace(
            "  call void @__quantum__rt__qubit_release(ptr %q)",
            "  %before_exit = call i64 @read()\n  call void @__quantum__rt__qubit_release(ptr %q)",
        )
        .replace(
            "define i64 @helper() { ret i64 0 }",
            r"define i64 @helper() {
entry:
  ret i64 7
dead:
  %unreachable = call i64 @read()
  ret i64 %unreachable
}
define i64 @read() {
  %result = call i1 @__quantum__rt__read_result(ptr null)
  %code = zext i1 %result to i64
  ret i64 %code
}",
        );
    let reads_after_cleanup = ll.replace("  ret i64 7", "  br label %dead");
    let bc = qir_ll_to_bc(&reads_after_cleanup).unwrap();
    validate_qir(&bc, None).unwrap();
    for level in [0, 2] {
        let rt = execute(&ll, level, None, 7);
        assert_eq!((rt.reads, rt.decrements, rt.allocated), (1, 2, 0));
        assert_eq!(
            qir_to_qis(&bc, level, test_target(level), None).unwrap_err(),
            "Entry-point musttail calls are unsupported when the callee can use static results"
        );
    }
}

#[test]
fn entry_musttail_rejects_result_array_output_in_helpers() {
    let ll = qir(
        r"entry:
  %q = call ptr @__quantum__rt__qubit_allocate(ptr null)
  call void @__quantum__qis__mz__body(ptr %q, ptr null)
  call void @__quantum__rt__qubit_release(ptr %q)
  %value = musttail call i64 @helper()
  ret i64 %value",
        r"declare ptr @__quantum__rt__qubit_allocate(ptr)
declare void @__quantum__rt__qubit_release(ptr)
define i64 @helper() {
entry:
  %results = alloca [1 x ptr]
  store ptr null, ptr %results
  call void @__quantum__rt__result_array_record_output(i64 1, ptr %results, ptr @tag)
  ret i64 0
}",
        false,
        true,
    )
    .replace(
        "\"dynamic_qubit_management\", i1 false",
        "\"dynamic_qubit_management\", i1 true",
    );
    assert_rejected(
        &ll,
        "Output recording and initialization are only supported in the entry point: __quantum__rt__result_array_record_output",
    );
}

#[test]
fn musttail_helpers_preserve_static_result_lifetimes() {
    let ll = qir(
        r"entry:
  call void @__quantum__qis__mz__body(ptr inttoptr (i64 1 to ptr), ptr null)
  %value = call i64 @helper()
  ret i64 %value",
        r"define i64 @helper() {
entry:
  %value = musttail call i64 @read()
  ret i64 %value
}
define i64 @read() {
entry:
  %value = call i1 @__quantum__rt__read_result(ptr null)
  %code = zext i1 %value to i64
  ret i64 %code
}",
        false,
        false,
    );
    for level in [0, 2] {
        let rt = execute(&ll, level, None, 1);
        assert_eq!((rt.reads, rt.decrements, rt.allocated), (1, 1, 0));
    }
}

#[test]
fn unmeasured_entry_results_keep_the_translation_error() {
    for operation in [
        "%value = call i1 @__quantum__rt__read_result(ptr null)",
        "call void @__quantum__rt__result_record_output(ptr null, ptr @tag)",
    ] {
        for exit in [
            "ret i64 0",
            "br i1 true, label %yes, label %no\nyes:\n ret i64 0\nno:\n ret i64 0",
            "call void @__quantum__qis__mz__body(ptr null, ptr null)\n ret i64 0",
            "call void @__quantum__qis__mz__body(ptr null, ptr null)\n unreachable",
            "call void @__quantum__qis__mz__body(ptr null, ptr null)\n br i1 true, label %yes, label %no\nyes:\n ret i64 0\nno:\n ret i64 0",
            "br label %measure\nexit:\n ret i64 0\nmeasure:\n call void @__quantum__qis__mz__body(ptr null, ptr null)\n br label %exit",
        ] {
            let ll = qir(&format!("entry:\n {operation}\n {exit}"), "", false, false);
            let bc = qir_ll_to_bc(&ll).unwrap();
            validate_qir(&bc, None).unwrap();
            for level in [0, 2] {
                let error = qir_to_qis(&bc, level, "native", None)
                    .map(|_| ())
                    .expect_err("an unmeasured entry result must fail translation");
                assert_eq!(error, "Expected measurement handle");
            }
        }
    }
}

#[test]
fn unmeasured_result_is_rejected_only_if_the_use_is_reachable() {
    for operation in [
        "%value = call i1 @__quantum__rt__read_result(ptr null)",
        "call void @__quantum__rt__result_record_output(ptr null, ptr @tag)",
    ] {
        for (terminator, reachable) in [("ret i64 0", false), ("br label %use", true)] {
            let ll = qir(
                &format!("entry:\n {terminator}\nuse:\n {operation}\n ret i64 0"),
                "",
                false,
                false,
            );
            let bc = qir_ll_to_bc(&ll).unwrap();
            validate_qir(&bc, None).unwrap();
            for level in [0, 2] {
                if reachable {
                    let error = qir_to_qis(&bc, level, "native", None)
                        .map(|_| ())
                        .expect_err("the reachable use has no measurement");
                    assert_eq!(error, "Expected measurement handle");
                } else {
                    let rt = execute(&ll, level, None, 0);
                    assert_eq!((rt.reads, rt.decrements), (0, 0));
                    assert_eq!(rt.outputs.len(), 0, "{:?}", rt.outputs);
                }
            }
        }
    }
}

#[test]
fn multi_measurement_results_share_a_long_control_flow_prefix() {
    let count = 128;
    let mut body = String::from("entry:\n br label %prefix0\n");
    for block in 0..count {
        writeln!(body, "prefix{block}:").unwrap();
        if block + 1 == count {
            body.push_str(
                " %choose = icmp eq i64 0, 0\n br i1 %choose, label %left, label %right\n",
            );
        } else {
            writeln!(body, " br label %prefix{}", block + 1).unwrap();
        }
    }
    for (side, qubit) in [("left", "inttoptr (i64 1 to ptr)"), ("right", "null")] {
        writeln!(body, "{side}:").unwrap();
        for id in 0..count {
            writeln!(
                body,
                " call void @__quantum__qis__mz__body(ptr {qubit}, ptr inttoptr (i64 {id} to ptr))"
            )
            .unwrap();
        }
        body.push_str(" br label %join\n");
    }
    body.push_str("join:\n");
    for id in 0..count {
        writeln!(
            body,
            " %r{id} = call i1 @__quantum__rt__read_result(ptr inttoptr (i64 {id} to ptr))"
        )
        .unwrap();
    }
    body.push_str(
        " call void @__quantum__rt__result_record_output(ptr null, ptr @tag)\n ret i64 0",
    );
    let ll = qir(&body, "", false, false).replace(
        "\"required_num_results\"=\"2\"",
        &format!("\"required_num_results\"=\"{count}\""),
    );
    let early_read = ll.replacen(
        " br label %prefix0",
        " %early = call i1 @__quantum__rt__read_result(ptr null)\n br label %prefix0",
        1,
    );
    let bc = qir_ll_to_bc(&early_read).unwrap();
    for level in [0, 2] {
        let error = qir_to_qis(&bc, level, "native", None)
            .map(|_| ())
            .expect_err("one result in the group is used before either measurement");
        assert_eq!(error, "Expected measurement handle");
        let rt = execute(&ll, level, None, 0);
        assert_eq!((rt.reads, rt.decrements), (count, count));
        assert_eq!(rt.outputs, vec![("USER:RESULT:out".into(), vec![true])]);
    }
}

#[test]
fn result_cfg_successors_handle_exception_tokens() {
    let ll = r"
declare i32 @__CxxFrameHandler3(...)
declare void @may_throw()
define void @test() personality ptr @__CxxFrameHandler3 {
entry:
  invoke void @may_throw() to label %done unwind label %dispatch
dispatch:
  %switch = catchswitch within none [label %handler] unwind to caller
handler:
  %pad = catchpad within %switch []
  catchret from %pad to label %done
done:
  ret void
}";
    let ctx = Context::create();
    let bc = qir_ll_to_bc(ll).unwrap();
    let buffer = MemoryBuffer::create_from_memory_range_copy(&bc, "exception_tokens");
    let module = Module::parse_bitcode_from_buffer(&buffer, &ctx).unwrap();
    module.verify().unwrap();
    let blocks = module.get_function("test").unwrap().get_basic_blocks();
    let handler = blocks
        .iter()
        .find(|block| block.get_name().to_bytes() == b"handler")
        .unwrap();
    let successors: Vec<_> = super::result_cfg_successors(*handler).collect();
    assert_eq!(successors.len(), 1);
    assert_eq!(successors.first().unwrap().get_name().to_bytes(), b"done");
}

#[rstest::rstest]
#[case(false)]
#[case(true)]
fn consecutive_diamonds_validate_results_at_the_join_or_exit(#[case] read_at_exit: bool) {
    let count = 129;
    // Keep both arms visible to measurement validation even when reads are deferred.
    let mut body = String::from("entry:\n %choose = icmp eq i64 0, 0\n br label %diamond0\n");
    let mut exit_reads = String::new();
    for id in 0..count {
        let br = if id == 0 || read_at_exit {
            "%choose".into()
        } else {
            format!("%r{}", id - 1)
        };
        writeln!(
            body,
            "diamond{id}:\n br i1 {br}, label %left{id}, label %right{id}"
        )
        .unwrap();
        for (side, qubit) in [("left", "inttoptr (i64 1 to ptr)"), ("right", "null")] {
            writeln!(
                body,
                "{side}{id}:\n call void @__quantum__qis__mz__body(ptr {qubit}, ptr inttoptr (i64 {id} to ptr))\n br label %join{id}"
            )
            .unwrap();
        }
        writeln!(body, "join{id}:").unwrap();
        let reads = if read_at_exit {
            &mut exit_reads
        } else {
            &mut body
        };
        writeln!(
            reads,
            " %r{id} = call i1 @__quantum__rt__read_result(ptr inttoptr (i64 {id} to ptr))"
        )
        .unwrap();
        writeln!(body, " br label %diamond{}", id + 1).unwrap();
    }
    writeln!(body, "diamond{count}:").unwrap();
    if read_at_exit {
        writeln!(
            body,
            " br i1 %choose, label %read_all, label %read_first\nread_all:\n{exit_reads} ret i64 0\nread_first:\n %first = call i1 @__quantum__rt__read_result(ptr null)\n ret i64 0"
        )
        .unwrap();
    } else {
        body.push_str(" ret i64 0");
    }
    let ll = qir(&body, "", false, false).replace(
        "\"required_num_results\"=\"2\"",
        &format!("\"required_num_results\"=\"{count}\""),
    );
    for level in [0, 2] {
        let rt = execute(&ll, level, None, 0);
        assert_eq!((rt.reads, rt.decrements), (count, count));
    }
    if read_at_exit {
        // Keep both measurement sites and add one CFG path that bypasses them.
        let bypassed = ll.replacen(
            "left0:\n",
            "left0:\n %skip = icmp eq i64 0, 0\n br i1 %skip, label %join0, label %measure0\nmeasure0:\n",
            1,
        );
        let bc = qir_ll_to_bc(&bypassed).unwrap();
        validate_qir(&bc, None).unwrap();
        assert_eq!(
            qir_to_qis(&bc, 0, "native", None).unwrap_err(),
            "Expected measurement handle"
        );
    }
}

fn assert_measurement_proof_fails(ll: &str) {
    let bc = qir_ll_to_bc(ll).unwrap();
    validate_qir(&bc, None).unwrap();
    for level in [0, 2] {
        assert_eq!(
            qir_to_qis(&bc, level, test_target(level), None).unwrap_err(),
            "Expected measurement handle"
        );
    }
}

#[test]
fn constant_branch_or_switch_must_take_the_measurement_edge() {
    for (terminator, safe) in [
        ("br i1 true, label %measure, label %join", true),
        ("br i1 false, label %join, label %measure", true),
        ("br i1 false, label %measure, label %join", false),
        ("br i1 true, label %join, label %measure", false),
        ("br i1 undef, label %measure, label %join", false),
        (
            "switch i8 -1, label %join [i8 2, label %join i8 255, label %measure]",
            true,
        ),
        ("switch i64 0, label %measure [i64 1, label %join]", true),
        ("switch i64 1, label %measure [i64 1, label %join]", false),
        ("switch i64 0, label %join [i64 1, label %measure]", false),
        ("switch i8 undef, label %measure [i8 1, label %join]", false),
        (
            "switch i8 poison, label %measure [i8 1, label %join]",
            false,
        ),
        (
            "%id = add i8 0, 1\n  switch i8 %id, label %measure [i8 1, label %join]",
            false,
        ),
        // The selector and the first case have the same low 64 bits.
        (
            "switch i128 18446744073709551616, label %join [i128 0, label %join i128 18446744073709551616, label %measure]",
            true,
        ),
    ] {
        let ll = qir(
            &format!(
                "entry:
  {terminator}
measure:
  call void @__quantum__qis__mz__body(ptr inttoptr (i64 1 to ptr), ptr null)
  br label %join
join:
  %v = call i1 @__quantum__rt__read_result(ptr null)
  %code = zext i1 %v to i64
  ret i64 %code"
            ),
            "",
            false,
            false,
        );
        if safe {
            for level in [0, 2] {
                let rt = execute(&ll, level, None, 1);
                assert_eq!((rt.reads, rt.decrements), (1, 1));
            }
        } else {
            assert_measurement_proof_fails(&ll);
        }
    }
}

fn guard_measurement(name: &str, qubit: u64) -> String {
    format!(
        "  call void @__quantum__qis__mz__body(ptr inttoptr (i64 {qubit} to ptr), ptr null)
  %{name} = call i1 @__quantum__rt__read_result(ptr null)"
    )
}

#[test]
fn correlated_inequality_guards_measurement_and_read() {
    for (a, b) in [(1, 0), (0, 1), (0, 0), (1, 1)] {
        let body = format!(
            "entry:
{}
{}
{}
  br i1 %a, label %yes, label %no
yes:
  br i1 %b, label %join, label %measure
no:
  br i1 %b, label %measure, label %join
measure:
  call void @__quantum__qis__mz__body(ptr inttoptr (i64 1 to ptr), ptr inttoptr (i64 1 to ptr))
  br label %join
join:
  br i1 %a, label %left, label %right
left:
  br i1 %b, label %exit, label %inner
right:
  br i1 %b, label %inner, label %exit
inner:
  br i1 %c, label %read, label %exit
read:
  %value = call i1 @__quantum__rt__read_result(ptr inttoptr (i64 1 to ptr))
  %code = zext i1 %value to i64
  ret i64 %code
exit:
  ret i64 0",
            guard_measurement("a", a),
            guard_measurement("b", b),
            guard_measurement("c", 1)
        );
        let ll = qir(&body, "", false, false);
        let bypass = ll.replace("label %exit, label %inner", "label %inner, label %exit");
        let bc = qir_ll_to_bc(&bypass).unwrap();
        for level in [0, 2] {
            let rt = execute(&ll, level, None, u64::from(a != b));
            let count = 3 + usize::from(a != b);
            assert_eq!((rt.reads, rt.decrements), (count, count));
            assert_eq!(
                qir_to_qis(&bc, level, test_target(level), None).unwrap_err(),
                "Expected measurement handle"
            );
        }
    }
}

#[rstest::rstest]
#[case(false)]
#[case(true)]
fn correlated_reads_share_measurement_sites(#[case] inner_defined_at_join: bool) {
    // With c defined before the diamonds, two IDs share a nearest guard.
    // With c and d defined at the join, both guards expire at the same block.
    let inner = if inner_defined_at_join {
        format!(
            "{}\n{}",
            guard_measurement("c", 1),
            guard_measurement("d", 1)
        )
    } else {
        guard_measurement("c", 1)
    };
    let measure = "  call void @__quantum__qis__mz__body(ptr inttoptr (i64 1 to ptr), ptr inttoptr (i64 1 to ptr))
  call void @__quantum__qis__mz__body(ptr null, ptr inttoptr (i64 2 to ptr))";
    for (g, h, code) in [(1, 0, 1), (0, 1, 0), (0, 0, 0)] {
        let body = format!(
            "entry:
{}
{}
{}
  br i1 %g, label %mg, label %test_h
test_h:
  br i1 %h, label %mh, label %join
mg:
{measure}
  br label %join
mh:
{measure}
  br label %join
join:
{}
  br i1 %g, label %cg, label %check_h
check_h:
  br i1 %h, label %ch, label %exit
cg:
  br i1 %c, label %read_g, label %exit
ch:
  br i1 %{}, label %read_h, label %exit
read_g:
  %x = call i1 @__quantum__rt__read_result(ptr inttoptr (i64 1 to ptr))
  %left = zext i1 %x to i64
  ret i64 %left
read_h:
  %y = call i1 @__quantum__rt__read_result(ptr inttoptr (i64 2 to ptr))
  %right = zext i1 %y to i64
  ret i64 %right
exit:
  ret i64 0",
            guard_measurement("g", g),
            guard_measurement("h", h),
            if inner_defined_at_join { "" } else { &inner },
            if inner_defined_at_join { &inner } else { "" },
            if inner_defined_at_join { "d" } else { "c" }
        );
        let ll = qir(&body, "", false, false).replace(
            "\"required_num_results\"=\"2\"",
            "\"required_num_results\"=\"3\"",
        );
        let invalid = ll.replace("label %ch, label %exit", "label %exit, label %ch");
        let bc = qir_ll_to_bc(&invalid).unwrap();
        for level in [0, 2] {
            let rt = execute(&ll, level, None, code);
            let guards = 3 + usize::from(inner_defined_at_join);
            let measured = usize::from(g != 0 || h != 0);
            assert_eq!(
                (rt.reads, rt.decrements),
                (guards + measured, guards + 2 * measured)
            );
            assert_eq!(
                qir_to_qis(&bc, level, test_target(level), None).unwrap_err(),
                "Expected measurement handle"
            );
        }
    }
}

fn independent_diamonds(count: usize, repeat_branch: bool) -> (String, String) {
    let mut conditions = String::new();
    let mut blocks = String::new();
    for i in 0..count {
        writeln!(conditions, "  %d{i} = icmp eq i64 {i}, 0").unwrap();
        let left = if repeat_branch {
            format!("br i1 %d{i}, label %next{i}, label %exit")
        } else {
            format!("%other{i} = xor i1 %d{i}, true\n  br label %next{i}")
        };
        writeln!(
            blocks,
            "  br i1 %d{i}, label %left{i}, label %right{i}
left{i}: {left}
right{i}: br label %next{i}
next{i}:"
        )
        .unwrap();
    }
    (conditions, blocks)
}

// Both IDs are measured when a != b. The reads repeat that test after
// traversing independent diamonds, then branch on different conditions.
fn guarded_result_pair(reads: &[u8], diamonds: (String, String)) -> String {
    let (conditions, blocks) = diamonds;
    let mut body = String::from("entry:\n");
    for (name, qubit) in [("a", 1), ("b", 0), ("c", 1), ("d", 1)] {
        writeln!(body, "{}", guard_measurement(name, qubit)).unwrap();
    }
    body.push_str(&conditions);
    body.push_str(
        "  br i1 %a, label %yes, label %no
yes:
  br i1 %b, label %join, label %measure
no:
  br i1 %b, label %measure, label %join
measure:
  call void @__quantum__qis__mz__body(ptr null, ptr inttoptr (i64 1 to ptr))
  call void @__quantum__qis__mz__body(ptr null, ptr inttoptr (i64 2 to ptr))
  br label %join
join:\n",
    );
    body.push_str(&blocks);
    let read = |id| {
        if reads.contains(&id) {
            format!(
                "  %r{id} = call i1 @__quantum__rt__read_result(ptr inttoptr (i64 {id} to ptr))"
            )
        } else {
            String::new()
        }
    };
    write!(
        body,
        "  br i1 %a, label %left, label %right
left:
  br i1 %b, label %exit, label %inner
right:
  br i1 %b, label %inner, label %exit
inner:
  br i1 %c, label %read1, label %second
read1:
{}
  br label %second
second:
  br i1 %d, label %read2, label %exit
read2:
{}
  br label %exit
exit:
  ret i64 0",
        read(1),
        read(2)
    )
    .unwrap();
    qir(&body, "", false, false).replace(
        "\"required_num_results\"=\"2\"",
        "\"required_num_results\"=\"3\"",
    )
}

fn with_unmeasured_read(ll: &str) -> String {
    // Queue the bypass first so the backwards walk visits it last, after
    // the expensive alternatives. Exhaustion must never hide this path.
    ll.replace(
        "  br i1 %a, label %yes",
        "  br i1 %d, label %read1, label %start\nstart:\n  br i1 %a, label %yes",
    )
}

#[test]
fn refinement_budget_is_independent_for_reads_with_shared_measurements() {
    for reads in [&[1][..], &[2], &[1, 2]] {
        let ll = guarded_result_pair(reads, independent_diamonds(8, true));
        for level in [0, 2] {
            let rt = execute(&ll, level, None, 0);
            assert_eq!((rt.reads, rt.decrements), (4 + reads.len(), 6));
        }
    }
    // Splitting the group must still fail if an individual proof runs out of budget.
    let ll = guarded_result_pair(&[1, 2], independent_diamonds(9, true));
    assert_measurement_proof_fails(&with_unmeasured_read(&ll));
}

#[test]
fn refinement_respects_a_literal_switch_before_the_measurements() {
    let ll = guarded_result_pair(&[1, 2], independent_diamonds(8, true)).replace(
        "  br i1 %a, label %yes",
        "  switch i8 0, label %read2 [i8 0, label %start]\nstart:\n  br i1 %a, label %yes",
    );
    assert_measurement_proof_fails(&ll.replace("switch i8 0", "switch i8 1"));
    for level in [0, 2] {
        let rt = execute(&ll, level, None, 0);
        assert_eq!((rt.reads, rt.decrements), (6, 6));
    }
}

#[test]
fn refinement_budget_rejects_an_incomplete_proof() {
    let chain = |prefix: &str, count: usize| {
        let mut blocks = String::new();
        for i in 0..count {
            writeln!(blocks, "  br label %{prefix}{i}\n{prefix}{i}:").unwrap();
        }
        blocks
    };
    // The first read costs 35,837 units. After five diamonds backwards,
    // 64 alternatives carry seven outer guards each. Each added edge there
    // costs 64 * 8, bringing the total to 65,533. Edges at the read cost one.
    let ll = guarded_result_pair(&[1], independent_diamonds(8, true))
        .replace("next2:\n", &format!("next2:\n{}", chain("middle", 58)));
    for extra in [2, 3, 4] {
        let padded = ll.replace("read1:\n", &format!("read1:\n{}", chain("tail", extra)));
        assert_measurement_proof_fails(&with_unmeasured_read(&padded));
        if extra <= 3 {
            for level in [0, 2] {
                let rt = execute(&padded, level, None, 0);
                assert_eq!((rt.reads, rt.decrements), (5, 6));
            }
        } else {
            assert_measurement_proof_fails(&padded);
        }
    }
}

#[test]
fn refinement_ignores_non_branch_uses_of_conditions() {
    let ll = guarded_result_pair(&[1, 2], independent_diamonds(20, false));
    for level in [0, 2] {
        let rt = execute(&ll, level, None, 0);
        assert_eq!((rt.reads, rt.decrements), (6, 6));
    }
}

#[test]
fn independent_diamonds_do_not_exhaust_a_proven_guard() {
    // Each extra condition guards two branches. Enumerating all combinations
    // would exhaust the retry budget even though g alone proves the read safe.
    let (conditions, blocks) = independent_diamonds(16, true);
    let mut body = format!("entry:\n{}\n{conditions}", guard_measurement("g", 1));
    body.push_str(
        "  br i1 %g, label %measure, label %join
measure:
  call void @__quantum__qis__mz__body(ptr null, ptr inttoptr (i64 1 to ptr))
  br label %join
join:\n",
    );
    body.push_str(&blocks);
    body.push_str(
        "  br i1 %g, label %read, label %exit
read:
  %v = call i1 @__quantum__rt__read_result(ptr inttoptr (i64 1 to ptr))
  br label %exit
exit:
  ret i64 0",
    );
    let ll = qir(&body, "", false, false);
    for level in [0, 2] {
        let rt = execute(&ll, level, None, 0);
        assert_eq!((rt.reads, rt.decrements), (2, 2));
    }
}

#[test]
fn nested_read_keeps_the_outer_measurement_guard() {
    for (outer, inner, code, reads, releases) in [(0, 1, 0, 2, 2), (1, 0, 0, 2, 3), (1, 1, 1, 3, 3)]
    {
        let ll = qir(
            &format!(
                "entry:
  call void @__quantum__qis__mz__body(ptr inttoptr (i64 {outer} to ptr), ptr null)
  %g = call i1 @__quantum__rt__read_result(ptr null)
  call void @__quantum__qis__mz__body(ptr inttoptr (i64 {inner} to ptr), ptr null)
  %h = call i1 @__quantum__rt__read_result(ptr null)
  br i1 %g, label %measure, label %join
measure:
  call void @__quantum__qis__mz__body(ptr inttoptr (i64 1 to ptr), ptr inttoptr (i64 1 to ptr))
  br label %join
join:
  br i1 %g, label %inner, label %exit
inner:
  br i1 %h, label %read, label %exit
read:
  %v = call i1 @__quantum__rt__read_result(ptr inttoptr (i64 1 to ptr))
  br label %exit
exit:
  %result = phi i1 [false, %join], [false, %inner], [%v, %read]
  %code = zext i1 %result to i64
  ret i64 %code"
            ),
            "",
            false,
            false,
        );
        let unsafe_read = ll.replace("label %measure, label %join", "label %join, label %measure");
        // Both arms can reach the same inner guard. Neither outcome of g is required.
        let bypass = ll
            .replace(
                "label %inner, label %exit",
                "label %inner, label %bypass\nbypass:\n  br i1 %h, label %inner, label %exit",
            )
            .replace("[false, %join]", "[false, %bypass]");
        let reversed = bypass.replace("label %inner, label %bypass", "label %bypass, label %inner");
        let invalid = [unsafe_read, bypass, reversed].map(|ir| qir_ll_to_bc(&ir).unwrap());
        for level in [0, 2] {
            let rt = execute(&ll, level, None, code);
            assert_eq!((rt.reads, rt.decrements), (reads, releases));
            for bc in &invalid {
                assert_eq!(
                    qir_to_qis(bc, level, test_target(level), None).unwrap_err(),
                    "Expected measurement handle"
                );
            }
        }
    }
}

#[test]
fn repeated_branch_condition_guards_measurement_and_read() {
    for (qubit, taken) in [("null", false), ("inttoptr (i64 1 to ptr)", true)] {
        let ll = qir(
            &format!(
                "entry:
  call void @__quantum__qis__mz__body(ptr {qubit}, ptr null)
  %guard = call i1 @__quantum__rt__read_result(ptr null)
  br i1 %guard, label %measure, label %join
measure:
  call void @__quantum__qis__mz__body(ptr inttoptr (i64 1 to ptr), ptr inttoptr (i64 1 to ptr))
  br label %join
join:
  br i1 %guard, label %read, label %exit
read:
  %value = call i1 @__quantum__rt__read_result(ptr inttoptr (i64 1 to ptr))
  br label %exit
exit:
  %result = phi i1 [false, %join], [%value, %read]
  %code = zext i1 %result to i64
  ret i64 %code"
            ),
            "",
            false,
            false,
        );
        for level in [0, 2] {
            let rt = execute(&ll, level, None, u64::from(taken));
            let count = if taken { 2 } else { 1 };
            assert_eq!((rt.reads, rt.decrements), (count, count));
        }

        // An opposite edge, a fresh measurement, or identical successors
        // can each let the read bypass the measurement.
        for invalid in [
            ll.replace("label %read, label %exit", "label %exit, label %read"),
            ll.replace(
                "br i1 %guard, label %read",
                "call void @__quantum__qis__mz__body(ptr inttoptr (i64 1 to ptr), ptr null)
  %other = call i1 @__quantum__rt__read_result(ptr null)
  br i1 %other, label %read",
            ),
            ll.replace("label %measure, label %join", "label %join, label %join"),
        ] {
            let bc = qir_ll_to_bc(&invalid).unwrap();
            validate_qir(&bc, None).unwrap();
            for level in [0, 2] {
                assert_eq!(
                    qir_to_qis(&bc, level, test_target(level), None).unwrap_err(),
                    "Expected measurement handle"
                );
            }
        }
    }
}

#[test]
fn loop_defined_guard_controls_measurement_and_read_on_the_second_iteration() {
    let ll = qir(
        r"entry:
  br label %loop
loop:
  %second = phi i1 [false, %entry], [true, %latch]
  br i1 %second, label %check, label %join
check:
  br i1 %second, label %measure, label %join
measure:
  call void @__quantum__qis__mz__body(ptr inttoptr (i64 1 to ptr), ptr null)
  br label %join
join:
  br i1 %second, label %read, label %latch
latch:
  call void @__quantum__qis__mz__body(ptr null, ptr inttoptr (i64 1 to ptr))
  br label %loop
read:
  %value = call i1 @__quantum__rt__read_result(ptr null)
  %code = zext i1 %value to i64
  ret i64 %code",
        "",
        false,
        false,
    );
    // Only the second iteration visits check. Reversing its edges leaves
    // result 0 unmeasured on both iterations. The latch measures result 1.
    let bypass = ll.replace("label %measure, label %join", "label %join, label %measure");
    assert_measurement_proof_fails(&bypass);
    for level in [0, 2] {
        let rt = execute(&ll, level, None, 1);
        assert_eq!((rt.reads, rt.decrements), (1, 2));
    }
}

#[test]
fn loop_defined_guard_expires_before_the_outer_measurement_proof() {
    // Keeping %ready before its definition merges the two %b outcomes.
    // The resulting retry would exhaust its budget in the diamonds.
    let ll = guarded_result_pair(&[1], independent_diamonds(16, true)).replace(
        "br i1 %c, label %read1, label %second",
        "br label %loop
loop:
  %ready = phi i1 [false, %inner], [true, %retry]
  br i1 %ready, label %take, label %retry
retry:
  br label %loop
take:
  br i1 %ready, label %read1, label %second",
    );
    for level in [0, 2] {
        let rt = execute(&ll, level, None, 0);
        assert_eq!((rt.reads, rt.decrements), (5, 6));
    }
}

#[test]
fn entry_results_require_a_measurement_on_every_path_to_a_join() {
    for operation in [
        "%value = call i1 @__quantum__rt__read_result(ptr inttoptr (i64 1 to ptr))",
        "call void @__quantum__rt__result_record_output(ptr inttoptr (i64 1 to ptr), ptr @tag)",
    ] {
        for then_body in [
            "",
            "call void @__quantum__qis__mz__body(ptr null, ptr inttoptr (i64 1 to ptr))",
        ] {
            let ll = qir(
                &format!(
                    "entry:
  call void @__quantum__qis__mz__body(ptr null, ptr null)
  %cond = call i1 @__quantum__rt__read_result(ptr null)
  br i1 %cond, label %then, label %else
then:
  {then_body}
  br label %join
else:
  br label %join
join:
  {operation}
  call void @__quantum__qis__mz__body(ptr null, ptr inttoptr (i64 1 to ptr))
  ret i64 0"
                ),
                "",
                false,
                false,
            );
            let bc = qir_ll_to_bc(&ll).unwrap();
            validate_qir(&bc, None).unwrap();
            for level in [0, 2] {
                let error = qir_to_qis(&bc, level, "native", None)
                    .map(|_| ())
                    .expect_err("the join can be reached without a prior measurement");
                assert_eq!(error, "Expected measurement handle");
            }
        }
    }
}

#[test]
fn single_measurement_must_dominate_a_loop_read() {
    for bypass_target in ["measure", "loop"] {
        let ll = qir(
            &format!(
                "entry:
  call void @__quantum__qis__mz__body(ptr null, ptr null)
  %cond = call i1 @__quantum__rt__read_result(ptr null)
  br i1 %cond, label %measure, label %bypass
bypass:
  br label %{bypass_target}
measure:
  call void @__quantum__qis__mz__body(ptr inttoptr (i64 1 to ptr), ptr inttoptr (i64 1 to ptr))
  br label %loop
loop:
  call void @__quantum__rt__result_record_output(ptr inttoptr (i64 1 to ptr), ptr @tag)
  br i1 %cond, label %loop, label %exit
exit:
  ret i64 0"
            ),
            "",
            false,
            false,
        );
        for level in [0, 2] {
            if bypass_target == "measure" {
                let rt = execute(&ll, level, None, 0);
                assert_eq!(rt.outputs, vec![("USER:RESULT:out".into(), vec![true])]);
                assert_eq!((rt.reads, rt.decrements), (2, 2));
            } else {
                let bc = qir_ll_to_bc(&ll).unwrap();
                validate_qir(&bc, None).unwrap();
                let error = qir_to_qis(&bc, level, "native", None)
                    .map(|_| ())
                    .expect_err("the first loop iteration can bypass the sole measurement");
                assert_eq!(error, "Expected measurement handle");
            }
        }
    }
}

#[test]
fn single_measurement_does_not_dominate_a_loop_with_a_second_entry() {
    let ll = qir(
        r"entry:
  call void @__quantum__qis__mz__body(ptr null, ptr inttoptr (i64 1 to ptr))
  %guard = call i1 @__quantum__rt__read_result(ptr inttoptr (i64 1 to ptr))
  br i1 %guard, label %measure, label %bypass
measure:
  call void @__quantum__qis__mz__body(ptr null, ptr null)
  br label %read
read:
  %value = call i1 @__quantum__rt__read_result(ptr null)
  br i1 %value, label %bypass, label %exit
bypass:
  br label %read
exit:
  ret i64 0",
        "",
        false,
        false,
    );
    // One successor order requires another dominator pass before the
    // second entry to the loop is reflected in its immediate dominator.
    let reversed = ll.replace(
        "br i1 %guard, label %measure, label %bypass",
        "br i1 %guard, label %bypass, label %measure",
    );
    for ll in [ll, reversed] {
        let bc = qir_ll_to_bc(&ll).unwrap();
        validate_qir(&bc, None).unwrap();
        let error = qir_to_qis(&bc, 0, "native", None)
            .map(|_| ())
            .expect_err("a second entry to the loop bypasses the measurement");
        assert_eq!(error, "Expected measurement handle");
    }
}

#[test]
fn straight_line_pending_overwrites_and_unread_exits_use_storage() {
    for (body, reads, decrements, outputs) in [
        (
            "entry:\n call void @__quantum__qis__mz__body(ptr null, ptr null)\n call void @__quantum__qis__mz__body(ptr null, ptr null)\n call void @__quantum__qis__mz__body(ptr inttoptr (i64 1 to ptr), ptr null)\n call void @__quantum__rt__result_record_output(ptr null, ptr @tag)\n ret i64 0",
            1,
            3,
            vec![("USER:RESULT:out".into(), vec![true])],
        ),
        (
            "entry:\n call void @__quantum__qis__mz__body(ptr null, ptr null)\n call void @__quantum__qis__mz__body(ptr inttoptr (i64 1 to ptr), ptr null)\n call void @__quantum__rt__result_record_output(ptr null, ptr @tag)\n ret i64 0",
            1,
            2,
            vec![("USER:RESULT:out".into(), vec![true])],
        ),
        (
            "entry:\n call void @__quantum__qis__mz__body(ptr null, ptr null)\n ret i64 0",
            0,
            1,
            vec![],
        ),
    ] {
        let ll = qir(body, "", false, false);
        for level in [0, 2] {
            let rt = execute(&ll, level, None, 0);
            assert_eq!(rt.outputs, outputs);
            assert_eq!((rt.reads, rt.decrements), (reads, decrements));
        }
    }
}

#[test]
fn straight_line_overwrites_before_cross_block_reads_use_storage() {
    let count = 128;
    let mut body = String::from("entry:\n br label %measure0\n");
    for id in 0..count {
        writeln!(
            body,
            "measure{id}:\n call void @__quantum__qis__mz__body(ptr null, ptr inttoptr (i64 {id} to ptr))\n br label %overwrite{id}\noverwrite{id}:\n call void @__quantum__qis__mz__body(ptr inttoptr (i64 1 to ptr), ptr inttoptr (i64 {id} to ptr))\n br label %measure{}",
            id + 1
        )
        .unwrap();
    }
    writeln!(body, "measure{count}:").unwrap();
    for id in 0..count {
        writeln!(
            body,
            " %r{id} = call i1 @__quantum__rt__read_result(ptr inttoptr (i64 {id} to ptr))"
        )
        .unwrap();
    }
    body.push_str(
        " call void @__quantum__rt__result_record_output(ptr null, ptr @tag)\n ret i64 0",
    );
    let ll = qir(&body, "", false, false).replace(
        "\"required_num_results\"=\"2\"",
        &format!("\"required_num_results\"=\"{count}\""),
    );
    for level in [0, 2] {
        let rt = execute(&ll, level, None, 0);
        assert_eq!((rt.reads, rt.decrements), (count, 2 * count));
        assert_eq!(rt.outputs, vec![("USER:RESULT:out".into(), vec![true])]);
    }
}

#[test]
fn reordered_straight_line_blocks_use_current_result_values() {
    let ll = qir(
        r"entry:
  br label %measure
output:
  call void @__quantum__rt__result_record_output(ptr null, ptr @tag)
  ret i64 0
measure:
  call void @__quantum__qis__mz__body(ptr inttoptr (i64 1 to ptr), ptr null)
  br label %output",
        "",
        false,
        false,
    );
    for level in [0, 2] {
        let rt = execute(&ll, level, None, 0);
        assert_eq!(rt.outputs, vec![("USER:RESULT:out".into(), vec![true])]);
        assert_eq!((rt.reads, rt.decrements), (1, 1));
    }
}

#[rstest::rstest]
#[case("tuple", "USER:QIRTUPLE:out")]
#[case("array", "USER:QIRARRAY:out")]
fn reordered_straight_line_outputs_keep_shared_tag_schemas(
    #[case] kind: &str,
    #[case] aggregate_tag: &str,
    #[values(false, true)] split_output: bool,
    #[values(0, 2)] level: u32,
) {
    let marker = format!("call void @__quantum__rt__{kind}_record_output(i64 1, ptr @tag)");
    let (before_scalar, in_predecessor) = if split_output {
        ("", marker.as_str())
    } else {
        (marker.as_str(), "")
    };
    let ll = qir(
        &format!(
            r"entry:
  call void @__quantum__qis__mz__body(ptr inttoptr (i64 1 to ptr), ptr null)
  br label %measure
scalar:
  {before_scalar}
  call void @__quantum__rt__result_record_output(ptr null, ptr @tag)
  ret i64 0
measure:
  call void @__quantum__qis__mz__body(ptr null, ptr inttoptr (i64 1 to ptr))
  %other = call i1 @__quantum__rt__read_result(ptr inttoptr (i64 1 to ptr))
  {in_predecessor}
  br label %scalar"
        ),
        &format!("declare void @__quantum__rt__{kind}_record_output(i64, ptr)"),
        false,
        true,
    );
    let computed = ll
        .replace(
            "scalar:\n",
            "scalar:\n %id = select i1 %other, ptr inttoptr (i64 1 to ptr), ptr null\n",
        )
        .replace(
            "result_record_output(ptr null,",
            "result_record_output(ptr %id,",
        );
    for ll in [&ll, &computed] {
        let rt = execute(ll, level, None, 0);
        assert_eq!(rt.int_outputs, vec![(aggregate_tag.into(), 1)]);
        assert_eq!(rt.outputs, vec![("USER:RESULT:out".into(), vec![true])]);
        assert_eq!((rt.reads, rt.decrements), (2, 2));
    }
}

#[test]
fn entry_static_branch_measurements_reach_merge() {
    for take_then in [false, true] {
        for reverse_blocks in [false, true] {
            let then_block = "then:\n call void @__quantum__qis__mz__body(ptr inttoptr (i64 1 to ptr), ptr null)\n br label %merge\n";
            let else_block = "else:\n call void @__quantum__qis__mz__body(ptr null, ptr null)\n br label %merge\n";
            let blocks = if reverse_blocks {
                format!("{else_block}{then_block}")
            } else {
                format!("{then_block}{else_block}")
            };
            let ll = qir(
                &format!(
                    "entry:\n br i1 {take_then}, label %then, label %else\n{blocks}\
                     merge:\n %value = call i1 @__quantum__rt__read_result(ptr null)\n \
                     call void @__quantum__rt__result_record_output(ptr null, ptr @tag)\n ret i64 0"
                ),
                "",
                false,
                false,
            );
            for level in [0, 2] {
                let rt = execute(&ll, level, None, 0);
                assert_eq!(
                    rt.outputs,
                    vec![("USER:RESULT:out".into(), vec![take_then])]
                );
                assert_eq!((rt.reads, rt.decrements, rt.allocated), (1, 1, 0));
            }
        }
    }
}

#[test]
fn adjacent_static_result_pairs_across_a_branch_avoid_slots() {
    let count = 257;
    for take_branch in [false, true] {
        let qubit = if take_branch {
            "inttoptr (i64 1 to ptr)"
        } else {
            "null"
        };
        let mut body = format!(
            r"entry:
  call void @__quantum__qis__mz__body(ptr {qubit}, ptr null)
  %cond = call i1 @__quantum__rt__read_result(ptr null)
  br i1 %cond, label %measure, label %done
measure:
"
        );
        for id in 1..count {
            writeln!(
                body,
                "  call void @__quantum__qis__mz__body(ptr null, ptr inttoptr (i64 {id} to ptr))\n  %value{id} = call i1 @__quantum__rt__read_result(ptr inttoptr (i64 {id} to ptr))",
            )
            .unwrap();
        }
        body.push_str("  br label %done\ndone:\n  ret i64 0");
        let ll = qir_with_result_count(&body, "", false, false, count);

        assert!(!entry_uses_result_slots(&ll));
        for level in [0, 2] {
            let rt = execute(&ll, level, None, 0);
            let calls = if take_branch {
                usize::try_from(count).unwrap()
            } else {
                1
            };
            assert_eq!((rt.reads, rt.decrements, rt.allocated), (calls, calls, 0));
        }
    }
}

#[test]
fn adjacent_pair_keeps_branch_join_result_in_slots() {
    for take_then in [false, true] {
        let qubit = if take_then {
            "inttoptr (i64 1 to ptr)"
        } else {
            "null"
        };
        let ll = qir(
            &format!(
                r"entry:
  call void @__quantum__qis__mz__body(ptr {qubit}, ptr inttoptr (i64 1 to ptr))
  %cond = call i1 @__quantum__rt__read_result(ptr inttoptr (i64 1 to ptr))
  br i1 %cond, label %then, label %else
then:
  call void @__quantum__qis__mz__body(ptr inttoptr (i64 1 to ptr), ptr null)
  br label %join
else:
  call void @__quantum__qis__mz__body(ptr null, ptr null)
  br label %join
join:
  %value = call i1 @__quantum__rt__read_result(ptr null)
  %exit = zext i1 %value to i64
  ret i64 %exit"
            ),
            "",
            false,
            false,
        );

        assert!(entry_uses_result_slots(&ll));
        for level in [0, 2] {
            let rt = execute(&ll, level, None, u64::from(take_then));
            assert_eq!((rt.reads, rt.decrements), (2, 2));
        }
    }
}

#[test]
fn adjacent_static_result_pairs_accept_high_sparse_ids() {
    let count = crate::MAX_STATIC_RESULTS;
    let fixture = |id| {
        qir_with_result_count(
            &format!(
                r"entry:
  call void @__quantum__qis__mz__body(ptr inttoptr (i64 1 to ptr), ptr inttoptr (i64 {id} to ptr))
  %value = call i1 @__quantum__rt__read_result(ptr inttoptr (i64 {id} to ptr))
  br i1 %value, label %one, label %zero
one:
  ret i64 1
zero:
  ret i64 0"
            ),
            "",
            false,
            false,
            count,
        )
    };
    let ll = fixture(count - 1);
    assert!(!entry_uses_result_slots(&ll));
    for level in [0, 2] {
        let rt = execute(&ll, level, None, 1);
        assert_eq!((rt.reads, rt.decrements, rt.allocated), (1, 1, 0));
    }
    assert_rejected(
        &fixture(count),
        &format!("Result index {count} exceeds required_num_results ({count})"),
    );
}

#[test]
fn adjacent_pairs_reuse_result_id_across_branches_and_loop_iterations() {
    let ll = qir(
        r"entry:
  br label %repeat
repeat:
  %i = phi i64 [ 0, %entry ], [ %next, %step ]
  %is_odd = icmp eq i64 %i, 1
  br i1 %is_odd, label %odd, label %even
step:
  %next = add i64 %i, 1
  %more = icmp ult i64 %next, 3
  br i1 %more, label %repeat, label %done
odd:
  call void @__quantum__qis__mz__body(ptr inttoptr (i64 1 to ptr), ptr null)
  call void @__quantum__rt__result_record_output(ptr null, ptr @tag)
  br label %step
even:
  call void @__quantum__qis__mz__body(ptr null, ptr null)
  call void @__quantum__rt__result_record_output(ptr null, ptr @tag)
  br label %step
done:
  ret i64 0",
        "",
        false,
        false,
    );

    assert!(!entry_uses_result_slots(&ll));
    for level in [0, 2] {
        let rt = execute(&ll, level, None, 0);
        assert_eq!(
            rt.outputs,
            [
                ("USER:RESULT:out".into(), vec![false]),
                ("USER:RESULT:out".into(), vec![true]),
                ("USER:RESULT:out".into(), vec![false]),
            ],
        );
        assert_eq!((rt.reads, rt.decrements), (3, 3));
    }
}

#[test]
fn native_call_outside_an_adjacent_pair_can_omit_nounwind() {
    let call = "  call void @foreign()\n";
    for (between, after) in [("", call), (call, "")] {
        let ll = qir(
            &format!(
                r"entry:
  call void @__quantum__qis__mz__body(ptr null, ptr null)
{between}  %value = call i1 @__quantum__rt__read_result(ptr null)
{after}  br i1 %value, label %one, label %zero
one:
  ret i64 1
zero:
  ret i64 0"
            ),
            "declare void @foreign()",
            false,
            false,
        );
        let bc = qir_ll_to_bc(&ll).unwrap();
        for level in [0, 2] {
            let translated = crate::qir_to_qis_with_passthrough_calls(
                &bc,
                level,
                test_target(level),
                None,
                &["foreign"],
            );
            if between.is_empty() {
                let output = translated.unwrap();
                let ctx = Context::create();
                let buffer = MemoryBuffer::create_from_memory_range_copy(&output, "native_call");
                let module = Module::parse_bitcode_from_buffer(&buffer, &ctx).unwrap();
                module.verify().unwrap();
                let native = module.get_function("foreign").unwrap();
                assert!(
                    native
                        .as_global_value()
                        .as_pointer_value()
                        .get_first_use()
                        .is_some()
                );
            } else {
                assert_eq!(
                    translated.unwrap_err(),
                    "Pass-through function `foreign` must be nounwind with local static results"
                );
            }
        }
    }
}

#[test]
fn adjacent_read_of_another_result_keeps_pending_future_cleanup() {
    let ll = qir(
        r"entry:
  call void @__quantum__qis__mz__body(ptr inttoptr (i64 1 to ptr), ptr null)
  %cond = call i1 @__quantum__rt__read_result(ptr null)
  br i1 %cond, label %then, label %done
then:
  call void @__quantum__qis__mz__body(ptr null, ptr inttoptr (i64 1 to ptr))
  %cached = call i1 @__quantum__rt__read_result(ptr null)
  %value = zext i1 %cached to i64
  br label %done
done:
  %exit = phi i64 [ 0, %entry ], [ %value, %then ]
  ret i64 %exit",
        "",
        false,
        false,
    );

    assert!(entry_uses_result_slots(&ll));
    for level in [0, 2] {
        let rt = execute(&ll, level, None, 1);
        assert_eq!((rt.reads, rt.decrements), (1, 2));
    }
}

#[test]
fn entry_static_sibling_reads_share_the_measured_value() {
    for take_then in [false, true] {
        let ll = qir(
            &format!(
                "entry:\n \
                 call void @__quantum__qis__mz__body(ptr inttoptr (i64 1 to ptr), ptr null)\n \
                 br i1 {take_then}, label %then, label %else\n\
                 then:\n %a = call i1 @__quantum__rt__read_result(ptr null)\n \
                 call void @__quantum__rt__result_record_output(ptr null, ptr @tag)\n br label %merge\n\
                 else:\n %b = call i1 @__quantum__rt__read_result(ptr null)\n \
                 call void @__quantum__rt__result_record_output(ptr null, ptr @tag)\n br label %merge\n\
                 merge:\n call void @__quantum__rt__result_record_output(ptr null, ptr @tag)\n ret i64 0"
            ),
            "",
            false,
            false,
        );
        for level in [0, 2] {
            let rt = execute(&ll, level, None, 0);
            assert_eq!(
                rt.outputs,
                vec![
                    ("USER:RESULT:out".into(), vec![true]),
                    ("USER:RESULT:out".into(), vec![true]),
                ]
            );
            assert_eq!((rt.reads, rt.decrements), (1, 1));
        }
    }
}

#[test]
fn entry_static_loop_reads_the_current_measurement() {
    let ll = qir(
        r"entry:
  call void @__quantum__qis__mz__body(ptr inttoptr (i64 1 to ptr), ptr null)
  br label %loop
loop:
  %i = phi i64 [0, %entry], [%next, %loop]
  %value = call i1 @__quantum__rt__read_result(ptr null)
  call void @__quantum__rt__result_record_output(ptr null, ptr @tag)
  call void @__quantum__qis__mz__body(ptr null, ptr null)
  %next = add i64 %i, 1
  %more = icmp ult i64 %next, 2
  br i1 %more, label %loop, label %done
done:
  ret i64 0",
        "",
        false,
        false,
    );
    for level in [0, 2] {
        let rt = execute(&ll, level, None, 0);
        assert_eq!(
            rt.outputs,
            vec![
                ("USER:RESULT:out".into(), vec![true]),
                ("USER:RESULT:out".into(), vec![false]),
            ]
        );
        assert_eq!((rt.reads, rt.decrements, rt.allocated), (2, 3, 0));
    }
}

#[test]
fn entry_static_overwrites_and_unread_returns_release_futures() {
    for value in [false, true] {
        let qubit = u64::from(value);
        let ll = qir(
            &format!(
                "entry:\n \
                 call void @__quantum__qis__mz__body(ptr null, ptr null)\n \
                 call void @__quantum__qis__mz__body(ptr inttoptr (i64 {qubit} to ptr), ptr null)\n \
                 %value = call i1 @__quantum__rt__read_result(ptr null)\n \
                 call void @__quantum__rt__result_record_output(ptr null, ptr @tag)\n \
                 br i1 %value, label %yes, label %no\n\
                 yes:\n call void @__quantum__qis__mz__body(ptr null, ptr inttoptr (i64 1 to ptr))\n ret i64 1\n\
                 no:\n call void @__quantum__qis__mz__body(ptr null, ptr inttoptr (i64 1 to ptr))\n ret i64 0"
            ),
            "",
            false,
            false,
        );
        for level in [0, 2] {
            let rt = execute(&ll, level, None, u64::from(value));
            assert_eq!(rt.outputs, vec![("USER:RESULT:out".into(), vec![value])]);
            assert_eq!((rt.reads, rt.decrements, rt.allocated), (1, 3, 0));
        }
    }
}

#[test]
fn static_arrays_preserve_values_order_duplicates_and_cached_reads() {
    let ll = qir(
        r"entry:
  %a = alloca [3 x ptr]
  %v0 = insertvalue [3 x ptr] poison, ptr inttoptr (i64 1 to ptr), 0
  %v1 = insertvalue [3 x ptr] %v0, ptr null, 1
  %v2 = insertvalue [3 x ptr] %v1, ptr inttoptr (i64 1 to ptr), 2
  store [3 x ptr] %v2, ptr %a
  call void @__quantum__qis__mz__body(ptr null, ptr null)
  call void @__quantum__qis__mz__body(ptr inttoptr (i64 1 to ptr), ptr inttoptr (i64 1 to ptr))
  %cached = call i1 @__quantum__rt__read_result(ptr inttoptr (i64 1 to ptr))
  call void @__quantum__rt__result_array_record_output(i64 3, ptr %a, ptr @tag)
  call void @__quantum__rt__result_record_output(ptr null, ptr @tag)
  call void @__quantum__rt__result_array_record_output(i64 3, ptr %a, ptr @tag)
  ret i64 0",
        "",
        false,
        true,
    );
    for level in [0, 2] {
        let rt = execute(&ll, level, None, 0);
        assert_eq!(
            rt.outputs,
            vec![
                ("USER:RESULT_ARRAY:out".into(), vec![true, false, true]),
                ("USER:RESULT:out".into(), vec![false]),
                ("USER:RESULT_ARRAY:out".into(), vec![true, false, true]),
            ]
        );
        assert_eq!((rt.reads, rt.decrements, rt.allocated), (2, 2, 0));
    }
}

#[test]
fn helper_allocations_escape_and_remain_distinct() {
    let ll = qir(
        r"entry:
  %a = alloca [2 x ptr]
  br label %body
body:
  call void @allocate(ptr %a)
  %r0 = load ptr, ptr %a
  %second = getelementptr [2 x ptr], ptr %a, i64 0, i64 1
  call void @allocate(ptr %second)
  %r1 = load ptr, ptr %second
  call void @__quantum__qis__mz__body(ptr inttoptr (i64 1 to ptr), ptr %r0)
  call void @__quantum__qis__mz__body(ptr null, ptr %r1)
  call void @__quantum__rt__result_array_record_output(i64 2, ptr %a, ptr @tag)
  call void @__quantum__rt__result_array_release(i64 2, ptr %a)
  ret i64 0",
        r"define void @allocate(ptr %out) {
entry:
  %r = call ptr @__quantum__rt__result_allocate(ptr null)
  store ptr %r, ptr %out
  ret void
}",
        true,
        true,
    );
    for level in [0, 2] {
        let rt = execute(&ll, level, None, 0);
        assert_eq!(rt.outputs.first().expect("one output").1, vec![true, false]);
        assert_eq!((rt.allocated, rt.freed, rt.peak), (2, 2, 2));
    }
}

#[test]
fn loops_reclaim_scalar_and_bulk_storage_and_pending_futures() {
    let ll = qir(
        r"entry:
  %a = alloca [2 x ptr]
  br label %header
header:
  %i = phi i64 [0, %entry], [%next, %body]
  %more = icmp ult i64 %i, 128
  br i1 %more, label %body, label %done
body:
  call void @work(ptr inttoptr (i64 1 to ptr))
  call void @__quantum__rt__result_array_allocate(i64 2, ptr %a, ptr null)
  %r = load ptr, ptr %a
  call void @__quantum__qis__mz__body(ptr null, ptr %r)
  call void @__quantum__rt__result_array_release(i64 2, ptr %a)
  %next = add i64 %i, 1
  br label %header
done:
  ret i64 0",
        r"define void @work(ptr %q) {
entry:
  %r = call ptr @__quantum__rt__result_allocate(ptr null)
  call void @__quantum__qis__mz__body(ptr %q, ptr %r)
  call void @__quantum__qis__mz__body(ptr %q, ptr %r)
  %v = call i1 @__quantum__rt__read_result(ptr %r)
  %cached = call i1 @__quantum__rt__read_result(ptr %r)
  call void @__quantum__rt__result_release(ptr %r)
  ret void
}",
        true,
        true,
    );
    for level in [0, 2] {
        let rt = execute(&ll, level, None, 0);
        assert_eq!((rt.allocated, rt.freed, rt.peak), (384, 384, 2));
        assert_eq!((rt.reads, rt.decrements), (128, 384));
    }
}

#[test]
fn repeated_loop_callsite_can_keep_multiple_results_alive() {
    let ll = qir(
        r"entry:
  %a = alloca [2 x ptr]
  br label %loop
loop:
  %i = phi i64 [0, %entry], [%next, %loop]
  %out = getelementptr [2 x ptr], ptr %a, i64 0, i64 %i
  %r = call ptr @__quantum__rt__result_allocate(ptr null)
  store ptr %r, ptr %out
  call void @__quantum__qis__mz__body(ptr inttoptr (i64 1 to ptr), ptr %r)
  %next = add i64 %i, 1
  %more = icmp ult i64 %next, 2
  br i1 %more, label %loop, label %done
done:
  call void @__quantum__rt__result_array_record_output(i64 2, ptr %a, ptr @tag)
  call void @__quantum__rt__result_array_release(i64 2, ptr %a)
  ret i64 0",
        "",
        true,
        true,
    );
    for level in [0, 2] {
        let rt = execute(&ll, level, None, 0);
        assert_eq!((rt.allocated, rt.freed, rt.peak), (2, 2, 2));
        assert_eq!((rt.reads, rt.decrements), (2, 2));
        assert_eq!(rt.outputs.first().expect("one output").1, vec![true, true]);
    }
}

#[test]
fn allocation_failure_sets_flags_and_rolls_back_bulk_prefix() {
    for limit in [0, 1] {
        let ll = qir(
            r"entry:
  %a = alloca [2 x ptr]
  %err = alloca i1
  store i1 false, ptr %err
  br label %body
body:
  call void @__quantum__rt__result_array_allocate(i64 2, ptr %a, ptr %err)
  %failed = load i1, ptr %err
  %code = zext i1 %failed to i64
  ret i64 %code",
            "",
            true,
            true,
        );
        for level in [0, 2] {
            let rt = execute(&ll, level, Some(limit), 1);
            assert_eq!((rt.allocated, rt.freed), (limit, limit));
        }
    }
    let ll = qir(
        r"entry:
  %err = alloca i1
  %r = call ptr @__quantum__rt__result_allocate(ptr %err)
  %failed = load i1, ptr %err
  %null = icmp eq ptr %r, null
  %okay = and i1 %failed, %null
  %code = zext i1 %okay to i64
  ret i64 %code",
        "",
        true,
        false,
    );
    execute(&ll, 0, Some(0), 1);
}

#[test]
fn allocations_start_false_and_empty_bulk_clears_error_flag() {
    let ll = qir(
        r"entry:
  %empty = alloca [0 x ptr]
  %err = alloca i1
  store i1 true, ptr %err
  call void @__quantum__rt__result_array_allocate(i64 0, ptr %empty, ptr %err)
  %failed = load i1, ptr %err
  call void @__quantum__rt__result_array_record_output(i64 0, ptr %empty, ptr @tag)
  %r = call ptr @__quantum__rt__result_allocate(ptr %err)
  %value = call i1 @__quantum__rt__read_result(ptr %r)
  %allocation_failed = load i1, ptr %err
  %bad = or i1 %failed, %value
  %all_bad = or i1 %bad, %allocation_failed
  call void @__quantum__rt__result_release(ptr %r)
  %code = zext i1 %all_bad to i64
  ret i64 %code",
        "",
        true,
        true,
    );
    for level in [0, 2] {
        let rt = execute(&ll, level, None, 0);
        assert_eq!((rt.allocated, rt.freed, rt.reads), (1, 1, 0));
        assert_eq!(
            rt.outputs.first().expect("one output").1,
            Vec::<bool>::new()
        );
    }
}

#[test]
fn static_pending_overwrites_and_multiple_returns_cleanup() {
    let ll = qir(
        r"entry:
  %empty = alloca [0 x ptr]
  call void @__quantum__rt__result_array_record_output(i64 0, ptr %empty, ptr @tag)
  call void @__quantum__qis__mz__body(ptr null, ptr null)
  call void @__quantum__qis__mz__body(ptr inttoptr (i64 1 to ptr), ptr null)
  %v = call i1 @__quantum__rt__read_result(ptr null)
  br i1 %v, label %yes, label %no
yes:
  call void @__quantum__qis__mz__body(ptr null, ptr inttoptr (i64 1 to ptr))
  ret i64 1
no:
  ret i64 0",
        "",
        false,
        true,
    );
    for level in [0, 2] {
        let rt = execute(&ll, level, None, 1);
        assert_eq!((rt.reads, rt.decrements), (1, 3));
    }
}

#[test]
fn input_heap_runtime_symbols_cannot_bypass_validation() {
    for (name, signature, call) in [
        (
            "heap_alloc",
            "ptr @heap_alloc(i64)",
            "%p = call ptr @heap_alloc(i64 1)",
        ),
        (
            "heap_free",
            "void @heap_free(ptr)",
            "call void @heap_free(ptr inttoptr (i64 1 to ptr))",
        ),
    ] {
        for attribute in ["", "\"wasm\"", "\"cudaq-fnid\"=\"heap\""] {
            for placement in ["unused", "entry", "helper"] {
                let body = match placement {
                    "entry" => format!("entry:\n {call}\n ret i64 0"),
                    "helper" => "entry:\n call void @helper()\n ret i64 0".into(),
                    _ => "entry:\n ret i64 0".into(),
                };
                let mut helpers = format!("declare {signature}");
                if !attribute.is_empty() {
                    write!(helpers, " #2\nattributes #2 = {{ {attribute} }}").unwrap();
                }
                if placement == "helper" {
                    write!(
                        helpers,
                        "\ndefine void @helper() {{\n {call}\n ret void\n}}"
                    )
                    .unwrap();
                }
                let bc = qir_ll_to_bc(&qir(&body, &helpers, true, false)).unwrap();
                let expected = format!("Input QIR uses reserved heap runtime symbol: {name}");
                let validation = validate_qir(&bc, None).unwrap_err();
                let translation = qir_to_qis(&bc, 0, "native", None).unwrap_err();
                assert!(validation.contains(&expected), "{validation}");
                assert!(translation.contains(&expected), "{translation}");
                let passthrough =
                    crate::qir_to_qis_with_passthrough_calls(&bc, 0, "native", None, &[name])
                        .unwrap_err();
                assert!(passthrough.contains("reserved"), "{passthrough}");
            }
        }
    }
}

#[test]
fn malformed_runtime_symbols_fail_validation_and_direct_translation() {
    for declaration in [
        "declare i64 @heap_alloc(i64)",
        "declare ptr @heap_alloc(i32)",
        "declare ptr @heap_alloc(i64, ...)",
        "declare i64 @heap_free(ptr)",
        "declare void @heap_free(i64)",
        "define ptr @heap_alloc(i64 %n) { ret ptr null }",
        "define void @heap_free(ptr %p) { ret void }",
        "@heap_alloc = global i64 0",
        "@heap_free = global i64 0",
        "@qir_qis.static_results = global i64 0",
    ] {
        let ll = qir("entry:\n ret i64 0", declaration, true, false);
        let bc = qir_ll_to_bc(&ll).unwrap();
        assert!(validate_qir(&bc, None).is_err(), "{declaration}");
        assert!(qir_to_qis(&bc, 0, "native", None).is_err(), "{declaration}");
    }
}

#[allow(
    clippy::panic,
    clippy::unreachable,
    reason = "child process must fail if its runtime termination path returns"
)]
fn run_result_panic_case(case: &str, level: u32) -> ! {
    if matches!(case, "computed_table" | "static_table") {
        let fixture = if case == "computed_table" {
            unread_computed_result
        } else {
            unread_static_measurements
        };
        execute(
            &fixture(super::STACK_RESULT_SLOTS + 1, false),
            level,
            Some(0),
            0,
        );
        panic!("failed static table allocation returned");
    }
    let (body, dynamic, fail_after) = match case {
        "scalar" => (
            "entry:\n %r = call ptr @__quantum__rt__result_allocate(ptr null)\n ret i64 0",
            true,
            Some(0),
        ),
        "bulk" => (
            "entry:\n %a = alloca [2 x ptr]\n call void @__quantum__rt__result_array_allocate(i64 2, ptr %a, ptr null)\n ret i64 0",
            true,
            Some(1),
        ),
        "bounds" => (
            "entry:\n %a = alloca [1 x ptr]\n store ptr inttoptr (i64 2 to ptr), ptr %a\n call void @__quantum__rt__result_array_record_output(i64 1, ptr %a, ptr @tag)\n ret i64 0",
            false,
            None,
        ),
        "loaded_unmeasured" => (
            "entry:\n %a = alloca [1 x ptr]\n store ptr null, ptr %a\n %id = load ptr, ptr %a\n call void @__quantum__qis__mz__body(ptr null, ptr inttoptr (i64 1 to ptr))\n call i1 @__quantum__rt__read_result(ptr %id)\n ret i64 0",
            false,
            None,
        ),
        "output_unmeasured" => (
            "entry:\n %a = alloca [1 x ptr]\n store ptr null, ptr %a\n %id = load ptr, ptr %a\n call void @__quantum__rt__result_record_output(ptr %id, ptr null)\n ret i64 0",
            false,
            None,
        ),
        "loaded_bounds" | "negative_id" => (
            "entry:\n %a = alloca [1 x ptr]\n store ptr inttoptr (i64 2 to ptr), ptr %a\n %id = load ptr, ptr %a\n call void @__quantum__qis__mz__body(ptr null, ptr %id)\n ret i64 0",
            false,
            None,
        ),
        "empty_bounds" => (
            "entry:\n %a = alloca [1 x ptr]\n store ptr null, ptr %a\n call void @__quantum__rt__result_array_record_output(i64 1, ptr %a, ptr @tag)\n ret i64 0",
            false,
            None,
        ),
        _ => unreachable!("known child case"),
    };
    let mut ll = qir(body, "", dynamic, true);
    if case == "negative_id" {
        ll = ll.replace("i64 2 to ptr", "i64 -1 to ptr");
    } else if case == "empty_bounds" {
        ll = ll.replace(
            "\"required_num_results\"=\"2\"",
            "\"required_num_results\"=\"0\"",
        );
    }
    execute(&ll, level, fail_after, 0);
    panic!("runtime error path returned");
}

#[test]
fn result_runtime_panics_report_diagnostics() {
    const ENV: &str = "QIR_QIS_RESULT_PANIC_CASE";
    const ALLOCATION: &str = "EXIT:INT:No memory available for result allocation.";
    const BOUNDS: &str = "EXIT:INT:Static result index out of bounds.";
    const MISSING: &str = "EXIT:INT:Expected measurement handle";
    if let Ok(case) = std::env::var(ENV) {
        let level = std::env::var("QIR_QIS_PANIC_LEVEL")
            .unwrap()
            .parse()
            .unwrap();
        run_result_panic_case(&case, level);
    }
    for (case, expected_diagnostic) in [
        ("scalar", ALLOCATION),
        ("bulk", ALLOCATION),
        ("static_table", ALLOCATION),
        ("computed_table", ALLOCATION),
        ("bounds", BOUNDS),
        ("empty_bounds", BOUNDS),
        ("loaded_bounds", BOUNDS),
        ("negative_id", BOUNDS),
        ("loaded_unmeasured", MISSING),
        ("output_unmeasured", MISSING),
    ] {
        for level in [0, 2] {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "result_runtime::tests::result_runtime_panics_report_diagnostics",
                    "--nocapture",
                ])
                .env(ENV, case)
                .env("QIR_QIS_PANIC_LEVEL", level.to_string())
                .output()
                .unwrap();
            assert_eq!(
                output.status.code(),
                Some(77),
                "{case}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(stderr.contains("qir-qis runtime panic: 1001, live slots: 0"));
            assert!(
                stderr.contains(&format!("diagnostic: {expected_diagnostic}\n")),
                "{stderr}"
            );
        }
    }
}

#[test]
fn static_ids_loaded_from_arrays_work_in_helpers() {
    let ll = qir(
        r"entry:
  %a = alloca [1 x ptr]
  store ptr null, ptr %a
  %id = load ptr, ptr %a
  call void @measure_static(ptr inttoptr (i64 1 to ptr), ptr %id)
  %read = call i1 @__quantum__rt__read_result(ptr %id)
  call void @__quantum__rt__result_array_record_output(i64 1, ptr %a, ptr @tag)
  ret i64 0",
        r"define void @measure_static(ptr %q, ptr %r) {
entry:
  call void @__quantum__qis__mz__body(ptr %q, ptr %r)
  ret void
}",
        false,
        true,
    );
    for level in [0, 2] {
        let rt = execute(&ll, level, None, 0);
        assert_eq!(rt.outputs.first().expect("one output").1, vec![true]);
        assert_eq!((rt.reads, rt.decrements), (1, 1));
    }
}

proptest::proptest! {
    #![proptest_config(proptest::test_runner::Config::with_cases(32))]

    #[test]
    fn dominance_ranges_match_reachability_with_a_block_removed(
        edges in proptest::collection::vec(
            (proptest::option::of(1_usize..6), proptest::option::of(1_usize..6)),
            6
        )
    ) {
        use proptest::test_runner::TestCaseError;

        let context = Context::create();
        let module = context.create_module("dominance");
        let ty = context.void_type().fn_type(&[context.bool_type().into()], false);
        let function = module.add_function("cfg", ty, None);
        let condition = function.get_first_param().unwrap().into_int_value();
        let blocks: Vec<_> = edges
            .iter()
            .map(|_| context.append_basic_block(function, "block"))
            .collect();
        let target = |index| {
            blocks.get(index).copied()
                .ok_or_else(|| TestCaseError::fail("generated invalid branch target"))
        };
        let builder = context.create_builder();
        for (&block, &(left, right)) in blocks.iter().zip(&edges) {
            builder.position_at_end(block);
            match (left, right) {
                (Some(left), Some(right)) => {
                    builder.build_conditional_branch(
                        condition,
                        target(left)?,
                        target(right)?,
                    ).unwrap();
                }
                (Some(next), None) | (None, Some(next)) => {
                    builder.build_unconditional_branch(target(next)?).unwrap();
                }
                (None, None) => {
                    builder.build_return(None).unwrap();
                }
            }
        }
        module.verify().unwrap();

        let reachable_without = |removed| {
            let mut visited = HashSet::new();
            let mut work = vec![0];
            while let Some(block) = work.pop() {
                if Some(block) != removed && visited.insert(block) {
                    let (left, right) = edges.get(block)
                        .ok_or_else(|| TestCaseError::fail("generated invalid branch target"))?;
                    work.extend(left.iter().chain(right.iter()).copied());
                }
            }
            Ok::<_, TestCaseError>(visited)
        };
        let ranges = super::result_dominance_ranges(*blocks.first().unwrap()).unwrap();
        let reachable = reachable_without(None)?;
        for (index, block) in blocks.iter().enumerate() {
            proptest::prop_assert_eq!(ranges.contains_key(block), reachable.contains(&index));
            let without_block = reachable_without(Some(index))?;
            for (other_index, other) in blocks.iter().enumerate() {
                let dominates = ranges.get(block).zip(ranges.get(other))
                    .is_some_and(|(range, other)| range.contains(&other.start));
                let expected = reachable.contains(&other_index) && !without_block.contains(&other_index);
                proptest::prop_assert_eq!(dominates, expected, "blocks {} and {} in {:?}", index, other_index, edges);
            }
        }
    }

    #[test]
    fn sparse_static_result_ids_use_compact_slot_offsets(
        ids in proptest::collection::btree_set(5_u64..64, 2..8)
    ) {
        use inkwell::{AddressSpace, values::Operand};

        let ctx = Context::create();
        let module = ctx.create_module("sparse_result_slots");
        let function = module.add_function("test", ctx.void_type().fn_type(&[], false), None);
        let builder = ctx.create_builder();
        builder.position_at_end(ctx.append_basic_block(function, "entry"));
        let ty = super::get_dynamic_result_slot_type(&ctx)
            .array_type(u32::try_from(ids.len()).unwrap());
        let slots = super::LocalResultSlots {
            table: builder.build_alloca(ty, "results").unwrap(),
            ty,
            index: super::LocalResultIndex::Compact(ids.iter().copied().collect()),
        };
        for (index, &id) in ids.iter().enumerate() {
            let pointer = ctx.i64_type().const_int(id, false).const_to_pointer(
                ctx.ptr_type(AddressSpace::default()),
            );
            let gep = slots.slot(&ctx, &module, &builder, pointer, super::ScalarAccess::Read).unwrap().as_instruction().unwrap();
            let offset = gep.get_operand(2).and_then(Operand::value).unwrap()
                .into_int_value().get_zero_extended_constant();
            proptest::prop_assert_eq!(offset, Some(u64::try_from(index).unwrap()));
        }
        builder.build_return(None).unwrap();
        module.verify().unwrap();
    }
    #[test]
    fn static_array_ids_preserve_arbitrary_order_and_repetition(ids in proptest::collection::vec(0_u64..2, 0..12)) {
        let mut body = format!("entry:\n %a = alloca [{} x ptr]\n", ids.len());
        for (i, id) in ids.iter().enumerate() {
            write!(body, " %p{i} = getelementptr [{} x ptr], ptr %a, i64 0, i64 {i}\n store ptr inttoptr (i64 {id} to ptr), ptr %p{i}\n", ids.len()).unwrap();
        }
        write!(body, " call void @__quantum__qis__mz__body(ptr null, ptr null)\n call void @__quantum__qis__mz__body(ptr inttoptr (i64 1 to ptr), ptr inttoptr (i64 1 to ptr))\n call void @__quantum__rt__result_array_record_output(i64 {}, ptr %a, ptr @tag)\n ret i64 0", ids.len()).unwrap();
        let rt = execute(&qir(&body, "", false, true), 0, None, 0);
        proptest::prop_assert_eq!(&rt.outputs.first().expect("one output").1, &ids.iter().map(|id| *id == 1).collect::<Vec<_>>());
        proptest::prop_assert_eq!(rt.decrements, 2);
    }
}

#[test]
fn bulk_helper_results_survive_local_backing_array_return() {
    let ll = qir(
        r"entry:
  %a = alloca [2 x ptr]
  %second = getelementptr [2 x ptr], ptr %a, i64 0, i64 1
  call void @allocate_pair(ptr %a, ptr %second)
  %r0 = load ptr, ptr %a
  %r1 = load ptr, ptr %second
  call void @__quantum__qis__mz__body(ptr null, ptr %r0)
  call void @__quantum__qis__mz__body(ptr inttoptr (i64 1 to ptr), ptr %r1)
  call void @__quantum__rt__result_array_record_output(i64 2, ptr %a, ptr @tag)
  call void @__quantum__rt__result_array_release(i64 2, ptr %a)
  ret i64 0",
        r"define void @allocate_pair(ptr %out0, ptr %out1) {
entry:
  %local = alloca [2 x ptr]
  call void @__quantum__rt__result_array_allocate(i64 2, ptr %local, ptr null)
  %second = getelementptr [2 x ptr], ptr %local, i64 0, i64 1
  %r0 = load ptr, ptr %local
  %r1 = load ptr, ptr %second
  store ptr %r0, ptr %out0
  store ptr %r1, ptr %out1
  ret void
}",
        true,
        true,
    );
    for level in [0, 2] {
        let rt = execute(&ll, level, None, 0);
        assert_eq!(
            rt.outputs.first().expect("array output").1,
            vec![false, true]
        );
        assert_eq!((rt.allocated, rt.freed), (2, 2));
    }
}

#[test]
fn conditional_allocation_runs_only_on_taken_branch() {
    for (qubit, allocations) in [(0, 1), (1, 2)] {
        let ll = qir(
            &format!(
                r"entry:
  %control = call ptr @__quantum__rt__result_allocate(ptr null)
  call void @__quantum__qis__mz__body(ptr inttoptr (i64 {qubit} to ptr), ptr %control)
  %take = call i1 @__quantum__rt__read_result(ptr %control)
  call void @__quantum__rt__result_release(ptr %control)
  br i1 %take, label %taken, label %done
taken:
  %r = call ptr @__quantum__rt__result_allocate(ptr null)
  call void @__quantum__rt__result_release(ptr %r)
  br label %done
done:
  ret i64 0"
            ),
            "",
            true,
            false,
        );
        for level in [0, 2] {
            let rt = execute(&ll, level, None, 0);
            assert_eq!((rt.allocated, rt.freed), (allocations, allocations));
        }
    }
}

#[test]
fn result_panic_messages_have_exact_length_prefixes() {
    for (body, dynamic, global_name, payload) in [
        (
            "entry:\n %r = call ptr @__quantum__rt__result_allocate(ptr null)\n call void @__quantum__rt__result_release(ptr %r)\n ret i64 0",
            true,
            "qir_qis.result_allocation_error",
            "EXIT:INT:No memory available for result allocation.",
        ),
        (
            "entry:\n %a = alloca [1 x ptr]\n store ptr null, ptr %a\n call void @__quantum__rt__result_array_record_output(i64 1, ptr %a, ptr @tag)\n ret i64 0",
            false,
            "qir_qis.static_result_bounds_error",
            "EXIT:INT:Static result index out of bounds.",
        ),
    ] {
        let bc = qir_ll_to_bc(&qir(body, "", dynamic, true)).unwrap();
        let compiled = qir_to_qis(&bc, 0, "native", None).unwrap();
        let ctx = Context::create();
        let buffer = MemoryBuffer::create_from_memory_range_copy(&compiled, "panic_messages");
        let module = Module::parse_bitcode_from_buffer(&buffer, &ctx).unwrap();
        let global = module.get_global(global_name).expect("panic message");
        let encoded = crate::convert::get_string_label(global).unwrap();
        let (length, bytes) = encoded.as_bytes().split_first().unwrap();
        assert_eq!(usize::from(*length), payload.len());
        assert_eq!(bytes, payload.as_bytes());
        assert_eq!(
            u32::try_from(encoded.len()).unwrap(),
            global.get_value_type().into_array_type().len()
        );
    }
}

#[test]
fn null_tag_scalar_output_accepts_loaded_and_selected_static_ids() {
    let ll = qir(
        r"entry:
  %a = alloca [1 x ptr]
  store ptr inttoptr (i64 1 to ptr), ptr %a
  call void @__quantum__qis__mz__body(ptr null, ptr null)
  call void @__quantum__qis__mz__body(ptr inttoptr (i64 1 to ptr), ptr inttoptr (i64 1 to ptr))
  %id = load ptr, ptr %a
  %selected = select i1 true, ptr %id, ptr null
  call void @__quantum__rt__result_record_output(ptr %id, ptr null)
  call void @__quantum__rt__result_record_output(ptr %selected, ptr null)
  call void @__quantum__rt__result_record_output(ptr null, ptr null)
  call void @__quantum__rt__result_array_record_output(i64 1, ptr %a, ptr @tag)
  ret i64 0",
        "",
        false,
        true,
    );
    for level in [0, 2] {
        let expected = vec![
            ("USER:RESULT:result_static".into(), vec![true]),
            ("USER:RESULT:result_static".into(), vec![true]),
            ("USER:RESULT:result_0".into(), vec![false]),
            ("USER:RESULT_ARRAY:out".into(), vec![true]),
        ];
        for _ in 0..2 {
            assert_eq!(execute(&ll, level, None, 0).outputs, expected);
        }
    }
}

#[test]
fn static_helper_measurements_do_not_require_array_output() {
    for arrays in [false, true] {
        for operation in ["mz", "mresetz"] {
            let helpers = format!(
                r"define void @measure_static(ptr %q, ptr %r) {{
entry:
  call void @__quantum__qis__{operation}__body(ptr %q, ptr %r)
  ret void
}}
declare void @__quantum__qis__mresetz__body(ptr, ptr) #1"
            );
            let ll = qir(
                r"entry:
  call void @measure_static(ptr inttoptr (i64 1 to ptr), ptr null)
  %read = call i1 @__quantum__rt__read_result(ptr null)
  call void @__quantum__rt__result_record_output(ptr null, ptr @tag)
  ret i64 0",
                &helpers,
                false,
                arrays,
            );
            for level in [0, 2] {
                let rt = execute(&ll, level, None, 0);
                assert_eq!(rt.outputs, vec![("USER:RESULT:out".into(), vec![true])]);
                assert_eq!((rt.reads, rt.decrements, rt.allocated), (1, 1, 0));
            }
        }
    }
}

#[test]
fn input_native_calls_in_helpers_remain_rejected_without_validation() {
    for (declaration, call) in [
        ("declare void @___reset(i64)", "call void @___reset(i64 0)"),
        (
            "declare i64 @___lazy_measure(i64)",
            "%native = call i64 @___lazy_measure(i64 0)",
        ),
        (
            "declare void @print_bool(ptr, i64, i1)",
            "call void @print_bool(ptr null, i64 0, i1 false)",
        ),
    ] {
        for before in [false, true] {
            let (prefix, suffix) = if before { (call, "") } else { ("", call) };
            let helpers = format!(
                r"{declaration}
define void @record() {{
entry:
  {prefix}
  %r = call ptr @__quantum__rt__result_allocate(ptr null)
  call void @__quantum__qis__mz__body(ptr null, ptr %r)
  {suffix}
  call void @__quantum__rt__result_release(ptr %r)
  ret void
}}"
            );
            let ll = qir(
                "entry:\n call void @record()\n ret i64 0",
                &helpers,
                true,
                false,
            );
            let bc = qir_ll_to_bc(&ll).unwrap();
            let error = qir_to_qis(&bc, 0, "native", None)
                .expect_err("input native call must not inherit generated-call permission");
            assert!(
                error.contains("Unexpected call to internal function"),
                "{error}"
            );
        }
    }
}

#[test]
fn reserved_aliases_cannot_hide_result_storage_or_runtime_symbols() {
    for symbol in [
        "qir_qis.static_results",
        "qir_qis.result_read",
        "qir_qis.local_static_result_slot",
        "qir_qis.measured_static_result_slot",
        "qir_qis.missing_measurement",
        "heap_alloc",
        "heap_free",
        "panic",
        "___read_future_bool",
        "___dec_future_refcount",
        "___lazy_measure",
        "___reset",
        "print_bool",
        "print_bool_arr",
    ] {
        let helper = format!("@storage = private global i8 0\n @{symbol} = alias i8, ptr @storage");
        let ll = qir(
            "entry:\n %a = alloca [0 x ptr]\n call void @__quantum__rt__result_array_record_output(i64 0, ptr %a, ptr @tag)\n ret i64 0",
            &helper,
            false,
            true,
        );
        assert_rejected(&ll, "reserved symbol");
        let indirect = qir(
            "entry:\n ret i64 0",
            &format!(
                "@{symbol} = ifunc i1 (ptr), ptr @resolver\ndefine ptr @resolver() {{ ret ptr @actual }}\ndefine i1 @actual(ptr %r) {{ ret i1 false }}"
            ),
            true,
            false,
        );
        assert_rejected(&indirect, "reserved symbol");
    }
}

#[test]
fn unrelated_aliases_and_indirect_functions_are_allowed() {
    let context = Context::create();
    let module = context
        .create_module_from_ir(MemoryBuffer::create_from_memory_range_copy(
            b"@storage = global i8 0\n@ordinary = alias i8, ptr @storage\n@dispatch = ifunc i1 (ptr), ptr @resolver\ndefine ptr @resolver() { ret ptr @actual }\ndefine i1 @actual(ptr %r) { ret i1 false }",
            "aliases",
        ))
        .unwrap();
    super::validate_alias_symbols(&context, &module).expect("unreserved names are allowed");
}

#[test]
fn instruction_gep_to_output_tag_is_resolved() {
    let body = "entry:\n call void @__quantum__qis__mz__body(ptr null, ptr null)\n %tag_view = getelementptr [4 x i8], ptr @tag, i64 0, i64 0\n call void @__quantum__rt__result_record_output(ptr null, ptr %tag_view)\n ret i64 0";
    let ll = qir(body, "", false, true);
    let context = Context::create();
    let module = context
        .create_module_from_ir(MemoryBuffer::create_from_memory_range_copy(
            ll.as_bytes(),
            "tag",
        ))
        .unwrap();
    let call = module
        .get_function("entry")
        .unwrap()
        .get_first_basic_block()
        .unwrap()
        .get_first_instruction()
        .unwrap()
        .get_next_instruction()
        .unwrap()
        .get_next_instruction()
        .unwrap();
    let tag = call
        .get_operand(1)
        .unwrap()
        .expect_value("expected a tag pointer");
    assert!(crate::convert::resolve_output_tag(tag).unwrap().is_some());
    let bc = qir_ll_to_bc(&ll).unwrap();
    validate_qir(&bc, None).expect("zero-index instruction GEP should validate");
    qir_to_qis(&bc, 0, "native", None).expect("zero-index instruction GEP should translate");
}

#[test]
fn constant_address_space_cast_to_output_tag_is_resolved() {
    let context = Context::create();
    let ll = r#"
@label = private addrspace(1) constant [4 x i8] c"out\00"
declare void @record(ptr)
define void @entry() {
  call void @record(ptr addrspacecast (ptr addrspace(1) @label to ptr))
  ret void
}
"#;
    let module = context
        .create_module_from_ir(MemoryBuffer::create_from_memory_range_copy(
            ll.as_bytes(),
            "tag",
        ))
        .unwrap();
    let call = module
        .get_function("entry")
        .unwrap()
        .get_first_basic_block()
        .unwrap()
        .get_first_instruction()
        .unwrap();
    let tag = call
        .get_operand(0)
        .unwrap()
        .expect_value("expected a tag pointer");
    assert!(crate::convert::resolve_output_tag(tag).unwrap().is_some());
}

#[test]
fn result_signatures_are_checked_independently_of_static_bounds() {
    for name in [
        "__quantum__rt__read_result",
        "__quantum__rt__result_record_output",
        "__quantum__qis__mz__body",
        "__quantum__qis__m__body",
        "__quantum__qis__mresetz__body",
    ] {
        let read = name == "__quantum__rt__read_result";
        let canonical = if read {
            format!("declare i1 @{name}(ptr)")
        } else {
            format!("declare void @{name}(ptr, ptr)")
        };
        let signatures = if read {
            vec![
                "void (ptr)",
                "i32 (ptr)",
                "ptr (ptr)",
                "i1 ()",
                "i1 (ptr, ptr)",
                "i1 (i64)",
                "i1 (i32)",
                "i1 (ptr, ...)",
            ]
        } else {
            vec![
                "i1 (ptr, ptr)",
                "ptr (ptr, ptr)",
                "void ()",
                "void (ptr)",
                "void (ptr, ptr, ptr)",
                "void (i64, ptr)",
                "void (ptr, i64)",
                "void (ptr, ptr, ...)",
            ]
        };
        for signature in signatures {
            let (ret, args) = signature.split_once(' ').unwrap();
            let malformed = format!("declare {ret} @{name}{args}");
            for dynamic in [false, true] {
                let mut ll = qir("entry:\n ret i64 0", "", dynamic, false);
                if ll.contains(&canonical) {
                    ll = ll.replace(&canonical, &malformed);
                } else {
                    write!(ll, "\n{malformed}\n").unwrap();
                }
                let bc = qir_ll_to_bc(&ll).unwrap();
                for error in [
                    validate_qir(&bc, None),
                    qir_to_qis(&bc, 0, "native", None).map(|_| ()),
                ] {
                    let error = error
                        .expect_err("malformed declarations must return errors before lowering");
                    assert!(
                        error.contains("Malformed QIR result function declaration"),
                        "{malformed}: {error}"
                    );
                }
            }
        }
    }
    let ll = qir(
        "entry:\n %v = call i1 @__quantum__rt__read_result(i64 0)\n ret i64 0",
        "",
        true,
        false,
    )
    .replace(
        "declare i1 @__quantum__rt__read_result(ptr)",
        "declare i1 @__quantum__rt__read_result(i64)",
    );
    let bc = qir_ll_to_bc(&ll).unwrap();
    assert!(validate_qir(&bc, None).is_err());
    qir_to_qis(&bc, 0, "native", None)
        .expect_err("malformed result calls must fail without panicking");
}

#[test]
fn static_table_initialization_uses_memset_at_resource_limit() {
    for count in [1, crate::MAX_STATIC_RESULTS] {
        let ll = qir("entry:\n %a = alloca [0 x ptr]\n call void @__quantum__rt__result_array_record_output(i64 0, ptr %a, ptr @tag)\n ret i64 0", "", false, true)
            .replace("\"required_num_results\"=\"2\"", &format!("\"required_num_results\"=\"{count}\""));
        let bc = qir_ll_to_bc(&ll).unwrap();
        validate_qir(&bc, None).unwrap();
        let output = qir_to_qis(&bc, 0, "native", None).unwrap();
        let ctx = Context::create();
        let buffer = MemoryBuffer::create_from_memory_range_copy(&output, "bounded_initialization");
        let module = Module::parse_bitcode_from_buffer(&buffer, &ctx).unwrap();
        module.verify().unwrap();
        let initialize = module.get_function("qir_qis.init_static_results").unwrap();
        let calls: Vec<_> = initialize
            .get_basic_blocks()
            .into_iter()
            .flat_map(inkwell::basic_block::BasicBlock::get_instructions)
            .filter_map(|i| inkwell::values::CallSiteValue::try_from(i).ok())
            .filter_map(inkwell::values::CallSiteValue::get_called_fn_value)
            .collect();
        assert_eq!(calls.len(), 1);
        assert_eq!(
            calls.first().unwrap().get_name().to_str().unwrap(),
            "llvm.memset.p0.i64"
        );
    }
}

#[test]
fn computed_ids_follow_branch_and_loop_overwrites() {
    for qubit in ["null", "inttoptr (i64 1 to ptr)"] {
        let ll = qir(
            &format!(
                r"entry:
  call void @__quantum__qis__mz__body(ptr {qubit}, ptr null)
  %take = call i1 @__quantum__rt__read_result(ptr null)
  br i1 %take, label %left, label %right
left:
  br label %loop
right:
  br label %loop
loop:
  %id = phi ptr [null, %left], [inttoptr (i64 1 to ptr), %right], [%id, %first]
  %again = phi i1 [true, %left], [true, %right], [false, %first]
  br i1 %again, label %first, label %exit
first:
  call void @__quantum__qis__mz__body(ptr null, ptr %id)
  br label %loop
exit:
  call void @__quantum__qis__mz__body(ptr inttoptr (i64 1 to ptr), ptr %id)
  %v = call i1 @__quantum__rt__read_result(ptr %id)
  call void @__quantum__rt__result_record_output(ptr %id, ptr @tag)
  %z = zext i1 %v to i64
  ret i64 %z"
            ),
            "",
            false,
            true,
        );
        for level in [0, 2] {
            let rt = execute(&ll, level, None, 1);
            assert_eq!(rt.outputs, vec![("USER:RESULT:out".into(), vec![true])]);
            assert_eq!((rt.reads, rt.decrements), (2, 3));
        }
    }
}

#[rstest::rstest]
fn invalid_static_result_operands_are_not_computed_ids(#[values(false, true)] in_helper: bool) {
    for (setup, operand) in [
        ("", "@tag"),
        ("", "undef"),
        ("", "poison"),
        ("%id = inttoptr i64 undef to ptr", "%id"),
        ("%id = inttoptr i64 poison to ptr", "%id"),
        ("%id = alloca [1 x ptr]", "%id"),
        (
            "%a = alloca [2 x ptr]\n %id = getelementptr [2 x ptr], ptr %a, i64 0, i64 1",
            "%id",
        ),
        ("%id = inttoptr i128 18446744073709551616 to ptr", "%id"),
        ("", "inttoptr (i128 18446744073709551616 to ptr)"),
    ] {
        let body = format!(
            "entry:\n {setup}\n call void @__quantum__qis__mz__body(ptr null, ptr {operand})\n ret i64 0"
        );
        let ll = if in_helper {
            qir(
                "entry:\n %v = call i64 @measure()\n ret i64 %v",
                &format!("define i64 @measure() {{\n{body}\n}}"),
                false,
                false,
            )
        } else {
            qir(&body, "", false, true)
        };
        assert_rejected(&ll, "Invalid static result ID");
    }
}

#[test]
fn local_lookups_index_with_the_same_frozen_id_they_check() {
    use inkwell::values::{InstructionOpcode, Operand};
    let ctx = Context::create();
    let module = ctx.create_module("checked_ids");
    let ty = super::get_dynamic_result_slot_type(&ctx).array_type(2);
    for access in [super::ScalarAccess::Measure, super::ScalarAccess::Read] {
        let lookup = super::ensure_static_result_lookup(
            &ctx,
            &module,
            ty,
            super::StaticLookup::Local(access),
        )
        .unwrap();
        let find = |opcode| {
            lookup
                .get_basic_blocks()
                .into_iter()
                .flat_map(inkwell::basic_block::BasicBlock::get_instructions)
                .find(|inst| inst.get_opcode() == opcode)
                .unwrap()
        };
        assert_eq!(
            find(InstructionOpcode::ICmp).get_icmp_predicate(),
            Some(inkwell::IntPredicate::ULT)
        );
        let frozen = find(InstructionOpcode::Freeze);
        for (opcode, operand) in [
            (InstructionOpcode::ICmp, 0),
            (InstructionOpcode::GetElementPtr, 2),
        ] {
            let id = find(opcode)
                .get_operand(operand)
                .and_then(Operand::value)
                .unwrap();
            assert_eq!(
                inkwell::values::BasicValue::as_instruction_value(&id),
                Some(frozen)
            );
        }
    }
    module.verify().unwrap();
}

#[test]
fn extracted_array_element_is_a_static_result_id() {
    let ll = qir(
        r"entry:
  %array = insertvalue [2 x ptr] poison, ptr inttoptr (i64 1 to ptr), 1
  %id = extractvalue [2 x ptr] %array, 1
  call void @__quantum__qis__mz__body(ptr inttoptr (i64 1 to ptr), ptr %id)
  %value = call i1 @__quantum__rt__read_result(ptr inttoptr (i64 1 to ptr))
  %exit = zext i1 %value to i64
  ret i64 %exit",
        "",
        false,
        true,
    );
    for level in [0, 2] {
        let rt = execute(&ll, level, None, 1);
        assert_eq!((rt.reads, rt.decrements), (1, 1));
    }
}

#[test]
fn computed_integer_ids_preserve_supported_widths() {
    for width in [32, 64, 65, 128] {
        let ll = qir(
            &format!(
                r"entry:
  %index = select i1 true, i{width} 1, i{width} 0
  %id = inttoptr i{width} %index to ptr
  call void @__quantum__qis__mz__body(ptr null, ptr %id)
  %value = call i1 @__quantum__rt__read_result(ptr inttoptr (i64 1 to ptr))
  %exit = zext i1 %value to i64
  ret i64 %exit"
            ),
            "",
            false,
            true,
        );
        if width > 64 {
            assert_rejected(&ll, "Invalid static result ID");
        } else {
            for level in [0, 2] {
                let rt = execute(&ll, level, None, 0);
                assert_eq!((rt.reads, rt.decrements), (1, 1));
            }
        }
    }
}

#[test]
fn entry_array_loaded_result_zero() {
    let ll = qir(
        r"entry:
  %a = alloca [1 x ptr]
  store ptr null, ptr %a
  %id = load ptr, ptr %a
  call void @__quantum__qis__mz__body(ptr null, ptr %id)
  %value = call i1 @__quantum__rt__read_result(ptr %id)
  %exit = zext i1 %value to i64
  ret i64 %exit",
        "",
        false,
        true,
    );
    for level in [0, 2] {
        let rt = execute(&ll, level, None, 0);
        assert_eq!((rt.reads, rt.decrements), (1, 1));
    }
    assert_rejected(
        &ll.replace(
            "\"required_num_results\"=\"2\"",
            "\"required_num_results\"=\"0\"",
        ),
        "Scalar result operations require at least one static result",
    );
    assert_rejected(
        &ll.replace(
            "read_result(ptr %id)",
            "read_result(ptr inttoptr (i64 2 to ptr))",
        ),
        "Result index 2 exceeds required_num_results (2)",
    );
}

#[test]
fn entry_array_loaded_static_results_share_literal_slots() {
    for (count, allocations) in [(2, 0), (256, 0), (257, 1)] {
        let last = count - 1;
        let ll = qir(
            &format!(
                r"entry:
  %a = alloca [2 x ptr]
  %second = getelementptr [2 x ptr], ptr %a, i64 0, i64 1
  store ptr inttoptr (i64 {last} to ptr), ptr %second
  %id = load ptr, ptr %second
  call void @__quantum__qis__mz__body(ptr inttoptr (i64 1 to ptr), ptr %id)
  %first = call i1 @__quantum__rt__read_result(ptr inttoptr (i64 {last} to ptr))
  call void @__quantum__qis__mz__body(ptr null, ptr inttoptr (i64 {last} to ptr))
  call void @__quantum__qis__mz__body(ptr inttoptr (i64 1 to ptr), ptr null)
  call void @__quantum__rt__result_record_output(ptr %id, ptr null)
  call void @__quantum__rt__result_record_output(ptr null, ptr @result_static)
  %exit = zext i1 %first to i64
  ret i64 %exit"
            ),
            "",
            false,
            true,
        )
        .replace("@tag =", "@result_static =")
        .replace(
            "\"required_num_results\"=\"2\"",
            &format!("\"required_num_results\"=\"{count}\""),
        );
        for level in [0, 2] {
            let rt = execute(&ll, level, None, 1);
            assert_eq!(
                rt.outputs,
                vec![
                    ("USER:RESULT:result_static".into(), vec![false]),
                    ("USER:RESULT:out".into(), vec![true])
                ]
            );
            assert_eq!((rt.reads, rt.decrements), (3, 3));
            assert_eq!((rt.allocated, rt.freed), (allocations, allocations));
        }
    }
}

#[test]
fn entry_computed_static_ids_require_arrays_or_helpers() {
    for arrays in [false, true] {
        let array_output = if arrays {
            "%a = alloca [0 x ptr]\n call void @__quantum__rt__result_array_record_output(i64 0, ptr %a, ptr @tag)"
        } else {
            ""
        };
        let ll = qir(
            &format!(
                r"entry:
  call void @__quantum__qis__mz__body(ptr null, ptr null)
  call void @__quantum__qis__mz__body(ptr inttoptr (i64 1 to ptr), ptr inttoptr (i64 1 to ptr))
  %take = call i1 @__quantum__rt__read_result(ptr null)
  %id = select i1 %take, ptr inttoptr (i64 1 to ptr), ptr null
  call void @__quantum__rt__result_record_output(ptr %id, ptr null)
  {array_output}
  ret i64 0"
            ),
            "",
            false,
            arrays,
        );
        if arrays {
            for level in [0, 2] {
                assert_eq!(
                    execute(&ll, level, None, 0).outputs,
                    vec![
                        ("USER:RESULT:result_static".into(), vec![false]),
                        ("USER:RESULT_ARRAY:out".into(), vec![]),
                    ]
                );
            }
        } else {
            let bc = qir_ll_to_bc(&ll).unwrap();
            for error in [
                validate_qir(&bc, None),
                qir_to_qis(&bc, 0, "native", None).map(|_| ()),
            ] {
                assert!(
                    error
                        .expect_err("entry-only scalar QIR requires constant IDs")
                        .contains("Cannot extract pointer index")
                );
            }
        }
    }
}

#[test]
fn user_memset_intrinsics_are_not_reported_as_internal_runtime_calls() {
    let ll = qir(
        "entry:\n call void @initialize()\n ret i64 0",
        r"define void @initialize() {
  %buffer = alloca [8 x i8]
  call void @llvm.memset.p0.i64(ptr %buffer, i8 0, i64 8, i1 false)
  ret void
}

declare void @llvm.memset.p0.i64(ptr, i8, i64, i1)",
        false,
        false,
    );
    let bc = qir_ll_to_bc(&ll).unwrap();
    let error = qir_to_qis(&bc, 0, "native", None).expect_err("user intrinsic remains unsupported");
    assert_eq!(
        error,
        "Unsupported LLVM intrinsic in user-defined function: llvm.memset.p0.i64"
    );
}

#[test]
fn cyclic_output_tag_views_fail_validation_and_direct_translation() {
    for pointers in [
        "%p = getelementptr i8, ptr %p, i64 0",
        "%p = getelementptr i8, ptr %q, i64 0\n %q = getelementptr i8, ptr %p, i64 0",
        "%p = bitcast ptr %q to ptr\n %q = getelementptr i8, ptr %p, i64 0",
        "%p = addrspacecast ptr addrspace(1) %q to ptr\n %q = addrspacecast ptr %p to ptr addrspace(1)",
    ] {
        for array in [false, true] {
            let output = if array {
                "%a = alloca [0 x ptr]\n call void @__quantum__rt__result_array_record_output(i64 0, ptr %a, ptr %p)"
            } else {
                "call void @__quantum__rt__result_record_output(ptr null, ptr %p)"
            };
            let body = format!("entry:\n ret i64 0\ndead:\n {pointers}\n {output}\n unreachable");
            let bc = qir_ll_to_bc(&qir(&body, "", false, true)).unwrap();
            for error in [
                validate_qir(&bc, None),
                qir_to_qis(&bc, 0, "native", None).map(|_| ()),
            ] {
                assert!(error.unwrap_err().contains("Cyclic result output tag"));
            }
        }
    }
}

#[test]
fn downstream_result_runtime_signatures_are_checked_before_lowering() {
    for (name, result, params, returned) in [
        ("___read_future_bool", "i1", "i64", "ret i1 false"),
        ("___dec_future_refcount", "void", "i64", "ret void"),
        ("___lazy_measure", "i64", "i64", "ret i64 0"),
        ("___reset", "void", "i64", "ret void"),
        ("panic", "void", "i32, ptr", "ret void"),
        ("print_bool", "void", "ptr, i64, i1", "ret void"),
        ("print_bool_arr", "void", "ptr, i64, ptr", "ret void"),
    ] {
        let wrong_result = if result == "void" { "i64" } else { "void" };
        let wrong_kind = if params.contains("ptr") {
            params.replace("ptr", "i64")
        } else {
            params.replace("i64", "ptr")
        };
        let mut declarations = vec![
            format!("declare {wrong_result} @{name}({params})"),
            format!("declare {result} @{name}()"),
            format!(
                "declare {result} @{name}({})",
                params.replace("i64", "i32").replace("i32", "i16")
            ),
            format!("declare {result} @{name}({wrong_kind})"),
            format!("declare {result} @{name}({params}, ...)"),
            format!("define {result} @{name}({params}) {{ {returned} }}"),
            format!("@{name} = global i64 0"),
        ];
        if result != "void" {
            declarations.push(format!("declare i8 @{name}({params})"));
        }
        if params.contains("i1") {
            declarations.push(format!(
                "declare {result} @{name}({})",
                params.replace("i1", "i8")
            ));
        }
        for declaration in declarations {
            assert_rejected(
                &qir("entry:\n ret i64 0", &declaration, true, true),
                &format!("Invalid downstream runtime declaration: {name}"),
            );
        }
        let valid = format!("declare {result} @{name}({params})");
        let bc = qir_ll_to_bc(&qir("entry:\n ret i64 0", &valid, true, true)).unwrap();
        qir_to_qis(&bc, 0, "native", None).unwrap();
    }
}

#[test]
fn result_tag_labels_preserve_raw_bytes_and_enforce_abi_length() {
    for array in [false, true] {
        let limit = if array { 237 } else { 243 };
        for label in [
            String::new(),
            "part:bit".into(),
            "é".repeat(58),
            "x".repeat(115),
            "x".repeat(116),
            "x".repeat(limit),
            "x".repeat(limit + 1),
        ] {
            let output = if array {
                "%a = alloca [1 x ptr]\n store ptr null, ptr %a\n call void @__quantum__rt__result_array_record_output(i64 1, ptr %a, ptr @0)"
            } else {
                "call void @__quantum__rt__result_record_output(ptr null, ptr @0)"
            };
            let body = format!(
                "entry:\n call void @__quantum__qis__mz__body(ptr inttoptr (i64 1 to ptr), ptr null)\n {output}\n ret i64 0"
            );
            let global = format!(
                "@0 = private constant [{} x i8] c\"{label}\\00\"",
                label.len() + 1
            );
            let ll = qir(&body, &global, false, array);
            if label.len() > limit {
                let bc = qir_ll_to_bc(&ll).unwrap();
                for error in [
                    validate_qir(&bc, None),
                    qir_to_qis(&bc, 0, "native", None).map(|_| ()),
                ] {
                    assert!(error.unwrap_err().contains("Constant string too long"));
                }
            } else {
                for level in [0, 2] {
                    let rt = execute(&ll, level, None, 0);
                    let kind = if array { "RESULT_ARRAY" } else { "RESULT" };
                    assert_eq!(
                        rt.outputs,
                        vec![(format!("USER:{kind}:{label}"), vec![true])]
                    );
                }
            }
        }
    }
}

#[test]
fn nonzero_and_runtime_result_tag_offsets_are_rejected() {
    for view in [
        "%p = getelementptr i8, ptr @tag, i64 1",
        "%i = select i1 true, i64 0, i64 1\n %p = getelementptr i8, ptr @tag, i64 %i",
    ] {
        for array in [false, true] {
            let output = if array {
                "%a = alloca [0 x ptr]\n call void @__quantum__rt__result_array_record_output(i64 0, ptr %a, ptr %p)"
            } else {
                "call void @__quantum__rt__result_record_output(ptr null, ptr %p)"
            };
            let ll = qir(
                &format!("entry:\n {view}\n {output}\n ret i64 0"),
                "",
                false,
                true,
            );
            let bc = qir_ll_to_bc(&ll).unwrap();
            for error in [
                validate_qir(&bc, None),
                qir_to_qis(&bc, 0, "native", None).map(|_| ()),
            ] {
                assert!(error.unwrap_err().contains("zero-index views"));
            }
        }
    }
}

#[test]
fn null_result_array_tags_are_rejected_before_lowering() {
    let ll = qir(
        "entry:\n %a = alloca [0 x ptr]\n call void @__quantum__rt__result_array_record_output(i64 0, ptr %a, ptr null)\n ret i64 0",
        "",
        false,
        true,
    );
    let bc = qir_ll_to_bc(&ll).unwrap();
    for error in [
        validate_qir(&bc, None),
        qir_to_qis(&bc, 0, "native", None).map(|_| ()),
    ] {
        assert!(
            error
                .unwrap_err()
                .contains("requires a constant global tag")
        );
    }
}

#[test]
fn unsupported_result_tag_globals_fail_before_translation() {
    for global in [
        "@label = constant [4 x i8] c\"out\\00\"",
        "@label = private global [4 x i8] c\"out\\00\"",
        "@label = private constant [1 x ptr] zeroinitializer",
    ] {
        let ll = qir(
            "entry:\n call void @__quantum__rt__result_record_output(ptr null, ptr @label)\n ret i64 0",
            global,
            false,
            false,
        );
        let bc = qir_ll_to_bc(&ll).unwrap();
        for error in [
            validate_qir(&bc, None),
            qir_to_qis(&bc, 0, "native", None).map(|_| ()),
        ] {
            assert!(error.unwrap_err().contains("constant global string"));
        }
    }
}

#[test]
fn qir_result_functions_must_be_declarations() {
    for (signature, returned) in [
        ("ptr @__quantum__rt__result_allocate(ptr)", "ret ptr null"),
        ("void @__quantum__rt__result_release(ptr)", "ret void"),
        (
            "void @__quantum__rt__result_array_allocate(i64, ptr, ptr)",
            "ret void",
        ),
        (
            "void @__quantum__rt__result_array_release(i64, ptr)",
            "ret void",
        ),
        (
            "void @__quantum__rt__result_array_record_output(i64, ptr, ptr)",
            "ret void",
        ),
        (
            "void @__quantum__rt__result_record_output(ptr, ptr)",
            "ret void",
        ),
        ("i1 @__quantum__rt__read_result(ptr)", "ret i1 false"),
        ("void @__quantum__qis__mz__body(ptr, ptr)", "ret void"),
        ("void @__quantum__qis__m__body(ptr, ptr)", "ret void"),
        ("void @__quantum__qis__mresetz__body(ptr, ptr)", "ret void"),
    ] {
        let declaration = format!("declare {signature}");
        let ll = qir(
            "entry:\n ret i64 0",
            &format!("define {signature} {{ {returned} }}"),
            false,
            true,
        )
        .lines()
        .filter(|line| !line.starts_with(&declaration))
        .collect::<Vec<_>>()
        .join("\n");
        let bc = qir_ll_to_bc(&ll).unwrap();
        for error in [
            validate_qir(&bc, None),
            qir_to_qis(&bc, 0, "native", None).map(|_| ()),
        ] {
            assert!(
                error
                    .unwrap_err()
                    .contains("must be an external declaration")
            );
        }
    }
}

#[test]
fn helpers_sharing_entry_attributes_use_static_result_storage() {
    let ll = qir(
        "entry:\n call void @measure(ptr inttoptr (i64 1 to ptr), ptr null)\n call void @__quantum__rt__result_record_output(ptr null, ptr @tag)\n ret i64 0",
        "define void @measure(ptr %q, ptr %r) #0 {\n call void @__quantum__qis__mz__body(ptr %q, ptr %r)\n ret void\n}",
        false,
        false,
    );
    for level in [0, 2] {
        assert_eq!(
            execute(&ll, level, None, 0).outputs,
            vec![("USER:RESULT:out".into(), vec![true])]
        );
    }
}

#[test]
fn computed_static_results_require_nonzero_declared_storage() {
    let ll = qir("entry:\n call void @measure(ptr null, ptr null)\n ret i64 0", "define void @measure(ptr %q, ptr %r) {\n call void @__quantum__qis__mz__body(ptr %q, ptr %r)\n ret void\n}", false, false).replace("\"required_num_results\"=\"2\"", "\"required_num_results\"=\"0\"");
    let bc = qir_ll_to_bc(&ll).unwrap();
    for error in [
        validate_qir(&bc, None),
        qir_to_qis(&bc, 0, "native", None).map(|_| ()),
    ] {
        assert!(
            error
                .unwrap_err()
                .contains("require at least one static result")
        );
    }
    let empty = qir(
        "entry:\n %a = alloca [0 x ptr]\n call void @__quantum__rt__result_array_record_output(i64 0, ptr %a, ptr @tag)\n ret i64 0",
        "",
        false,
        true,
    )
    .replace("\"required_num_results\"=\"2\"", "\"required_num_results\"=\"0\"");
    for level in [0, 2] {
        assert_eq!(
            execute(&empty, level, None, 0).outputs,
            vec![("USER:RESULT_ARRAY:out".into(), vec![])]
        );
    }
}

#[test]
fn helper_result_operations_cannot_bypass_capability_checks() {
    let ll = qir(
        "entry:\n call void @allocate()\n ret i64 0",
        "define void @allocate() {\n %r = call ptr @__quantum__rt__result_allocate(ptr null)\n ret void\n}",
        false,
        false,
    );
    let bc = qir_ll_to_bc(&ll).unwrap();
    for error in [
        validate_qir(&bc, None),
        qir_to_qis(&bc, 0, "native", None).map(|_| ()),
    ] {
        assert!(
            error
                .unwrap_err()
                .contains("requires `dynamic_result_management=true`")
        );
    }
}
#[test]
fn helpers_reject_output_recording_and_initialization() {
    for (declaration, call) in [
        (
            "",
            "call void @__quantum__rt__result_record_output(ptr null, ptr @tag)",
        ),
        (
            "",
            "%a = alloca [1 x ptr]\n store ptr null, ptr %a\n call void @__quantum__rt__result_array_record_output(i64 1, ptr %a, ptr @tag)",
        ),
        (
            "declare void @__quantum__rt__initialize(ptr)",
            "call void @__quantum__rt__initialize(ptr null)",
        ),
        (
            "declare void @__quantum__rt__bool_record_output(i1, ptr)",
            "call void @__quantum__rt__bool_record_output(i1 false, ptr @tag)",
        ),
        (
            "declare void @__quantum__rt__int_record_output(i64, ptr)",
            "call void @__quantum__rt__int_record_output(i64 0, ptr @tag)",
        ),
        (
            "declare void @__quantum__rt__double_record_output(double, ptr)",
            "call void @__quantum__rt__double_record_output(double 0.0, ptr @tag)",
        ),
        (
            "declare void @__quantum__rt__array_record_output(i64, ptr)",
            "call void @__quantum__rt__array_record_output(i64 0, ptr @tag)",
        ),
        (
            "declare void @__quantum__rt__tuple_record_output(i64, ptr)",
            "call void @__quantum__rt__tuple_record_output(i64 0, ptr @tag)",
        ),
    ] {
        for dynamic in [false, true] {
            let helpers =
                format!("{declaration}\ndefine void @helper() {{\n {call}\n ret void\n}}");
            let ll = qir(
                "entry:\n call void @helper()\n ret i64 0",
                &helpers,
                dynamic,
                true,
            );
            assert_rejected(&ll, "only supported in the entry point");
        }
    }
}
