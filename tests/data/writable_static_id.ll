@tag = internal constant [5 x i8] c"slot\00"

define i64 @entry() #0 {
entry:
  call void @__quantum__qis__mz__body(ptr null, ptr null)
  %bit = call i1 @__quantum__rt__read_result(ptr null)
  %id = select i1 %bit, ptr null, ptr inttoptr (i64 1 to ptr)
  call void @__quantum__rt__write_result(i1 true, ptr %id)
  call void @__quantum__rt__result_record_output(ptr %id, ptr @tag)
  ret i64 0
}

declare void @__quantum__qis__mz__body(ptr, ptr writeonly) #1
declare void @__quantum__rt__write_result(i1, ptr)
declare i1 @__quantum__rt__read_result(ptr readonly)
declare void @__quantum__rt__result_record_output(ptr, ptr)

attributes #0 = { "entry_point" "qir_profiles"="adaptive_profile" "output_labeling_schema"="schema_id" "required_num_qubits"="1" "required_num_results"="2" }
attributes #1 = { "irreversible" }

!llvm.module.flags = !{!0, !1, !2, !3, !4, !5}
!0 = !{i32 1, !"qir_major_version", i32 2}
!1 = !{i32 7, !"qir_minor_version", i32 1}
!2 = !{i32 1, !"dynamic_qubit_management", i1 false}
!3 = !{i32 1, !"dynamic_result_management", i1 false}
!4 = !{i32 1, !"writable_results", i1 true}
!5 = !{i32 1, !"arrays", i1 true}
