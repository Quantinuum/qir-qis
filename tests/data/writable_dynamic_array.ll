@tag = internal constant [5 x i8] c"bits\00"

define i64 @entry() #0 {
entry:
  %results = alloca [2 x ptr]
  call void @__quantum__rt__result_array_allocate(i64 2, ptr %results, ptr null)
  %second = getelementptr [2 x ptr], ptr %results, i64 0, i64 1
  %a = load ptr, ptr %results
  %b = load ptr, ptr %second
  call void @__quantum__qis__mz__body(ptr null, ptr %a)
  call void @__quantum__rt__write_result(i1 true, ptr %a)
  %value = call i1 @__quantum__rt__read_result(ptr %a)
  %inverse = xor i1 %value, true
  call void @__quantum__rt__write_result(i1 %inverse, ptr %b)
  call void @__quantum__rt__result_array_record_output(i64 2, ptr %results, ptr @tag)
  call void @__quantum__rt__result_array_release(i64 2, ptr %results)
  ret i64 0
}

declare void @__quantum__qis__mz__body(ptr, ptr writeonly) #1
declare void @__quantum__rt__write_result(i1, ptr)
declare i1 @__quantum__rt__read_result(ptr readonly)
declare void @__quantum__rt__result_array_allocate(i64, ptr, ptr)
declare void @__quantum__rt__result_array_record_output(i64, ptr, ptr)
declare void @__quantum__rt__result_array_release(i64, ptr)

attributes #0 = { "entry_point" "qir_profiles"="adaptive_profile" "output_labeling_schema"="schema_id" "required_num_qubits"="1" }
attributes #1 = { "irreversible" }

!llvm.module.flags = !{!0, !1, !2, !3, !4, !5}
!0 = !{i32 1, !"qir_major_version", i32 2}
!1 = !{i32 7, !"qir_minor_version", i32 1}
!2 = !{i32 1, !"dynamic_qubit_management", i1 false}
!3 = !{i32 1, !"dynamic_result_management", i1 true}
!4 = !{i32 1, !"writable_results", i1 true}
!5 = !{i32 1, !"arrays", i1 true}
