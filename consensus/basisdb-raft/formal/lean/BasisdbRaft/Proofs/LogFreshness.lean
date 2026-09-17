import BasisdbRaft.Generated.Funs
import BasisdbRaft.Thesis

open Aeneas Aeneas.Std Result
open basisdb_raft

namespace BasisdbRaft

/-- The Aeneas translation of Rust log freshness is Ongaro's election rule. -/
theorem extractedLogFreshnessMatchesThesis
    (self : raft.core.Core) (candidateTerm candidateIndex : Std.U64) :
    raft.core.Core.log_is_up_to_date self candidateTerm candidateIndex = ok true ↔
      thesisLogUpToDate candidateTerm candidateIndex
        (match self.persistent.log.entries.val.getLast? with
         | some entry => entry.term
         | none => self.persistent.log.snapshot_term)
        (match self.persistent.log.entries.val.getLast? with
         | some entry => entry.index
         | none => self.persistent.log.snapshot_index) := by
  simp only [raft.core.Core.log_is_up_to_date, raft.log.Log.last_term,
    raft.log.Log.last_index, _root_.core.slice.Slice.last, alloc.vec.Vec.deref,
    thesisLogUpToDate]
  split <;> simp_all <;> split <;> simp_all

#print axioms extractedLogFreshnessMatchesThesis

end BasisdbRaft
