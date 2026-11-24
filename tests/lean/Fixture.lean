prelude
import Init.Prelude

def stages : Nat → Nat
  | 0 => 1
  | Nat.succ n => Nat.add (stages n) (stages n)
