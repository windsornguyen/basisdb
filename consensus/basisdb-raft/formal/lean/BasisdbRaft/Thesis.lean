import BasisdbRaft.Generated.Types

open Aeneas Aeneas.Std
open basisdb_raft

namespace BasisdbRaft

/-- Ongaro's election restriction from `basicraft/consensus.tex:L459-L512`. -/
def thesisLogUpToDate
    (candidateTerm candidateIndex voterTerm voterIndex : Std.U64) : Prop :=
  candidateTerm > voterTerm ∨
    (candidateTerm = voterTerm ∧ candidateIndex ≥ voterIndex)

end BasisdbRaft
