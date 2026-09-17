import Aeneas
import BasisdbRaft.Generated.Types

open Aeneas Aeneas.Std Result ControlFlow Error

/-- Exact model of `&[T]::last`: return the final element without mutation. -/
@[rust_fun "core::slice::{[@T]}::last"]
def core.slice.Slice.last {T : Type} (slice : Slice T) : Result (Option T) :=
  ok slice.val.getLast?
