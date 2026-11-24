prelude
import Fixture

def compiledResult : Nat := stages (Nat.succ (Nat.succ 0))

theorem compiledResultIsFour : Eq compiledResult 4 := rfl

theorem lastGeneratedResultIsEight : Eq generated511 8 := rfl
