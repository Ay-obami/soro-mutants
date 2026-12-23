# Control-flow binding scope

Soro Mutants keeps semantic discovery conservative around Rust control-flow patterns.

- Calls inside `if let` and `while let` bodies are visited without leaking pattern bindings outside their lexical scope.
- For `for binding in addresses.iter()`, when `addresses` is an explicitly typed `Vec<Address>` function parameter and the loop pattern is a simple identifier, the loop-local binding is treated as an in-scope Address candidate only for the loop body. This allows authorization substitutions such as `admin.require_auth()` → `item.require_auth()` while preventing the loop-local name from leaking after the loop.
- Tuple and struct destructuring whose element types cannot be proven from the syntax are intentionally not guessed. Their method calls may be ignored by type-sensitive operators rather than creating false-positive substitutions.

The analysis does not infer arbitrary iterator item types, follow aliases through user-defined containers, or broaden Soroban type recognition beyond explicit supported shapes. This keeps discovery deterministic and avoids unsafe semantic guesses.

## Match arms

For a function parameter explicitly typed as `Option<Address>`, a simple `Some(binding)` match pattern introduces `binding` as an Address candidate only for that arm. The candidate is available to the arm guard and body, then discarded before the next arm. Nested matches follow the same lexical rule, so a binding from one arm is never proposed as an `AUTH-002` replacement in a sibling arm or after the match.

Soro Mutants does not guess types for arbitrary destructuring patterns. For example, `Option<u32>` bindings are never treated as Address candidates merely because they appear in a match.

## Let chains

In an `if` or `while` condition made of `&&` operands where at least one operand is a `let` (a let chain, Rust 2024), operands are scoped left to right:

- A `let` operand's scrutinee is read before its pattern binds, so `let Some(x) = x` still reads the outer `x`.
- Names bound by a `let` operand shadow earlier names for every later operand and for the body. A simple `Some(binding)` over a parameter explicitly typed `Option<Address>` becomes an Address candidate from that point on.
- A boolean operand (a guard such as `&& a.is_valid()`) sees only the bindings of the `let` operands before it, never later ones.
- The else-branch and the code after the `if` or loop run in the scope from before the condition: no chain binding leaks into them, and a parameter shadowed inside the chain is visible again.

Limitations: only top-level `&&` operands are split. A `let` nested inside parentheses or another expression is not a valid let chain and keeps the default handling. Bindings from other destructuring shapes in a chain shadow names but are never guessed to be Address candidates.
